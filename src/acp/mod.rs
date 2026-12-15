//! Agent Client Protocol (ACP) JSON-RPC 2.0 stdio runtime and built-in specs.

pub mod builtins;

#[cfg(feature = "acp")]
#[allow(
    dead_code,
    reason = "wired into AiDock and AdkRuntime in Stage 2 (B5/B6)"
)]
mod runtime {
    use std::collections::HashMap;
    use std::fmt;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex, PoisonError};
    use std::time::{Duration, Instant};

    use agent_client_protocol::schema::ProtocolVersion;
    use agent_client_protocol::util::MatchDispatch;
    use agent_client_protocol::v1::schema::{
        AuthMethod, AuthMethodId, AuthenticateRequest, CancelNotification,
        ContentBlock, ContentChunk, EnvVariable, HttpHeader, Implementation,
        InitializeRequest, InitializeResponse, McpServer, McpServerHttp,
        McpServerStdio, NewSessionRequest, NewSessionResponse,
        PermissionOption, PermissionOptionKind, RequestPermissionOutcome,
        RequestPermissionRequest, RequestPermissionResponse,
        SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption,
        SessionConfigOptionCategory, SessionConfigOptionValue,
        SessionConfigSelectOptions, SessionNotification, SessionUpdate,
        SetSessionConfigOptionRequest, StopReason, TextContent,
        ToolCallStatus as AcpToolCallStatus, ToolKind,
    };
    use agent_client_protocol::v1::{
        ActiveSession, ConnectionTo, SessionMessage, SessionSetup,
    };
    use agent_client_protocol::{Agent, ByteStreams, Client, ErrorCode};
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt as _;
    use tokio::process::{Child, Command};
    use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
    use tokio_util::compat::{
        TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _,
    };

    use crate::cancel::CancelToken;
    use crate::error::AiError;
    use crate::process::{ProcessAdapterFactory, ProcessEnv};
    use crate::registry::{AcpLaunchKind, AcpSpec, AiRegistry};
    use crate::text::{first_line_snippet, strip_thinking_from_text};
    use crate::types::{
        AcpAuthMethod, AcpAuthStatus, AiEvent, AiStage, CapabilityPolicy,
        ConnectionResult, DiscoveredModel, McpServerSpec, ModelDiscoveryResult,
        ModelSpeedResult, PermissionPolicy, ProbeOptions, ProviderProfile,
        SessionMode, SkillInjectionMode, SkillSpec, TaskDispatch, TaskInput,
        TaskResult, ToolCallStatus,
    };

    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
    const AUTH_TIMEOUT: Duration = Duration::from_secs(120);
    const CANCEL_DRAIN_GRACE: Duration = Duration::from_millis(450);
    const ONESHOT_EXIT_GRACE: Duration = Duration::from_millis(250);
    const PERSISTENT_SHUTDOWN_GRACE: Duration = Duration::from_millis(150);
    const STDERR_CAPTURE_LIMIT: usize = 16 * 1024;

    type EventSink = Arc<dyn Fn(AiEvent) + Send + Sync>;
    type EventSlot = Arc<StdMutex<Option<EventSink>>>;
    type PermissionSlot = Arc<StdMutex<PermissionPolicy>>;

    #[derive(Clone, Debug)]
    struct ResolvedLaunch {
        spec: AcpSpec,
        program: PathBuf,
        primary_args: Vec<String>,
        fallback_args: Option<Vec<String>>,
    }

    #[derive(Clone)]
    struct TurnPayload {
        prompt_blocks: Vec<ContentBlock>,
        permissions: PermissionPolicy,
        on_event: Option<EventSink>,
        cancel: Option<CancelToken>,
        timeout: Duration,
        requested_model: Option<String>,
        capability_policy: CapabilityPolicy,
        warnings: Vec<String>,
    }

    enum TurnCommand {
        Run {
            payload: TurnPayload,
            reply: oneshot::Sender<Result<TaskResult, TurnExecError>>,
        },
        Shutdown,
    }

    enum TurnExecError {
        Ai(AiError),
        CancelledPoisoned,
    }

    impl TurnExecError {
        fn into_ai_error(self) -> AiError {
            match self {
                Self::Ai(err) => err,
                Self::CancelledPoisoned => AiError::Cancelled,
            }
        }
    }

    struct PersistentSessionEntry {
        generation: u64,
        fingerprint: [u8; 32],
        cmd_tx: mpsc::Sender<TurnCommand>,
        shutdown_tx: Arc<StdMutex<Option<oneshot::Sender<()>>>>,
        reaper_stop_tx: Arc<StdMutex<Option<oneshot::Sender<()>>>>,
        driver_handle: Arc<AsyncMutex<Option<tokio::task::JoinHandle<()>>>>,
        in_flight: Arc<AtomicUsize>,
        last_activity: Arc<StdMutex<Instant>>,
        skipped_http_mcp: Vec<String>,
    }

    impl fmt::Debug for PersistentSessionEntry {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("PersistentSessionEntry")
                .field("generation", &self.generation)
                .field("in_flight", &self.in_flight.load(Ordering::Acquire))
                .field("skipped_http_mcp_count", &self.skipped_http_mcp.len())
                .finish_non_exhaustive()
        }
    }

    struct InFlightGuard {
        counter: Arc<AtomicUsize>,
        last_activity: Arc<StdMutex<Instant>>,
    }

    impl InFlightGuard {
        fn acquire(
            counter: &Arc<AtomicUsize>,
            last_activity: &Arc<StdMutex<Instant>>,
        ) -> Self {
            counter.fetch_add(1, Ordering::AcqRel);
            Self {
                counter: Arc::clone(counter),
                last_activity: Arc::clone(last_activity),
            }
        }
    }

    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            {
                let mut guard = self
                    .last_activity
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *guard = Instant::now();
            }
            self.counter.fetch_sub(1, Ordering::AcqRel);
        }
    }

    struct AcquiredSession {
        cmd_tx: mpsc::Sender<TurnCommand>,
        generation: u64,
        guard: InFlightGuard,
        skipped_http_mcp: Vec<String>,
    }

    fn take_locked<T>(slot: &StdMutex<Option<T>>) -> Option<T> {
        slot.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    impl PersistentSessionEntry {
        fn stop_reaper(&self) {
            if let Some(tx) = take_locked(&self.reaper_stop_tx) {
                let _ = tx.send(());
            }
        }

        async fn shutdown_and_reap(self) {
            self.stop_reaper();
            let _ = self
                .cmd_tx
                .send_timeout(TurnCommand::Shutdown, PERSISTENT_SHUTDOWN_GRACE)
                .await;

            let handle_opt = {
                let mut guard = self.driver_handle.lock().await;
                guard.take()
            };
            if let Some(mut handle) = handle_opt {
                if tokio::time::timeout(PERSISTENT_SHUTDOWN_GRACE, &mut handle)
                    .await
                    .is_err()
                {
                    if let Some(tx) = take_locked(&self.shutdown_tx) {
                        let _ = tx.send(());
                    }
                    let _ = handle.await;
                }
            } else if let Some(tx) = take_locked(&self.shutdown_tx) {
                let _ = tx.send(());
            }
        }
    }

    /// ACP JSON-RPC 2.0 stdio runtime with `OneShot` execution and
    /// `Persistent` session pooling.
    #[derive(Clone, Default)]
    pub struct AcpRuntime {
        pool: Arc<AsyncMutex<HashMap<String, PersistentSessionEntry>>>,
        spawn_gates: Arc<AsyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
        next_gen: Arc<AtomicU64>,
    }

    impl fmt::Debug for AcpRuntime {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("AcpRuntime").finish_non_exhaustive()
        }
    }

    impl AcpRuntime {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        pub(crate) async fn test_connection(
            &self,
            registry: &AiRegistry,
            profile: &ProviderProfile,
            opts: &ProbeOptions,
        ) -> Result<ConnectionResult, AiError> {
            if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                return Err(AiError::Cancelled);
            }
            let acp_profile = extract_acp_profile(profile)?;
            validate_acp_profile(&acp_profile)?;
            let env = ProcessEnv::current();
            let launch = resolve_launch(registry, acp_profile, &env)?;
            let cwd = resolve_working_dir(None)?;
            let perm_slot: PermissionSlot =
                Arc::new(StdMutex::new(PermissionPolicy::DenyAll));
            let timeout = opts.timeout.unwrap_or(HANDSHAKE_TIMEOUT);

            let init_resp = run_handshake_with_fallback(
                &launch,
                &cwd,
                &env,
                &perm_slot,
                opts.cancel.as_ref(),
                timeout,
            )
            .await?;

            let version =
                init_resp.agent_info.as_ref().map(|i| i.version.clone());
            let agent_name = init_resp.agent_info.as_ref().map_or_else(
                || launch.spec.display_name.clone(),
                |i| i.name.clone(),
            );

            Ok(ConnectionResult {
                ok: true,
                summary: format!(
                    "ACP handshake ok: {agent_name} ({})",
                    version.as_deref().unwrap_or("unknown version")
                ),
                endpoint: launch.program.display().to_string(),
                model_count: None,
                version,
            })
        }

        pub(crate) async fn discover_models(
            &self,
            registry: &AiRegistry,
            profile: &ProviderProfile,
            opts: &ProbeOptions,
        ) -> Result<ModelDiscoveryResult, AiError> {
            if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                return Err(AiError::Cancelled);
            }
            let acp_profile = extract_acp_profile(profile)?;
            validate_acp_profile(&acp_profile)?;
            let env = ProcessEnv::current();
            let launch = resolve_launch(registry, acp_profile, &env)?;
            let cwd = resolve_working_dir(None)?;
            let perm_slot: PermissionSlot =
                Arc::new(StdMutex::new(PermissionPolicy::DenyAll));
            let timeout = opts.timeout.unwrap_or(HANDSHAKE_TIMEOUT);

            let (init_resp, sess_resp) = run_session_probe_with_fallback(
                &launch,
                &cwd,
                &env,
                &perm_slot,
                opts.cancel.as_ref(),
                timeout,
            )
            .await?;

            let models = sess_resp
                .config_options
                .as_deref()
                .map(|opts| extract_models_from_config(opts, &launch.spec.id))
                .unwrap_or_default();

            let note = if models.is_empty() {
                let agent_name = init_resp
                    .agent_info
                    .as_ref()
                    .map_or(launch.spec.id.as_str(), |i| i.name.as_str());
                Some(format!(
                    "ACP agent `{agent_name}` did not advertise selectable \
                     models via session config options"
                ))
            } else {
                None
            };

            Ok(ModelDiscoveryResult { models, note })
        }

        #[allow(
            clippy::unused_self,
            reason = "uniform runtime method signature across AcpRuntime"
        )]
        pub(crate) async fn probe_acp_auth(
            &self,
            registry: &AiRegistry,
            profile: &ProviderProfile,
            opts: &ProbeOptions,
        ) -> Result<AcpAuthStatus, AiError> {
            if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                return Err(AiError::Cancelled);
            }
            let acp_profile = extract_acp_profile(profile)?;
            validate_acp_profile(&acp_profile)?;
            let env = ProcessEnv::current();
            let launch = resolve_launch(registry, acp_profile, &env)?;
            let cwd = resolve_working_dir(None)?;
            let perm_slot: PermissionSlot =
                Arc::new(StdMutex::new(PermissionPolicy::DenyAll));
            let timeout = opts.timeout.unwrap_or(HANDSHAKE_TIMEOUT);

            run_auth_probe_with_fallback(
                &launch,
                &cwd,
                &env,
                &perm_slot,
                opts.cancel.as_ref(),
                timeout,
            )
            .await
        }

        #[allow(
            clippy::unused_self,
            reason = "uniform runtime method signature across AcpRuntime"
        )]
        pub(crate) async fn authenticate_acp(
            &self,
            registry: &AiRegistry,
            profile: &ProviderProfile,
            method_id: &str,
            opts: &ProbeOptions,
        ) -> Result<AcpAuthStatus, AiError> {
            if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                return Err(AiError::Cancelled);
            }
            let trimmed_method = method_id.trim();
            if trimmed_method.is_empty() {
                return Err(AiError::InvalidConfig(
                    "ACP auth method_id must not be empty".into(),
                ));
            }
            validate_acp_token("auth method_id", trimmed_method)?;

            let acp_profile = extract_acp_profile(profile)?;
            validate_acp_profile(&acp_profile)?;
            let env = ProcessEnv::current();
            let launch = resolve_launch(registry, acp_profile, &env)?;
            let cwd = resolve_working_dir(None)?;
            let perm_slot: PermissionSlot =
                Arc::new(StdMutex::new(PermissionPolicy::DenyAll));
            let timeout = opts.timeout.unwrap_or(AUTH_TIMEOUT);

            run_authenticate_with_fallback(
                &launch,
                &cwd,
                &env,
                &perm_slot,
                trimmed_method,
                opts.cancel.as_ref(),
                timeout,
            )
            .await
        }

        pub(crate) async fn probe_model(
            &self,
            registry: &AiRegistry,
            profile: &ProviderProfile,
            model: &str,
            cancel: Option<&CancelToken>,
        ) -> ModelSpeedResult {
            let started = Instant::now();
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return ModelSpeedResult {
                    model: model.to_owned(),
                    ok: false,
                    elapsed_ms: 0,
                    ttft_ms: None,
                    budget_exhausted: false,
                    detail: "cancelled".into(),
                };
            }

            let Ok(acp_profile) = extract_acp_profile(profile) else {
                return ModelSpeedResult {
                    model: model.to_owned(),
                    ok: false,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    ttft_ms: None,
                    budget_exhausted: false,
                    detail: "expected ProviderProfile::Acp for ACP runtime"
                        .into(),
                };
            };

            let probe_profile = ProviderProfile::Acp {
                spec_id: acp_profile.spec_id.to_owned(),
                command_override: acp_profile
                    .command_override
                    .map(str::to_owned),
                args_override: acp_profile.args_override.cloned(),
                model: if model.trim().is_empty() {
                    None
                } else {
                    Some(model.to_owned())
                },
                session_mode_override: Some(SessionMode::OneShot),
                permission_policy_override: Some(PermissionPolicy::DenyAll),
            };

            let first_token: Arc<StdMutex<Option<Instant>>> =
                Arc::new(StdMutex::new(None));
            let first_token_cb = Arc::clone(&first_token);

            let mut task = TaskDispatch::new("acp-model-probe", "")
                .with_input(TaskInput::text("Reply with OK."))
                .with_permissions(PermissionPolicy::DenyAll)
                .with_session_mode(SessionMode::OneShot)
                .with_capability_policy(CapabilityPolicy::BestEffort)
                .with_timeout(Duration::from_secs(30))
                .with_on_event(move |ev| {
                    if matches!(
                        ev,
                        AiEvent::TextDelta(_) | AiEvent::ThinkingDelta(_)
                    ) {
                        let mut guard = first_token_cb
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if guard.is_none() {
                            *guard = Some(Instant::now());
                        }
                    }
                });
            if let Some(tok) = cancel {
                task = task.with_cancel(tok.clone());
            }

            let res = self.dispatch(registry, &probe_profile, &task).await;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let ttft_ms = {
                let guard =
                    first_token.lock().unwrap_or_else(PoisonError::into_inner);
                guard.map(|t| t.duration_since(started).as_millis() as u64)
            };

            match res {
                Ok(out) => ModelSpeedResult {
                    model: model.to_owned(),
                    ok: true,
                    elapsed_ms,
                    ttft_ms,
                    budget_exhausted: false,
                    detail: first_line_snippet(&out.text, 80),
                },
                Err(err) => ModelSpeedResult {
                    model: model.to_owned(),
                    ok: false,
                    elapsed_ms,
                    ttft_ms,
                    budget_exhausted: matches!(err, AiError::Timeout(_)),
                    detail: err.to_string(),
                },
            }
        }

        pub(crate) async fn dispatch(
            &self,
            registry: &AiRegistry,
            profile: &ProviderProfile,
            task: &TaskDispatch,
        ) -> Result<TaskResult, AiError> {
            if task.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                return Err(AiError::Cancelled);
            }

            let started = Instant::now();
            let acp_profile = extract_acp_profile(profile)?;
            validate_acp_profile(&acp_profile)?;
            let env = ProcessEnv::current();
            let launch = resolve_launch(registry, acp_profile, &env)?;
            let abs_cwd = resolve_working_dir(task.working_dir.as_deref())?;

            let mut warnings = Vec::new();
            validate_dispatch_capabilities(task, &mut warnings)?;

            let effective_permissions = acp_profile
                .permission_policy_override
                .unwrap_or(&task.permissions)
                .clone();
            let effective_mode = acp_profile
                .session_mode_override
                .unwrap_or(&task.session_mode)
                .clone();
            let requested_model = acp_profile
                .model
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_owned);

            let prompt_blocks = build_prompt_blocks(task);

            emit_event(
                task.on_event.as_ref(),
                AiEvent::Stage(AiStage::Connecting),
            );

            let outcome = match effective_mode {
                SessionMode::OneShot => {
                    let payload = TurnPayload {
                        prompt_blocks,
                        permissions: effective_permissions,
                        on_event: task.on_event.clone(),
                        cancel: task.cancel.clone(),
                        timeout: task.timeout,
                        requested_model,
                        capability_policy: task.capability_policy,
                        warnings,
                    };
                    self.dispatch_oneshot(
                        &launch,
                        &abs_cwd,
                        &task.mcp_servers,
                        &env,
                        payload,
                    )
                    .await
                }
                SessionMode::Persistent {
                    session_key,
                    idle_timeout,
                } => {
                    let payload = TurnPayload {
                        prompt_blocks,
                        permissions: effective_permissions,
                        on_event: task.on_event.clone(),
                        cancel: task.cancel.clone(),
                        timeout: task.timeout,
                        requested_model,
                        capability_policy: task.capability_policy,
                        warnings,
                    };
                    self.dispatch_persistent(
                        &session_key,
                        idle_timeout,
                        &launch,
                        &abs_cwd,
                        &task.mcp_servers,
                        &env,
                        payload,
                    )
                    .await
                }
            };
            outcome.map(|mut res| {
                res.latency_ms = u64::try_from(started.elapsed().as_millis())
                    .unwrap_or(u64::MAX);
                res
            })
        }

        pub(crate) async fn close_persistent_session(
            &self,
            session_key: &str,
        ) -> Result<(), AiError> {
            let gate = self.acquire_spawn_gate(session_key).await;
            let gate_guard = gate.lock().await;
            let removed = {
                let mut pool = self.pool.lock().await;
                pool.remove(session_key)
            };
            if let Some(entry) = removed {
                entry.shutdown_and_reap().await;
            }
            drop(gate_guard);
            self.prune_spawn_gate(session_key, gate).await;
            Ok(())
        }

        #[allow(
            clippy::unused_self,
            reason = "kept as method on AcpRuntime for symmetry with persistent"
        )]
        async fn dispatch_oneshot(
            &self,
            launch: &ResolvedLaunch,
            abs_cwd: &Path,
            mcp_servers: &[McpServerSpec],
            env: &ProcessEnv,
            payload: TurnPayload,
        ) -> Result<TaskResult, AiError> {
            let perm_slot: PermissionSlot =
                Arc::new(StdMutex::new(payload.permissions.clone()));
            let event_slot: EventSlot =
                Arc::new(StdMutex::new(payload.on_event.clone()));

            let mut attempt_args = launch.primary_args.clone();
            let mut retried_fallback = false;

            loop {
                let SpawnedAcpChild {
                    mut child,
                    stdin,
                    stdout,
                    stderr_buf,
                } = spawn_acp_child(
                    &launch.program,
                    &attempt_args,
                    abs_cwd,
                    env,
                )?;
                let transport =
                    ByteStreams::new(stdin.compat_write(), stdout.compat());

                let perm_for_cb = Arc::clone(&perm_slot);
                let client = Client.v1().name("ai-dock").on_receive_request(
                    async move |req: RequestPermissionRequest,
                                responder,
                                _cx| {
                        let outcome = {
                            let policy = perm_for_cb
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            evaluate_permission(&policy, &req)
                        };
                        responder
                            .respond(RequestPermissionResponse::new(outcome))
                    },
                    agent_client_protocol::on_receive_request!(),
                );

                let payload_ref = &payload;
                let perm_slot_ref = &perm_slot;
                let event_slot_ref = &event_slot;
                let spec_id = launch.spec.id.clone();

                let mut handshake_done = false;
                let handshake_done_ref = &mut handshake_done;

                let op_fut = client.connect_with(transport, async move |cx| {
                    let init_req = InitializeRequest::new(ProtocolVersion::V1)
                        .client_info(Implementation::new(
                            "ai-dock",
                            env!("CARGO_PKG_VERSION"),
                        ));

                    let init_resp = match race_op_cancel_timeout(
                        payload_ref.cancel.as_ref(),
                        HANDSHAKE_TIMEOUT.min(payload_ref.timeout),
                        cx.send_request(init_req).block_task(),
                    )
                    .await
                    {
                        Ok(Ok(resp)) => resp,
                        Ok(Err(err)) => return Err(err),
                        Err(race_err) => {
                            return Err(race_err_to_acp_error(race_err));
                        }
                    };

                    *handshake_done_ref = true;

                    let mut turn_warnings = payload_ref.warnings.clone();
                    let converted_mcp = convert_mcp_servers(
                        mcp_servers,
                        init_resp.agent_capabilities.mcp_capabilities.http,
                        payload_ref.capability_policy,
                        &mut turn_warnings,
                    )
                    .map_err(|err| ai_err_to_acp_error(&err))?;

                    let new_sess_req = NewSessionRequest::new(abs_cwd)
                        .mcp_servers(converted_mcp.servers);
                    let SessionSetup {
                        mut session,
                        response: sess_resp,
                        ..
                    } = match race_op_cancel_timeout(
                        payload_ref.cancel.as_ref(),
                        HANDSHAKE_TIMEOUT.min(payload_ref.timeout),
                        cx.build_session_from(new_sess_req)
                            .block_task()
                            .start_session(),
                    )
                    .await
                    {
                        Ok(Ok(setup)) => setup,
                        Ok(Err(err)) => return Err(err),
                        Err(race_err) => {
                            return Err(race_err_to_acp_error(race_err));
                        }
                    };

                    let default_model = apply_requested_model(
                        &cx,
                        &sess_resp,
                        &init_resp,
                        &spec_id,
                        payload_ref.requested_model.as_deref(),
                        payload_ref.capability_policy,
                        &mut turn_warnings,
                    )
                    .await
                    .map_err(|err| ai_err_to_acp_error(&err))?;

                    let turn_res = run_prompt_turn(
                        &mut session,
                        payload_ref,
                        perm_slot_ref,
                        event_slot_ref,
                        default_model,
                        turn_warnings,
                    )
                    .await;

                    match turn_res {
                        Ok(task_res) => Ok(Ok(task_res)),
                        Err(exec_err) => Ok(Err(exec_err.into_ai_error())),
                    }
                });

                let run_res = op_fut.await;
                reap_oneshot_child(&mut child).await;

                match run_res {
                    Ok(Ok(task_res)) => return Ok(task_res),
                    Ok(Err(ai_err)) => return Err(ai_err),
                    Err(acp_err) => {
                        if let Some(mapped) =
                            try_extract_embedded_ai_error(&acp_err)
                        {
                            return Err(mapped);
                        }
                        if !handshake_done
                            && !retried_fallback
                            && let Some(ref fb) = launch.fallback_args
                            && fb != &attempt_args
                        {
                            retried_fallback = true;
                            attempt_args = fb.clone();
                            continue;
                        }
                        let stderr_tail = stderr_buf
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone();
                        return Err(format_acp_process_error(
                            &launch.spec.id,
                            &acp_err,
                            &stderr_tail,
                        ));
                    }
                }
            }
        }

        #[allow(
            clippy::too_many_arguments,
            reason = "pooled session dispatch carries key, ttl, launch, cwd, mcp, env, turn"
        )]
        async fn dispatch_persistent(
            &self,
            session_key: &str,
            idle_timeout: Option<Duration>,
            launch: &ResolvedLaunch,
            abs_cwd: &Path,
            mcp_servers: &[McpServerSpec],
            env: &ProcessEnv,
            payload: TurnPayload,
        ) -> Result<TaskResult, AiError> {
            let fingerprint = compute_config_fingerprint(
                &launch.spec.id,
                &launch.program,
                &launch.primary_args,
                abs_cwd,
                mcp_servers,
            );

            // Allow at most one transparent respawn if a pooled process died
            // silently between turns.
            for attempt in 0..2 {
                if payload
                    .cancel
                    .as_ref()
                    .is_some_and(CancelToken::is_cancelled)
                {
                    return Err(AiError::Cancelled);
                }

                let acquired = self
                    .get_or_spawn_persistent(
                        session_key,
                        idle_timeout,
                        fingerprint,
                        launch,
                        abs_cwd,
                        mcp_servers,
                        env,
                        payload.capability_policy,
                    )
                    .await?;

                if payload.capability_policy == CapabilityPolicy::Strict
                    && !acquired.skipped_http_mcp.is_empty()
                {
                    return Err(AiError::UnsupportedCapability(format!(
                        "ACP agent does not advertise mcpCapabilities.http \
                         for MCP server(s): {}",
                        acquired.skipped_http_mcp.join(", ")
                    )));
                }

                let (reply_tx, reply_rx) = oneshot::channel();
                let send_res = race_cancel_async(
                    payload.cancel.as_ref(),
                    acquired.cmd_tx.send(TurnCommand::Run {
                        payload: payload.clone(),
                        reply: reply_tx,
                    }),
                )
                .await;

                match send_res {
                    Err(()) => {
                        drop(acquired.guard);
                        return Err(AiError::Cancelled);
                    }
                    Ok(Err(_closed)) => {
                        drop(acquired.guard);
                        self.evict_if_generation(
                            session_key,
                            acquired.generation,
                        )
                        .await;
                        if attempt == 0 {
                            continue;
                        }
                        return Err(AiError::Process(format!(
                            "persistent ACP session `{session_key}` closed \
                             unexpectedly"
                        )));
                    }
                    Ok(Ok(())) => {}
                }

                let reply = reply_rx.await;
                drop(acquired.guard);

                match reply {
                    Ok(Ok(task_res)) => return Ok(task_res),
                    Ok(Err(TurnExecError::CancelledPoisoned)) => {
                        self.evict_if_generation(
                            session_key,
                            acquired.generation,
                        )
                        .await;
                        return Err(AiError::Cancelled);
                    }
                    Ok(Err(TurnExecError::Ai(err))) => {
                        if matches!(err, AiError::Timeout(_)) {
                            self.evict_if_generation(
                                session_key,
                                acquired.generation,
                            )
                            .await;
                        }
                        return Err(err);
                    }
                    Err(_dropped) => {
                        // Driver dropped reply before processing or died mid-way.
                        self.evict_if_generation(
                            session_key,
                            acquired.generation,
                        )
                        .await;
                        if attempt == 0 {
                            continue;
                        }
                        return Err(AiError::Process(format!(
                            "persistent ACP session `{session_key}` exited \
                             unexpectedly"
                        )));
                    }
                }
            }

            Err(AiError::Process(format!(
                "failed to dispatch turn on persistent ACP session \
                 `{session_key}`"
            )))
        }

        async fn acquire_spawn_gate(
            &self,
            session_key: &str,
        ) -> Arc<AsyncMutex<()>> {
            let mut gates = self.spawn_gates.lock().await;
            Arc::clone(
                gates
                    .entry(session_key.to_owned())
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        }

        async fn prune_spawn_gate(
            &self,
            session_key: &str,
            gate: Arc<AsyncMutex<()>>,
        ) {
            let mut gates = self.spawn_gates.lock().await;
            if gates.get(session_key).is_some_and(|g| {
                Arc::ptr_eq(g, &gate) && Arc::strong_count(g) == 2
            }) {
                gates.remove(session_key);
            }
        }

        #[allow(
            clippy::too_many_arguments,
            reason = "internal helper passing session parameters to spawn"
        )]
        async fn get_or_spawn_persistent(
            &self,
            session_key: &str,
            idle_timeout: Option<Duration>,
            fingerprint: [u8; 32],
            launch: &ResolvedLaunch,
            abs_cwd: &Path,
            mcp_servers: &[McpServerSpec],
            env: &ProcessEnv,
            capability_policy: CapabilityPolicy,
        ) -> Result<AcquiredSession, AiError> {
            let gate = self.acquire_spawn_gate(session_key).await;
            let gate_guard = gate.lock().await;

            let evicted = {
                let mut pool = self.pool.lock().await;
                if let Some(existing) = pool.get(session_key) {
                    if existing.fingerprint == fingerprint
                        && !existing.cmd_tx.is_closed()
                    {
                        let guard = InFlightGuard::acquire(
                            &existing.in_flight,
                            &existing.last_activity,
                        );
                        let acquired = AcquiredSession {
                            cmd_tx: existing.cmd_tx.clone(),
                            generation: existing.generation,
                            guard,
                            skipped_http_mcp: existing.skipped_http_mcp.clone(),
                        };
                        drop(pool);
                        drop(gate_guard);
                        self.prune_spawn_gate(session_key, gate).await;
                        return Ok(acquired);
                    }
                    pool.remove(session_key)
                } else {
                    None
                }
            };

            if let Some(old_entry) = evicted {
                old_entry.shutdown_and_reap().await;
            }

            let generation =
                self.next_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            let new_entry = match spawn_persistent_entry(
                Arc::clone(&self.pool),
                session_key.to_owned(),
                generation,
                fingerprint,
                idle_timeout,
                launch,
                abs_cwd,
                mcp_servers,
                env,
                capability_policy,
            )
            .await
            {
                Ok(entry) => entry,
                Err(err) => {
                    drop(gate_guard);
                    self.prune_spawn_gate(session_key, gate).await;
                    return Err(err);
                }
            };

            // Acquire `InFlightGuard` before inserting into the pool so the
            // idle reaper cannot observe `in_flight == 0` for a fresh entry.
            let guard = InFlightGuard::acquire(
                &new_entry.in_flight,
                &new_entry.last_activity,
            );
            let acquired = AcquiredSession {
                cmd_tx: new_entry.cmd_tx.clone(),
                generation: new_entry.generation,
                guard,
                skipped_http_mcp: new_entry.skipped_http_mcp.clone(),
            };

            let displaced = {
                let mut pool = self.pool.lock().await;
                pool.insert(session_key.to_owned(), new_entry)
            };
            if let Some(old_entry) = displaced {
                old_entry.shutdown_and_reap().await;
            }

            drop(gate_guard);
            self.prune_spawn_gate(session_key, gate).await;
            Ok(acquired)
        }

        async fn evict_if_generation(
            &self,
            session_key: &str,
            generation: u64,
        ) {
            let removed = {
                let mut pool = self.pool.lock().await;
                if pool
                    .get(session_key)
                    .is_some_and(|e| e.generation == generation)
                {
                    pool.remove(session_key)
                } else {
                    None
                }
            };
            if let Some(entry) = removed {
                entry.shutdown_and_reap().await;
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "spawns persistent ACP driver and optional idle reaper"
    )]
    async fn spawn_persistent_entry(
        pool: Arc<AsyncMutex<HashMap<String, PersistentSessionEntry>>>,
        session_key: String,
        generation: u64,
        fingerprint: [u8; 32],
        idle_timeout: Option<Duration>,
        launch: &ResolvedLaunch,
        abs_cwd: &Path,
        mcp_servers: &[McpServerSpec],
        env: &ProcessEnv,
        initial_capability_policy: CapabilityPolicy,
    ) -> Result<PersistentSessionEntry, AiError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<TurnCommand>(16);
        let (ready_tx, ready_rx) =
            oneshot::channel::<Result<Vec<String>, AiError>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let launch_owned = launch.clone();
        let cwd_owned = abs_cwd.to_path_buf();
        let mcp_owned = mcp_servers.to_vec();
        let env_owned = env.clone();

        let driver_handle = tokio::spawn(run_persistent_driver(
            launch_owned,
            cwd_owned,
            mcp_owned,
            env_owned,
            initial_capability_policy,
            cmd_rx,
            ready_tx,
            shutdown_rx,
        ));

        let skipped_http_mcp = match ready_rx.await {
            Ok(Ok(skipped)) => skipped,
            Ok(Err(err)) => {
                let _ = driver_handle.await;
                return Err(err);
            }
            Err(_) => {
                let _ = driver_handle.await;
                return Err(AiError::Process(format!(
                    "ACP persistent driver `{session_key}` exited during startup"
                )));
            }
        };

        let last_activity = Arc::new(StdMutex::new(Instant::now()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let (reaper_stop_tx, reaper_stop_rx) = oneshot::channel();

        if let Some(ttl) = idle_timeout {
            let key_clone = session_key.clone();
            let last_clone = Arc::clone(&last_activity);
            let inflight_clone = Arc::clone(&in_flight);
            tokio::spawn(run_idle_reaper(
                pool,
                key_clone,
                generation,
                ttl,
                last_clone,
                inflight_clone,
                reaper_stop_rx,
            ));
        }

        Ok(PersistentSessionEntry {
            generation,
            fingerprint,
            cmd_tx,
            shutdown_tx: Arc::new(StdMutex::new(Some(shutdown_tx))),
            reaper_stop_tx: Arc::new(StdMutex::new(Some(reaper_stop_tx))),
            driver_handle: Arc::new(AsyncMutex::new(Some(driver_handle))),
            in_flight,
            last_activity,
            skipped_http_mcp,
        })
    }

    async fn run_idle_reaper(
        pool: Arc<AsyncMutex<HashMap<String, PersistentSessionEntry>>>,
        session_key: String,
        generation: u64,
        ttl: Duration,
        last_activity: Arc<StdMutex<Instant>>,
        in_flight: Arc<AtomicUsize>,
        mut stop_rx: oneshot::Receiver<()>,
    ) {
        enum ReaperDecision {
            Sleep(Duration),
            Evict(Box<PersistentSessionEntry>),
            Exit,
        }

        let min_step = Duration::from_millis(25);
        loop {
            let decision = if in_flight.load(Ordering::Acquire) > 0 {
                ReaperDecision::Sleep(ttl.max(min_step))
            } else {
                let last = *last_activity
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let elapsed = last.elapsed();
                if elapsed < ttl {
                    ReaperDecision::Sleep(
                        ttl.saturating_sub(elapsed).max(min_step),
                    )
                } else {
                    let mut guard = pool.lock().await;
                    match guard.get(&session_key) {
                        Some(entry)
                            if entry.generation == generation
                                && entry.in_flight.load(Ordering::Acquire)
                                    == 0 =>
                        {
                            match guard.remove(&session_key) {
                                Some(removed) => {
                                    ReaperDecision::Evict(Box::new(removed))
                                }
                                None => ReaperDecision::Exit,
                            }
                        }
                        Some(entry) if entry.generation == generation => {
                            ReaperDecision::Sleep(ttl.max(min_step))
                        }
                        _ => ReaperDecision::Exit,
                    }
                }
            };

            let sleep_dur = match decision {
                ReaperDecision::Sleep(d) => d,
                ReaperDecision::Evict(entry) => {
                    entry.shutdown_and_reap().await;
                    return;
                }
                ReaperDecision::Exit => return,
            };

            let sleep_fut = std::pin::pin!(tokio::time::sleep(sleep_dur));
            if matches!(
                futures::future::select(&mut stop_rx, sleep_fut).await,
                futures::future::Either::Left(_)
            ) {
                return;
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "background driver owns child lifecycle and session turn loop"
    )]
    async fn run_persistent_driver(
        launch: ResolvedLaunch,
        abs_cwd: PathBuf,
        mcp_servers: Vec<McpServerSpec>,
        env: ProcessEnv,
        initial_capability_policy: CapabilityPolicy,
        cmd_rx: mpsc::Receiver<TurnCommand>,
        ready_tx: oneshot::Sender<Result<Vec<String>, AiError>>,
        mut shutdown_rx: oneshot::Receiver<()>,
    ) {
        let perm_slot: PermissionSlot =
            Arc::new(StdMutex::new(PermissionPolicy::DenyAll));
        let event_slot: EventSlot = Arc::new(StdMutex::new(None));

        let cmd_rx = Arc::new(AsyncMutex::new(cmd_rx));
        let ready_tx = Arc::new(StdMutex::new(Some(ready_tx)));

        let mut attempt_args = launch.primary_args.clone();
        let mut retried_fallback = false;

        loop {
            let spawned =
                spawn_acp_child(&launch.program, &attempt_args, &abs_cwd, &env);
            let SpawnedAcpChild {
                mut child,
                stdin,
                stdout,
                stderr_buf,
            } = match spawned {
                Ok(parts) => parts,
                Err(err) => {
                    if let Some(tx) = take_locked(&ready_tx) {
                        let _ = tx.send(Err(err));
                    }
                    return;
                }
            };

            let transport =
                ByteStreams::new(stdin.compat_write(), stdout.compat());
            let perm_for_cb = Arc::clone(&perm_slot);
            let client = Client.v1().name("ai-dock").on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    let outcome = {
                        let policy = perm_for_cb
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        evaluate_permission(&policy, &req)
                    };
                    responder.respond(RequestPermissionResponse::new(outcome))
                },
                agent_client_protocol::on_receive_request!(),
            );

            let cmd_rx_turn = Arc::clone(&cmd_rx);
            let perm_slot_turn = Arc::clone(&perm_slot);
            let event_slot_turn = Arc::clone(&event_slot);
            let ready_tx_turn = Arc::clone(&ready_tx);
            let cwd_turn = abs_cwd.clone();
            let mcp_turn = mcp_servers.clone();
            let spec_id_turn = launch.spec.id.clone();

            let mut handshake_done = false;
            let handshake_done_ref = &mut handshake_done;

            let conn_fut = client.connect_with(transport, async move |cx| {
                let init_req = InitializeRequest::new(ProtocolVersion::V1)
                    .client_info(Implementation::new(
                        "ai-dock",
                        env!("CARGO_PKG_VERSION"),
                    ));

                let init_resp = match tokio::time::timeout(
                    HANDSHAKE_TIMEOUT,
                    cx.send_request(init_req).block_task(),
                )
                .await
                {
                    Ok(Ok(resp)) => resp,
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        return Err(ai_err_to_acp_error(&AiError::Timeout(
                            HANDSHAKE_TIMEOUT,
                        )));
                    }
                };

                *handshake_done_ref = true;

                let mut init_warnings = Vec::new();
                let converted_mcp = convert_mcp_servers(
                    &mcp_turn,
                    init_resp.agent_capabilities.mcp_capabilities.http,
                    initial_capability_policy,
                    &mut init_warnings,
                )
                .map_err(|err| ai_err_to_acp_error(&err))?;
                let skipped_http = converted_mcp.skipped_http;

                let new_sess_req = NewSessionRequest::new(&cwd_turn)
                    .mcp_servers(converted_mcp.servers);
                let SessionSetup {
                    mut session,
                    response: sess_resp,
                    ..
                } = match tokio::time::timeout(
                    HANDSHAKE_TIMEOUT,
                    cx.build_session_from(new_sess_req)
                        .block_task()
                        .start_session(),
                )
                .await
                {
                    Ok(Ok(setup)) => setup,
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        return Err(ai_err_to_acp_error(&AiError::Timeout(
                            HANDSHAKE_TIMEOUT,
                        )));
                    }
                };

                if let Some(tx) = take_locked(&ready_tx_turn) {
                    let _ = tx.send(Ok(skipped_http.clone()));
                }

                let mut rx = cmd_rx_turn.lock().await;
                while let Some(cmd) = rx.recv().await {
                    match cmd {
                        TurnCommand::Shutdown => break,
                        TurnCommand::Run { payload, reply } => {
                            if payload.capability_policy
                                == CapabilityPolicy::Strict
                                && !skipped_http.is_empty()
                            {
                                let _ = reply.send(Err(TurnExecError::Ai(
                                    AiError::UnsupportedCapability(format!(
                                        "ACP agent does not advertise \
                                         mcpCapabilities.http for MCP \
                                         server(s): {}",
                                        skipped_http.join(", ")
                                    )),
                                )));
                                continue;
                            }

                            let mut turn_warnings = payload.warnings.clone();
                            turn_warnings.extend(init_warnings.iter().cloned());

                            let model_res = apply_requested_model(
                                &cx,
                                &sess_resp,
                                &init_resp,
                                &spec_id_turn,
                                payload.requested_model.as_deref(),
                                payload.capability_policy,
                                &mut turn_warnings,
                            )
                            .await;

                            let default_model = match model_res {
                                Ok(m) => m,
                                Err(err) => {
                                    let _ =
                                        reply.send(Err(TurnExecError::Ai(err)));
                                    continue;
                                }
                            };

                            let turn_res = run_prompt_turn(
                                &mut session,
                                &payload,
                                &perm_slot_turn,
                                &event_slot_turn,
                                default_model,
                                turn_warnings,
                            )
                            .await;

                            let is_poisoned = matches!(
                                turn_res,
                                Err(TurnExecError::CancelledPoisoned)
                            );
                            let _ = reply.send(turn_res);
                            if is_poisoned {
                                break;
                            }
                        }
                    }
                }

                Ok(())
            });

            let res = {
                let conn_pinned = std::pin::pin!(conn_fut);
                match futures::future::select(conn_pinned, &mut shutdown_rx)
                    .await
                {
                    futures::future::Either::Left((r, _)) => Some(r),
                    futures::future::Either::Right(_) => None,
                }
            };

            // Ensure child is terminated and reaped before exiting or retrying.
            if res.is_none() {
                if matches!(child.try_wait(), Ok(None)) {
                    let _ = child.kill().await;
                }
                let _ = child.wait().await;
                return;
            }
            reap_oneshot_child(&mut child).await;

            match res {
                Some(Ok(())) | None => return,
                Some(Err(acp_err)) => {
                    if !handshake_done
                        && !retried_fallback
                        && let Some(ref fb) = launch.fallback_args
                        && fb != &attempt_args
                    {
                        retried_fallback = true;
                        attempt_args = fb.clone();
                        continue;
                    }
                    if let Some(tx) = take_locked(&ready_tx) {
                        let mapped = try_extract_embedded_ai_error(&acp_err)
                            .unwrap_or_else(|| {
                                let stderr_tail = stderr_buf
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .clone();
                                format_acp_process_error(
                                    &launch.spec.id,
                                    &acp_err,
                                    &stderr_tail,
                                )
                            });
                        let _ = tx.send(Err(mapped));
                    }
                    return;
                }
            }
        }
    }

    async fn run_handshake_with_fallback(
        launch: &ResolvedLaunch,
        cwd: &Path,
        env: &ProcessEnv,
        perm_slot: &PermissionSlot,
        cancel: Option<&CancelToken>,
        timeout: Duration,
    ) -> Result<InitializeResponse, AiError> {
        let mut attempt_args = launch.primary_args.clone();
        let mut retried_fallback = false;

        loop {
            let SpawnedAcpChild {
                mut child,
                stdin,
                stdout,
                stderr_buf,
            } = spawn_acp_child(&launch.program, &attempt_args, cwd, env)?;
            let transport =
                ByteStreams::new(stdin.compat_write(), stdout.compat());

            let perm_for_cb = Arc::clone(perm_slot);
            let client = Client.v1().name("ai-dock").on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    let outcome = {
                        let policy = perm_for_cb
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        evaluate_permission(&policy, &req)
                    };
                    responder.respond(RequestPermissionResponse::new(outcome))
                },
                agent_client_protocol::on_receive_request!(),
            );

            let res = client
                .connect_with(transport, async move |cx| {
                    let req = InitializeRequest::new(ProtocolVersion::V1)
                        .client_info(Implementation::new(
                            "ai-dock",
                            env!("CARGO_PKG_VERSION"),
                        ));
                    match race_op_cancel_timeout(
                        cancel,
                        timeout,
                        cx.send_request(req).block_task(),
                    )
                    .await
                    {
                        Ok(Ok(resp)) => Ok(resp),
                        Ok(Err(err)) => Err(err),
                        Err(race_err) => Err(race_err_to_acp_error(race_err)),
                    }
                })
                .await;

            reap_oneshot_child(&mut child).await;

            match res {
                Ok(resp) => return Ok(resp),
                Err(acp_err) => {
                    if let Some(mapped) =
                        try_extract_embedded_ai_error(&acp_err)
                    {
                        return Err(mapped);
                    }
                    if !retried_fallback
                        && let Some(ref fb) = launch.fallback_args
                        && fb != &attempt_args
                    {
                        retried_fallback = true;
                        attempt_args = fb.clone();
                        continue;
                    }
                    let stderr_tail = stderr_buf
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    return Err(format_acp_process_error(
                        &launch.spec.id,
                        &acp_err,
                        &stderr_tail,
                    ));
                }
            }
        }
    }

    async fn run_session_probe_with_fallback(
        launch: &ResolvedLaunch,
        cwd: &Path,
        env: &ProcessEnv,
        perm_slot: &PermissionSlot,
        cancel: Option<&CancelToken>,
        timeout: Duration,
    ) -> Result<(InitializeResponse, NewSessionResponse), AiError> {
        let mut attempt_args = launch.primary_args.clone();
        let mut retried_fallback = false;

        loop {
            let SpawnedAcpChild {
                mut child,
                stdin,
                stdout,
                stderr_buf,
            } = spawn_acp_child(&launch.program, &attempt_args, cwd, env)?;
            let transport =
                ByteStreams::new(stdin.compat_write(), stdout.compat());

            let perm_for_cb = Arc::clone(perm_slot);
            let client = Client.v1().name("ai-dock").on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    let outcome = {
                        let policy = perm_for_cb
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        evaluate_permission(&policy, &req)
                    };
                    responder.respond(RequestPermissionResponse::new(outcome))
                },
                agent_client_protocol::on_receive_request!(),
            );

            let mut handshake_done = false;
            let handshake_done_ref = &mut handshake_done;

            let res = client
                .connect_with(transport, async move |cx| {
                    let init_req = InitializeRequest::new(ProtocolVersion::V1)
                        .client_info(Implementation::new(
                            "ai-dock",
                            env!("CARGO_PKG_VERSION"),
                        ));
                    let init_resp = match race_op_cancel_timeout(
                        cancel,
                        timeout,
                        cx.send_request(init_req).block_task(),
                    )
                    .await
                    {
                        Ok(Ok(resp)) => resp,
                        Ok(Err(err)) => return Err(err),
                        Err(race_err) => {
                            return Err(race_err_to_acp_error(race_err));
                        }
                    };
                    *handshake_done_ref = true;

                    let SessionSetup { response, .. } =
                        match race_op_cancel_timeout(
                            cancel,
                            timeout,
                            cx.build_session_from(NewSessionRequest::new(cwd))
                                .block_task()
                                .start_session(),
                        )
                        .await
                        {
                            Ok(Ok(setup)) => setup,
                            Ok(Err(err)) => return Err(err),
                            Err(race_err) => {
                                return Err(race_err_to_acp_error(race_err));
                            }
                        };

                    Ok((init_resp, response))
                })
                .await;

            reap_oneshot_child(&mut child).await;

            match res {
                Ok(pair) => return Ok(pair),
                Err(acp_err) => {
                    if let Some(mapped) =
                        try_extract_embedded_ai_error(&acp_err)
                    {
                        return Err(mapped);
                    }
                    if !handshake_done
                        && !retried_fallback
                        && let Some(ref fb) = launch.fallback_args
                        && fb != &attempt_args
                    {
                        retried_fallback = true;
                        attempt_args = fb.clone();
                        continue;
                    }
                    let stderr_tail = stderr_buf
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    return Err(format_acp_process_error(
                        &launch.spec.id,
                        &acp_err,
                        &stderr_tail,
                    ));
                }
            }
        }
    }

    fn extract_agent_auth_methods(
        init_resp: &InitializeResponse,
    ) -> Vec<AcpAuthMethod> {
        init_resp
            .auth_methods
            .iter()
            .filter_map(|m| match m {
                AuthMethod::Agent(agent_m) => Some(AcpAuthMethod {
                    id: agent_m.id.0.to_string(),
                    name: agent_m.name.clone(),
                    description: agent_m.description.clone(),
                }),
                AuthMethod::Terminal(_) | _ => None,
            })
            .collect()
    }

    fn build_auth_status(
        init_resp: &InitializeResponse,
        launch: &ResolvedLaunch,
        authenticated: bool,
        detail: Option<String>,
    ) -> AcpAuthStatus {
        let agent_name = init_resp.agent_info.as_ref().map_or_else(
            || launch.spec.display_name.clone(),
            |i| i.name.clone(),
        );
        let agent_version =
            init_resp.agent_info.as_ref().map(|i| i.version.clone());
        AcpAuthStatus {
            handshake_ok: true,
            authenticated,
            agent_name,
            agent_version,
            protocol_version: init_resp.protocol_version.to_string(),
            endpoint: launch.program.display().to_string(),
            auth_methods: extract_agent_auth_methods(init_resp),
            detail,
        }
    }

    fn is_auth_required_error(err: &agent_client_protocol::Error) -> bool {
        if err.code == ErrorCode::AUTH_REQUIRED {
            return true;
        }
        let lower = err.message.to_ascii_lowercase();
        [
            "auth required",
            "authentication required",
            "not authenticated",
            "unauthenticated",
            "login required",
            "please login",
            "unauthorized",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    }

    async fn run_auth_probe_with_fallback(
        launch: &ResolvedLaunch,
        cwd: &Path,
        env: &ProcessEnv,
        perm_slot: &PermissionSlot,
        cancel: Option<&CancelToken>,
        timeout: Duration,
    ) -> Result<AcpAuthStatus, AiError> {
        let mut attempt_args = launch.primary_args.clone();
        let mut retried_fallback = false;
        let deadline = Instant::now() + timeout;

        loop {
            let SpawnedAcpChild {
                mut child,
                stdin,
                stdout,
                stderr_buf,
            } = spawn_acp_child(&launch.program, &attempt_args, cwd, env)?;
            let transport =
                ByteStreams::new(stdin.compat_write(), stdout.compat());

            let perm_for_cb = Arc::clone(perm_slot);
            let client = Client.v1().name("ai-dock").on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    let outcome = {
                        let policy = perm_for_cb
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        evaluate_permission(&policy, &req)
                    };
                    responder.respond(RequestPermissionResponse::new(outcome))
                },
                agent_client_protocol::on_receive_request!(),
            );

            let mut handshake_done = false;
            let handshake_done_ref = &mut handshake_done;

            let res = client
                .connect_with(transport, async move |cx| {
                    let init_req = InitializeRequest::new(ProtocolVersion::V1)
                        .client_info(Implementation::new(
                            "ai-dock",
                            env!("CARGO_PKG_VERSION"),
                        ));
                    let init_rem = deadline
                        .saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(1));
                    let init_resp = match race_op_cancel_timeout(
                        cancel,
                        init_rem,
                        cx.send_request(init_req).block_task(),
                    )
                    .await
                    {
                        Ok(Ok(resp)) => resp,
                        Ok(Err(err)) => return Err(err),
                        Err(race_err) => {
                            return Err(race_err_to_acp_error(race_err));
                        }
                    };
                    *handshake_done_ref = true;

                    let sess_rem = deadline
                        .saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(1));
                    match race_op_cancel_timeout(
                        cancel,
                        sess_rem,
                        cx.build_session_from(NewSessionRequest::new(cwd))
                            .block_task()
                            .start_session(),
                    )
                    .await
                    {
                        Ok(Ok(_)) => Ok(build_auth_status(
                            &init_resp, launch, true, None,
                        )),
                        Ok(Err(err)) if is_auth_required_error(&err) => {
                            Ok(build_auth_status(
                                &init_resp,
                                launch,
                                false,
                                Some(err.to_string()),
                            ))
                        }
                        Ok(Err(err)) => Err(err),
                        Err(race_err) => Err(race_err_to_acp_error(race_err)),
                    }
                })
                .await;

            reap_oneshot_child(&mut child).await;

            match res {
                Ok(status) => return Ok(status),
                Err(acp_err) => {
                    if let Some(mapped) =
                        try_extract_embedded_ai_error(&acp_err)
                    {
                        return Err(mapped);
                    }
                    if !handshake_done
                        && !retried_fallback
                        && let Some(ref fb) = launch.fallback_args
                        && fb != &attempt_args
                    {
                        retried_fallback = true;
                        attempt_args = fb.clone();
                        continue;
                    }
                    let stderr_tail = stderr_buf
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    return Err(format_acp_process_error(
                        &launch.spec.id,
                        &acp_err,
                        &stderr_tail,
                    ));
                }
            }
        }
    }

    async fn run_authenticate_with_fallback(
        launch: &ResolvedLaunch,
        cwd: &Path,
        env: &ProcessEnv,
        perm_slot: &PermissionSlot,
        method_id: &str,
        cancel: Option<&CancelToken>,
        timeout: Duration,
    ) -> Result<AcpAuthStatus, AiError> {
        let mut attempt_args = launch.primary_args.clone();
        let mut retried_fallback = false;
        let deadline = Instant::now() + timeout;

        loop {
            let SpawnedAcpChild {
                mut child,
                stdin,
                stdout,
                stderr_buf,
            } = spawn_acp_child(&launch.program, &attempt_args, cwd, env)?;
            let transport =
                ByteStreams::new(stdin.compat_write(), stdout.compat());

            let perm_for_cb = Arc::clone(perm_slot);
            let client = Client.v1().name("ai-dock").on_receive_request(
                async move |req: RequestPermissionRequest, responder, _cx| {
                    let outcome = {
                        let policy = perm_for_cb
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        evaluate_permission(&policy, &req)
                    };
                    responder.respond(RequestPermissionResponse::new(outcome))
                },
                agent_client_protocol::on_receive_request!(),
            );

            let mut handshake_done = false;
            let handshake_done_ref = &mut handshake_done;

            let res = client
                .connect_with(transport, async move |cx| {
                    let init_req = InitializeRequest::new(ProtocolVersion::V1)
                        .client_info(Implementation::new(
                            "ai-dock",
                            env!("CARGO_PKG_VERSION"),
                        ));
                    let init_timeout = HANDSHAKE_TIMEOUT.min(
                        deadline
                            .saturating_duration_since(Instant::now())
                            .max(Duration::from_millis(1)),
                    );
                    let init_resp = match race_op_cancel_timeout(
                        cancel,
                        init_timeout,
                        cx.send_request(init_req).block_task(),
                    )
                    .await
                    {
                        Ok(Ok(resp)) => resp,
                        Ok(Err(err)) => return Err(err),
                        Err(race_err) => {
                            return Err(race_err_to_acp_error(race_err));
                        }
                    };
                    *handshake_done_ref = true;

                    let is_terminal = init_resp.auth_methods.iter().any(|m| {
                        matches!(m, AuthMethod::Terminal(t) if t.id.0.as_ref() == method_id)
                    });
                    if is_terminal {
                        return Err(ai_err_to_acp_error(
                            &AiError::InvalidConfig(format!(
                                "ACP auth method `{method_id}` requires \
                                 terminal login outside ai-dock"
                            )),
                        ));
                    }
                    let agent_methods = extract_agent_auth_methods(&init_resp);
                    if !init_resp.auth_methods.is_empty()
                        && !agent_methods.iter().any(|m| m.id == method_id)
                    {
                        return Err(ai_err_to_acp_error(
                            &AiError::InvalidConfig(format!(
                                "unknown ACP auth method `{method_id}`"
                            )),
                        ));
                    }

                    let auth_req = AuthenticateRequest::new(AuthMethodId::new(
                        method_id.to_owned(),
                    ));
                    let auth_rem = deadline
                        .saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(1));
                    match race_op_cancel_timeout(
                        cancel,
                        auth_rem,
                        cx.send_request(auth_req).block_task(),
                    )
                    .await
                    {
                        Ok(Ok(_)) => {}
                        Ok(Err(err)) => return Err(err),
                        Err(race_err) => {
                            return Err(race_err_to_acp_error(race_err));
                        }
                    }

                    let verify_timeout = HANDSHAKE_TIMEOUT.min(
                        deadline
                            .saturating_duration_since(Instant::now())
                            .max(Duration::from_millis(1)),
                    );
                    match race_op_cancel_timeout(
                        cancel,
                        verify_timeout,
                        cx.build_session_from(NewSessionRequest::new(cwd))
                            .block_task()
                            .start_session(),
                    )
                    .await
                    {
                        Ok(Ok(_)) => Ok(build_auth_status(
                            &init_resp,
                            launch,
                            true,
                            None,
                        )),
                        Ok(Err(err)) if is_auth_required_error(&err) => {
                            Ok(build_auth_status(
                                &init_resp,
                                launch,
                                false,
                                Some(err.to_string()),
                            ))
                        }
                        Ok(Err(err)) => Err(err),
                        Err(race_err) => Err(race_err_to_acp_error(race_err)),
                    }
                })
                .await;

            reap_oneshot_child(&mut child).await;

            match res {
                Ok(status) => return Ok(status),
                Err(acp_err) => {
                    if let Some(mapped) =
                        try_extract_embedded_ai_error(&acp_err)
                    {
                        return Err(mapped);
                    }
                    if !handshake_done
                        && !retried_fallback
                        && let Some(ref fb) = launch.fallback_args
                        && fb != &attempt_args
                    {
                        retried_fallback = true;
                        attempt_args = fb.clone();
                        continue;
                    }
                    let stderr_tail = stderr_buf
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    return Err(format_acp_process_error(
                        &launch.spec.id,
                        &acp_err,
                        &stderr_tail,
                    ));
                }
            }
        }
    }

    async fn run_prompt_turn(
        session: &mut ActiveSession<'static, Agent>,
        payload: &TurnPayload,
        perm_slot: &PermissionSlot,
        event_slot: &EventSlot,
        default_model: String,
        warnings: Vec<String>,
    ) -> Result<TaskResult, TurnExecError> {
        enum TurnStep {
            Update(Box<Result<SessionMessage, agent_client_protocol::Error>>),
            CancelTriggered,
            DeadlineReached,
        }

        if payload
            .cancel
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
        {
            return Err(TurnExecError::Ai(AiError::Cancelled));
        }

        {
            let mut guard =
                perm_slot.lock().unwrap_or_else(PoisonError::into_inner);
            *guard = payload.permissions.clone();
        }
        {
            let mut guard =
                event_slot.lock().unwrap_or_else(PoisonError::into_inner);
            (*guard).clone_from(&payload.on_event);
        }

        let send_res =
            session.send_prompt_blocks(payload.prompt_blocks.clone());
        if let Err(err) = send_res {
            clear_event_slot(event_slot);
            return Err(TurnExecError::Ai(AiError::Protocol(format!(
                "failed to send ACP prompt: {err}"
            ))));
        }

        let mut text_buf = String::new();
        let mut reasoning_buf = String::new();
        let mut seen_tools: HashMap<String, String> = HashMap::new();
        let mut tool_calls_made = 0_usize;
        let mut saw_thinking = false;
        let mut saw_generating = false;

        let overall_deadline = tokio::time::Instant::now() + payload.timeout;
        let mut cancel_sent = false;
        let mut active_deadline = overall_deadline;

        loop {
            let step = {
                let update_fut = std::pin::pin!(session.read_update());
                let sleep_fut =
                    std::pin::pin!(tokio::time::sleep_until(active_deadline));
                let update_or_deadline =
                    futures::future::select(update_fut, sleep_fut);
                if !cancel_sent && let Some(tok) = payload.cancel.as_ref() {
                    let cancel_fut = std::pin::pin!(tok.cancelled());
                    let u_or_d = std::pin::pin!(update_or_deadline);
                    match futures::future::select(cancel_fut, u_or_d).await {
                        futures::future::Either::Left(((), _)) => {
                            TurnStep::CancelTriggered
                        }
                        futures::future::Either::Right((either, _)) => {
                            match either {
                                futures::future::Either::Left((res, _)) => {
                                    TurnStep::Update(Box::new(res))
                                }
                                futures::future::Either::Right(((), _)) => {
                                    TurnStep::DeadlineReached
                                }
                            }
                        }
                    }
                } else {
                    match update_or_deadline.await {
                        futures::future::Either::Left((res, _)) => {
                            TurnStep::Update(Box::new(res))
                        }
                        futures::future::Either::Right(((), _)) => {
                            TurnStep::DeadlineReached
                        }
                    }
                }
            };

            match step {
                TurnStep::CancelTriggered => {
                    let _ = session.connection().send_notification_to(
                        Agent,
                        CancelNotification::new(session.session_id().clone()),
                    );
                    cancel_sent = true;
                    let grace_deadline =
                        tokio::time::Instant::now() + CANCEL_DRAIN_GRACE;
                    active_deadline = active_deadline.min(grace_deadline);
                }
                TurnStep::DeadlineReached => {
                    clear_event_slot(event_slot);
                    if cancel_sent {
                        return Err(TurnExecError::CancelledPoisoned);
                    }
                    let _ = session.connection().send_notification_to(
                        Agent,
                        CancelNotification::new(session.session_id().clone()),
                    );
                    return Err(TurnExecError::Ai(AiError::Timeout(
                        payload.timeout,
                    )));
                }
                TurnStep::Update(boxed) => match *boxed {
                    Err(err) => {
                        clear_event_slot(event_slot);
                        if cancel_sent {
                            return Err(TurnExecError::CancelledPoisoned);
                        }
                        return Err(TurnExecError::Ai(AiError::Process(
                            format!("ACP session stream error: {err}"),
                        )));
                    }
                    Ok(SessionMessage::Message(dispatch)) => {
                        if cancel_sent {
                            continue;
                        }
                        let _ = MatchDispatch::new(dispatch.into_raw())
                            .if_notification(
                                async |notif: SessionNotification| {
                                    apply_session_update(
                                        notif.update,
                                        &mut text_buf,
                                        &mut reasoning_buf,
                                        &mut seen_tools,
                                        &mut tool_calls_made,
                                        &mut saw_thinking,
                                        &mut saw_generating,
                                        event_slot,
                                    );
                                    Ok(())
                                },
                            )
                            .await
                            .otherwise_ignore();
                    }
                    Ok(SessionMessage::PromptResponse(res)) => {
                        clear_event_slot(event_slot);
                        if cancel_sent {
                            return Err(TurnExecError::Ai(AiError::Cancelled));
                        }
                        match res {
                            Ok(prompt_resp) => match prompt_resp.stop_reason {
                                StopReason::Cancelled => {
                                    return Err(TurnExecError::Ai(
                                        AiError::Cancelled,
                                    ));
                                }
                                StopReason::Refusal => {
                                    return Err(TurnExecError::Ai(
                                        AiError::Protocol(
                                            "ACP agent refused the prompt"
                                                .into(),
                                        ),
                                    ));
                                }
                                _ => break,
                            },
                            Err(err) => {
                                return Err(TurnExecError::Ai(
                                    AiError::Protocol(format!(
                                        "ACP prompt failed: {err}"
                                    )),
                                ));
                            }
                        }
                    }
                    Ok(_) => {}
                },
            }
        }

        emit_slot_event(event_slot, AiEvent::Stage(AiStage::Completed));
        clear_event_slot(event_slot);

        let (cleaned_text, inline_reasoning) =
            strip_thinking_from_text(&text_buf);
        let chunk_reasoning = reasoning_buf.trim();
        let reasoning = match (chunk_reasoning.is_empty(), inline_reasoning) {
            (true, ir) => ir,
            (false, None) => Some(chunk_reasoning.to_owned()),
            (false, Some(ir)) => Some(format!("{chunk_reasoning}\n{ir}")),
        };

        Ok(TaskResult {
            text: cleaned_text,
            reasoning,
            model: default_model,
            tool_calls_made,
            warnings,
            session_id: Some(session.session_id().0.to_string()),
            finish_reason: None,
            usage: None,
            latency_ms: 0,
        })
    }

    fn clear_event_slot(slot: &EventSlot) {
        let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = None;
    }

    fn emit_event(sink: Option<&EventSink>, event: AiEvent) {
        if let Some(cb) = sink {
            cb(event);
        }
    }

    fn emit_slot_event(slot: &EventSlot, event: AiEvent) {
        let cb = {
            let guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        if let Some(cb) = cb {
            cb(event);
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "processes single SessionUpdate into buffers and event slot"
    )]
    fn apply_session_update(
        update: SessionUpdate,
        text_buf: &mut String,
        reasoning_buf: &mut String,
        seen_tools: &mut HashMap<String, String>,
        tool_calls_made: &mut usize,
        saw_thinking: &mut bool,
        saw_generating: &mut bool,
        event_slot: &EventSlot,
    ) {
        match update {
            SessionUpdate::AgentThoughtChunk(ContentChunk {
                content: ContentBlock::Text(text),
                ..
            }) => {
                if !text.text.is_empty() {
                    if !*saw_thinking {
                        emit_slot_event(
                            event_slot,
                            AiEvent::Stage(AiStage::Thinking),
                        );
                        *saw_thinking = true;
                    }
                    reasoning_buf.push_str(&text.text);
                    emit_slot_event(
                        event_slot,
                        AiEvent::ThinkingDelta(text.text),
                    );
                }
            }
            SessionUpdate::AgentMessageChunk(ContentChunk {
                content: ContentBlock::Text(text),
                ..
            }) => {
                if !text.text.is_empty() {
                    if !*saw_generating {
                        emit_slot_event(
                            event_slot,
                            AiEvent::Stage(AiStage::Generating),
                        );
                        *saw_generating = true;
                    }
                    text_buf.push_str(&text.text);
                    emit_slot_event(event_slot, AiEvent::TextDelta(text.text));
                }
            }
            SessionUpdate::ToolCall(tc) => {
                let id = tc.tool_call_id.0.to_string();
                let name = tc.name.unwrap_or(tc.title);
                if seen_tools.insert(id, name.clone()).is_none() {
                    *tool_calls_made += 1;
                }
                let status = map_tool_status(tc.status);
                if matches!(status, ToolCallStatus::Started) {
                    emit_slot_event(
                        event_slot,
                        AiEvent::Stage(AiStage::ToolRunning),
                    );
                }
                emit_slot_event(event_slot, AiEvent::ToolCall { name, status });
            }
            SessionUpdate::ToolCallUpdate(tcu) => {
                let id = tcu.tool_call_id.0.to_string();
                let resolved_name = tcu
                    .fields
                    .name
                    .or(tcu.fields.title)
                    .or_else(|| seen_tools.get(&id).cloned())
                    .unwrap_or_else(|| id.clone());
                if seen_tools.insert(id, resolved_name.clone()).is_none() {
                    *tool_calls_made += 1;
                }
                if let Some(raw_status) = tcu.fields.status {
                    let status = map_tool_status(raw_status);
                    emit_slot_event(
                        event_slot,
                        AiEvent::ToolCall {
                            name: resolved_name,
                            status,
                        },
                    );
                }
            }
            _ => {}
        }
    }

    fn map_tool_status(status: AcpToolCallStatus) -> ToolCallStatus {
        match status {
            AcpToolCallStatus::Pending | AcpToolCallStatus::InProgress => {
                ToolCallStatus::Started
            }
            AcpToolCallStatus::Completed => ToolCallStatus::Completed,
            AcpToolCallStatus::Failed => {
                ToolCallStatus::Failed("tool call failed".into())
            }
            _ => ToolCallStatus::Started,
        }
    }

    #[derive(Clone, Copy)]
    struct AcpProfileRef<'a> {
        spec_id: &'a str,
        command_override: Option<&'a str>,
        args_override: Option<&'a Vec<String>>,
        model: Option<&'a str>,
        session_mode_override: Option<&'a SessionMode>,
        permission_policy_override: Option<&'a PermissionPolicy>,
    }

    fn validate_acp_token(label: &str, value: &str) -> Result<(), AiError> {
        if value.chars().any(char::is_control) {
            return Err(AiError::InvalidConfig(format!(
                "ACP `{label}` must not contain control characters or newlines"
            )));
        }
        Ok(())
    }

    fn validate_acp_profile(
        profile: &AcpProfileRef<'_>,
    ) -> Result<(), AiError> {
        if let Some(cmd) = profile.command_override {
            validate_acp_token("command_override", cmd)?;
        }
        if let Some(m) = profile.model {
            validate_acp_token("model", m)?;
        }
        if let Some(args) = profile.args_override {
            for arg in args {
                validate_acp_token("args_override", arg)?;
            }
        }
        Ok(())
    }

    fn extract_acp_profile(
        profile: &ProviderProfile,
    ) -> Result<AcpProfileRef<'_>, AiError> {
        match profile {
            ProviderProfile::Acp {
                spec_id,
                command_override,
                args_override,
                model,
                session_mode_override,
                permission_policy_override,
            } => Ok(AcpProfileRef {
                spec_id,
                command_override: command_override.as_deref(),
                args_override: args_override.as_ref(),
                model: model.as_deref(),
                session_mode_override: session_mode_override.as_ref(),
                permission_policy_override: permission_policy_override.as_ref(),
            }),
            _ => Err(AiError::InvalidConfig(
                "expected ProviderProfile::Acp for ACP runtime".into(),
            )),
        }
    }

    fn resolve_launch(
        registry: &AiRegistry,
        profile: AcpProfileRef<'_>,
        env: &ProcessEnv,
    ) -> Result<ResolvedLaunch, AiError> {
        let spec = registry
            .acp_spec(profile.spec_id)
            .ok_or_else(|| AiError::UnknownSpec(profile.spec_id.to_owned()))?
            .clone();

        let (program, inline_args) =
            if let Some(override_cmd) = profile.command_override {
                let trimmed = override_cmd.trim();
                if trimmed.is_empty() {
                    return Err(AiError::InvalidConfig(format!(
                        "ACP command_override for `{}` must not be empty",
                        spec.id
                    )));
                }
                if let Some(direct) = env.resolve_executable(trimmed) {
                    (direct, Vec::new())
                } else {
                    let tokens = split_command_tokens(trimmed);
                    let head = tokens.first().ok_or_else(|| {
                        AiError::InvalidConfig(format!(
                            "ACP command_override for `{}` must not be empty",
                            spec.id
                        ))
                    })?;
                    let resolved =
                        env.resolve_executable(head).ok_or_else(|| {
                            AiError::Process(format!(
                                "ACP command_override `{head}` for `{}` could \
                                 not be resolved",
                                spec.id
                            ))
                        })?;
                    (resolved, tokens[1..].to_vec())
                }
            } else {
                let found = spec
                    .executables
                    .iter()
                    .map(String::as_str)
                    .filter(|exe| !exe.trim().is_empty())
                    .find_map(|exe| env.resolve_executable(exe));

                if let Some(path) = found {
                    (path, Vec::new())
                } else {
                    return Err(missing_acp_executable_error(&spec, env));
                }
            };

        let (primary_args, fallback_args) =
            if let Some(override_args) = profile.args_override {
                let mut combined = inline_args;
                combined.extend(override_args.iter().cloned());
                (combined, None)
            } else if !inline_args.is_empty() {
                (inline_args, None)
            } else {
                let fallback = (!spec.fallback_args.is_empty()
                    && spec.fallback_args != spec.default_args)
                    .then(|| spec.fallback_args.clone());
                (spec.default_args.clone(), fallback)
            };

        Ok(ResolvedLaunch {
            spec,
            program,
            primary_args,
            fallback_args,
        })
    }

    fn split_command_tokens(raw: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        let mut current = String::new();
        let mut quote: Option<char> = None;

        for ch in raw.chars() {
            match quote {
                Some(q) if ch == q => quote = None,
                None if ch == '\'' || ch == '"' => quote = Some(ch),
                None if ch.is_whitespace() => {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                }
                Some(_) | None => current.push(ch),
            }
        }
        if !current.is_empty() {
            tokens.push(current);
        }
        tokens
    }

    fn missing_acp_executable_error(
        spec: &AcpSpec,
        env: &ProcessEnv,
    ) -> AiError {
        match &spec.launch_kind {
            AcpLaunchKind::OfficialAdapter {
                base_clis,
                fallback_npx,
            }
            | AcpLaunchKind::CommunityAdapter {
                base_clis,
                fallback_npx,
            } => {
                let base_cli_path = base_clis
                    .iter()
                    .find_map(|cli| env.resolve_executable(cli));
                let install = spec.install_hint.as_deref().unwrap_or(&spec.id);
                let npx_part = fallback_npx
                    .as_deref()
                    .map(|npx| {
                        format!(
                            " or pass command_override to run `{npx}` \
                             (NeedsAdapter)"
                        )
                    })
                    .unwrap_or_default();
                if let Some(cli_path) = base_cli_path {
                    AiError::Process(format!(
                        "ACP adapter for `{}` is missing (base CLI found at \
                         `{}`); install via `{install}`{npx_part}",
                        spec.display_name,
                        cli_path.display()
                    ))
                } else {
                    AiError::Process(format!(
                        "ACP adapter `{}` executable not found (candidates: \
                         {:?}); install via `{install}`{npx_part}",
                        spec.id, spec.executables
                    ))
                }
            }
            AcpLaunchKind::Native | AcpLaunchKind::UserSpec => {
                if spec.executables.is_empty()
                    || spec.executables.iter().all(|e| e.trim().is_empty())
                {
                    AiError::InvalidConfig(format!(
                        "ACP spec `{}` has no configured executable; provide \
                         command_override",
                        spec.id
                    ))
                } else {
                    let hint = spec
                        .install_hint
                        .as_deref()
                        .map(|h| format!("; install via `{h}`"))
                        .unwrap_or_default();
                    AiError::Process(format!(
                        "ACP agent `{}` executable not found (candidates: \
                         {:?}){hint}",
                        spec.id, spec.executables
                    ))
                }
            }
        }
    }

    fn resolve_working_dir(dir: Option<&Path>) -> Result<PathBuf, AiError> {
        let base = std::env::current_dir()?;
        let Some(dir) = dir else {
            return Ok(base);
        };
        let joined = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            base.join(dir)
        };
        Ok(std::fs::canonicalize(&joined).unwrap_or(joined))
    }

    fn validate_dispatch_capabilities(
        task: &TaskDispatch,
        warnings: &mut Vec<String>,
    ) -> Result<(), AiError> {
        if !task.in_process_tools.is_empty() {
            let msg = "ACP runtime does not support in_process_tools across \
                       process boundaries (use McpServerSpec instead)";
            match task.capability_policy {
                CapabilityPolicy::Strict => {
                    return Err(AiError::UnsupportedCapability(msg.into()));
                }
                CapabilityPolicy::BestEffort => warnings.push(msg.into()),
            }
        }
        if !task.subagents.is_empty() {
            let msg = "ACP runtime does not support host-declared subagents \
                       natively";
            match task.capability_policy {
                CapabilityPolicy::Strict => {
                    return Err(AiError::UnsupportedCapability(msg.into()));
                }
                CapabilityPolicy::BestEffort => warnings.push(msg.into()),
            }
        }
        Ok(())
    }

    struct ConvertedMcp {
        servers: Vec<McpServer>,
        skipped_http: Vec<String>,
    }

    fn convert_mcp_servers(
        specs: &[McpServerSpec],
        supports_http: bool,
        policy: CapabilityPolicy,
        warnings: &mut Vec<String>,
    ) -> Result<ConvertedMcp, AiError> {
        let mut out = Vec::with_capacity(specs.len());
        let mut skipped_http = Vec::new();
        for spec in specs {
            match spec {
                McpServerSpec::Stdio {
                    name,
                    command,
                    args,
                    env,
                } => {
                    let env_vars = env
                        .iter()
                        .map(|(k, v)| EnvVariable::new(k, v))
                        .collect();
                    out.push(McpServer::Stdio(
                        McpServerStdio::new(name, command)
                            .args(args.clone())
                            .env(env_vars),
                    ));
                }
                McpServerSpec::StreamableHttp { name, url, headers } => {
                    if !supports_http {
                        let msg = format!(
                            "ACP agent does not advertise \
                             mcpCapabilities.http for MCP server `{name}`"
                        );
                        match policy {
                            CapabilityPolicy::Strict => {
                                return Err(AiError::UnsupportedCapability(
                                    msg,
                                ));
                            }
                            CapabilityPolicy::BestEffort => {
                                warnings.push(msg);
                                skipped_http.push(name.clone());
                                continue;
                            }
                        }
                    }
                    let hdrs = headers
                        .iter()
                        .map(|(k, v)| HttpHeader::new(k, v))
                        .collect();
                    out.push(McpServer::Http(
                        McpServerHttp::new(name, url).headers(hdrs),
                    ));
                }
            }
        }
        Ok(ConvertedMcp {
            servers: out,
            skipped_http,
        })
    }

    async fn apply_requested_model(
        cx: &ConnectionTo<Agent>,
        sess_resp: &NewSessionResponse,
        init_resp: &InitializeResponse,
        spec_id: &str,
        requested_model: Option<&str>,
        policy: CapabilityPolicy,
        warnings: &mut Vec<String>,
    ) -> Result<String, AiError> {
        let config_opts = sess_resp.config_options.as_deref().unwrap_or(&[]);
        let model_opt = find_model_config_option(config_opts);
        let fallback_name = init_resp
            .agent_info
            .as_ref()
            .map_or_else(|| spec_id.to_owned(), |i| i.name.clone());

        let Some(req_model) = requested_model else {
            let current = model_opt.and_then(|opt| match &opt.kind {
                SessionConfigKind::Select(sel) => {
                    Some(sel.current_value.0.to_string())
                }
                _ => None,
            });
            return Ok(current.unwrap_or(fallback_name));
        };

        let Some(opt) = model_opt else {
            let msg = format!(
                "ACP agent `{spec_id}` did not advertise a model config \
                 option; requested model `{req_model}` could not be set"
            );
            match policy {
                CapabilityPolicy::Strict => {
                    return Err(AiError::UnsupportedCapability(msg));
                }
                CapabilityPolicy::BestEffort => {
                    warnings.push(msg);
                    return Ok(fallback_name);
                }
            }
        };

        let set_req = SetSessionConfigOptionRequest::new(
            sess_resp.session_id.clone(),
            opt.id.clone(),
            SessionConfigOptionValue::value_id(req_model.to_owned()),
        );
        match cx.send_request(set_req).block_task().await {
            Ok(_) => Ok(req_model.to_owned()),
            Err(err) => {
                let msg = format!(
                    "ACP agent `{spec_id}` rejected model `{req_model}`: {err}"
                );
                match policy {
                    CapabilityPolicy::Strict => {
                        Err(AiError::UnsupportedCapability(msg))
                    }
                    CapabilityPolicy::BestEffort => {
                        warnings.push(msg);
                        Ok(fallback_name)
                    }
                }
            }
        }
    }

    fn find_model_config_option(
        opts: &[SessionConfigOption],
    ) -> Option<&SessionConfigOption> {
        opts.iter()
            .find(|opt| {
                matches!(opt.category, Some(SessionConfigOptionCategory::Model))
            })
            .or_else(|| {
                opts.iter()
                    .find(|opt| opt.id.0.eq_ignore_ascii_case("model"))
            })
    }

    fn extract_models_from_config(
        opts: &[SessionConfigOption],
        spec_id: &str,
    ) -> Vec<DiscoveredModel> {
        let Some(opt) = find_model_config_option(opts) else {
            return Vec::new();
        };
        let SessionConfigKind::Select(sel) = &opt.kind else {
            return Vec::new();
        };
        let mut out = Vec::new();
        match &sel.options {
            SessionConfigSelectOptions::Ungrouped(items) => {
                for item in items {
                    out.push(DiscoveredModel {
                        id: item.value.0.to_string(),
                        label: item.name.clone(),
                        provider: Some(spec_id.to_owned()),
                    });
                }
            }
            SessionConfigSelectOptions::Grouped(groups) => {
                for group in groups {
                    for item in &group.options {
                        out.push(DiscoveredModel {
                            id: item.value.0.to_string(),
                            label: item.name.clone(),
                            provider: Some(spec_id.to_owned()),
                        });
                    }
                }
            }
            _ => {}
        }
        out
    }

    fn build_prompt_blocks(task: &TaskDispatch) -> Vec<ContentBlock> {
        let mut blocks = Vec::new();

        let instr = task.instruction.trim();
        if !instr.is_empty() {
            blocks.push(ContentBlock::Text(TextContent::new(format!(
                "[System Instruction]\n{instr}"
            ))));
        }

        for skill in &task.skills {
            blocks.push(ContentBlock::Text(TextContent::new(
                format_skill_block(skill, task.skill_mode),
            )));
        }

        match &task.input {
            TaskInput::Text(text) => {
                if !text.is_empty() || blocks.is_empty() {
                    blocks.push(ContentBlock::Text(TextContent::new(
                        text.clone(),
                    )));
                }
            }
            TaskInput::Messages(msgs) => {
                for msg in msgs {
                    let rendered = if msg.role.eq_ignore_ascii_case("user") {
                        msg.content.clone()
                    } else {
                        format!("[{}]: {}", msg.role, msg.content)
                    };
                    blocks.push(ContentBlock::Text(TextContent::new(rendered)));
                }
                if blocks.is_empty() {
                    blocks.push(ContentBlock::Text(TextContent::new("")));
                }
            }
        }

        blocks
    }

    fn format_skill_block(
        skill: &SkillSpec,
        mode: SkillInjectionMode,
    ) -> String {
        match mode {
            SkillInjectionMode::Inline => {
                format!(
                    "<skill name=\"{}\" description=\"{}\">\n{}\n</skill>",
                    skill.name, skill.description, skill.body
                )
            }
            SkillInjectionMode::ProgressiveDisclosure => {
                if let Some(ref dir) = skill.dir {
                    format!(
                        "<skill name=\"{}\" description=\"{}\" path=\"{}\" />",
                        skill.name,
                        skill.description,
                        dir.join("SKILL.md").display()
                    )
                } else {
                    format!(
                        "<skill name=\"{}\" description=\"{}\">\n{}\n</skill>",
                        skill.name, skill.description, skill.body
                    )
                }
            }
        }
    }

    fn evaluate_permission(
        policy: &PermissionPolicy,
        req: &RequestPermissionRequest,
    ) -> RequestPermissionOutcome {
        let tool_name = req
            .tool_call
            .fields
            .name
            .as_deref()
            .or(req.tool_call.fields.title.as_deref())
            .unwrap_or("");
        let raw_input = req
            .tool_call
            .fields
            .raw_input
            .as_ref()
            .unwrap_or(&serde_json::Value::Null);

        let allowed = match policy {
            PermissionPolicy::DenyAll => false,
            PermissionPolicy::AllowAll => true,
            PermissionPolicy::AllowReadOnly => {
                is_read_only_tool(req.tool_call.fields.kind, tool_name)
            }
            PermissionPolicy::Custom(pred) => pred(tool_name, raw_input),
        };

        select_permission_option(&req.options, allowed)
    }

    fn is_read_only_tool(kind: Option<ToolKind>, name: &str) -> bool {
        match kind {
            Some(
                ToolKind::Read
                | ToolKind::Search
                | ToolKind::Fetch
                | ToolKind::Think,
            ) => true,
            Some(
                ToolKind::Edit
                | ToolKind::Delete
                | ToolKind::Move
                | ToolKind::Execute
                | ToolKind::SwitchMode,
            ) => false,
            Some(ToolKind::Other | _) | None => {
                let lower = name.trim().to_ascii_lowercase();
                [
                    "read", "list", "get", "search", "find", "grep", "glob",
                    "view", "inspect", "stat",
                ]
                .iter()
                .any(|prefix| lower.starts_with(prefix))
            }
        }
    }

    fn select_permission_option(
        options: &[PermissionOption],
        allowed: bool,
    ) -> RequestPermissionOutcome {
        let chosen = if allowed {
            options
                .iter()
                .find(|o| o.kind == PermissionOptionKind::AllowOnce)
                .or_else(|| {
                    options
                        .iter()
                        .find(|o| o.kind == PermissionOptionKind::AllowAlways)
                })
        } else {
            options
                .iter()
                .find(|o| o.kind == PermissionOptionKind::RejectOnce)
                .or_else(|| {
                    options
                        .iter()
                        .find(|o| o.kind == PermissionOptionKind::RejectAlways)
                })
        };

        match chosen {
            Some(opt) => RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(opt.option_id.clone()),
            ),
            None => RequestPermissionOutcome::Cancelled,
        }
    }

    fn compute_config_fingerprint(
        spec_id: &str,
        program: &Path,
        args: &[String],
        abs_cwd: &Path,
        mcp_servers: &[McpServerSpec],
    ) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hash_len_prefixed(&mut hasher, spec_id.as_bytes());
        hash_len_prefixed(&mut hasher, program.to_string_lossy().as_bytes());
        hasher.update((args.len() as u64).to_le_bytes());
        for arg in args {
            hash_len_prefixed(&mut hasher, arg.as_bytes());
        }
        hash_len_prefixed(&mut hasher, abs_cwd.to_string_lossy().as_bytes());
        let mcp_json = serde_json::to_vec(mcp_servers).unwrap_or_default();
        hash_len_prefixed(&mut hasher, &mcp_json);
        hasher.finalize().into()
    }

    fn hash_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }

    struct SpawnedAcpChild {
        child: Child,
        stdin: tokio::process::ChildStdin,
        stdout: tokio::process::ChildStdout,
        stderr_buf: Arc<StdMutex<String>>,
    }

    fn spawn_acp_child(
        program: &Path,
        args: &[String],
        abs_cwd: &Path,
        env: &ProcessEnv,
    ) -> Result<SpawnedAcpChild, AiError> {
        let adapter = ProcessAdapterFactory::create_for(env.os);
        let prepared = adapter.prepare_batch_invocation(program, args, env);

        let mut cmd = Command::new(&prepared.program);
        cmd.args(&prepared.args);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.env("TERM", "dumb");
        cmd.env("NO_COLOR", "1");
        cmd.env(
            "PATH",
            env.enriched_path_var_for(&[&prepared.program, program]),
        );
        cmd.current_dir(abs_cwd);
        cmd.kill_on_drop(true);

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(|err| {
            AiError::Process(format!(
                "failed to spawn ACP agent `{}`: {err}",
                prepared.program.display()
            ))
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            AiError::Process("failed to capture ACP child stdin".into())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            AiError::Process("failed to capture ACP child stdout".into())
        })?;
        let stderr = child.stderr.take();

        let stderr_buf = Arc::new(StdMutex::new(String::new()));
        if let Some(mut stderr_pipe) = stderr {
            let buf_clone = Arc::clone(&stderr_buf);
            tokio::spawn(async move {
                let mut tmp = [0_u8; 4096];
                while let Ok(n) = stderr_pipe.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    let chunk = String::from_utf8_lossy(&tmp[..n]);
                    let mut guard = buf_clone
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    guard.push_str(&chunk);
                    if guard.len() > STDERR_CAPTURE_LIMIT {
                        let excess = guard.len() - STDERR_CAPTURE_LIMIT;
                        let mut cut = excess;
                        while cut < guard.len() && !guard.is_char_boundary(cut)
                        {
                            cut += 1;
                        }
                        guard.drain(..cut);
                    }
                }
            });
        }

        Ok(SpawnedAcpChild {
            child,
            stdin,
            stdout,
            stderr_buf,
        })
    }

    async fn reap_oneshot_child(child: &mut Child) {
        if matches!(child.try_wait(), Ok(None))
            && tokio::time::timeout(ONESHOT_EXIT_GRACE, child.wait())
                .await
                .is_err()
        {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return;
        }
        let _ = child.wait().await;
    }

    #[derive(Clone, Copy)]
    enum RaceAbort {
        Cancelled,
        TimedOut(Duration),
    }

    async fn race_op_cancel_timeout<F, T>(
        cancel: Option<&CancelToken>,
        timeout: Duration,
        fut: F,
    ) -> Result<T, RaceAbort>
    where
        F: std::future::Future<Output = T>,
    {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(RaceAbort::Cancelled);
        }

        let work_fut = std::pin::pin!(fut);
        let sleep_fut = std::pin::pin!(tokio::time::sleep(timeout));
        let work_or_timeout = futures::future::select(work_fut, sleep_fut);

        if let Some(tok) = cancel {
            let cancel_fut = std::pin::pin!(tok.cancelled());
            let w_or_t = std::pin::pin!(work_or_timeout);
            match futures::future::select(cancel_fut, w_or_t).await {
                futures::future::Either::Left(((), _)) => {
                    Err(RaceAbort::Cancelled)
                }
                futures::future::Either::Right((either, _)) => match either {
                    futures::future::Either::Left((out, _)) => Ok(out),
                    futures::future::Either::Right(((), _)) => {
                        Err(RaceAbort::TimedOut(timeout))
                    }
                },
            }
        } else {
            match work_or_timeout.await {
                futures::future::Either::Left((out, _)) => Ok(out),
                futures::future::Either::Right(((), _)) => {
                    Err(RaceAbort::TimedOut(timeout))
                }
            }
        }
    }

    async fn race_cancel_async<F, T>(
        cancel: Option<&CancelToken>,
        fut: F,
    ) -> Result<T, ()>
    where
        F: std::future::Future<Output = T>,
    {
        let Some(tok) = cancel else {
            return Ok(fut.await);
        };
        if tok.is_cancelled() {
            return Err(());
        }
        let cancel_fut = std::pin::pin!(tok.cancelled());
        let work_fut = std::pin::pin!(fut);
        match futures::future::select(cancel_fut, work_fut).await {
            futures::future::Either::Left(((), _)) => Err(()),
            futures::future::Either::Right((out, _)) => Ok(out),
        }
    }

    const AI_DOCK_ERR_MARKER: &str = "__AI_DOCK_ERR__:";

    fn ai_err_to_acp_error(err: &AiError) -> agent_client_protocol::Error {
        let tag = match err {
            AiError::Cancelled => "CANCELLED",
            AiError::Timeout(dur) => {
                return agent_client_protocol::Error::internal_error().data(
                    format!("{AI_DOCK_ERR_MARKER}TIMEOUT:{}", dur.as_millis()),
                );
            }
            AiError::UnsupportedCapability(_) => "UNSUPPORTED_CAP",
            AiError::InvalidConfig(_) => "INVALID_CONFIG",
            _ => "OTHER",
        };
        agent_client_protocol::Error::internal_error()
            .data(format!("{AI_DOCK_ERR_MARKER}{tag}:{err}"))
    }

    fn race_err_to_acp_error(err: RaceAbort) -> agent_client_protocol::Error {
        match err {
            RaceAbort::Cancelled => ai_err_to_acp_error(&AiError::Cancelled),
            RaceAbort::TimedOut(dur) => {
                ai_err_to_acp_error(&AiError::Timeout(dur))
            }
        }
    }

    fn try_extract_embedded_ai_error(
        err: &agent_client_protocol::Error,
    ) -> Option<AiError> {
        let raw = err.data.as_ref().and_then(|v| v.as_str())?;
        let rest = raw.strip_prefix(AI_DOCK_ERR_MARKER)?;
        if rest.starts_with("CANCELLED:") {
            return Some(AiError::Cancelled);
        }
        if let Some(ms_str) = rest.strip_prefix("TIMEOUT:") {
            let ms = ms_str.parse::<u64>().unwrap_or(0);
            return Some(AiError::Timeout(Duration::from_millis(ms)));
        }
        if let Some(msg) = rest.strip_prefix("UNSUPPORTED_CAP:") {
            let clean =
                msg.strip_prefix("unsupported capability: ").unwrap_or(msg);
            return Some(AiError::UnsupportedCapability(clean.to_owned()));
        }
        if let Some(msg) = rest.strip_prefix("INVALID_CONFIG:") {
            let clean =
                msg.strip_prefix("invalid configuration: ").unwrap_or(msg);
            return Some(AiError::InvalidConfig(clean.to_owned()));
        }
        None
    }

    fn format_acp_process_error(
        spec_id: &str,
        acp_err: &agent_client_protocol::Error,
        stderr_tail: &str,
    ) -> AiError {
        let tail = first_line_snippet(stderr_tail, 240);
        if tail.is_empty() {
            AiError::Process(format!("ACP agent `{spec_id}` failed: {acp_err}"))
        } else {
            AiError::Process(format!(
                "ACP agent `{spec_id}` failed: {acp_err} (stderr: {tail})"
            ))
        }
    }

    #[cfg(test)]
    mod tests {
        use std::ffi::OsString;
        use std::fs;
        use std::path::PathBuf;
        use std::sync::Arc;

        use agent_client_protocol::v1::schema::{
            PermissionOption, PermissionOptionId, PermissionOptionKind,
            RequestPermissionOutcome, RequestPermissionRequest,
            SessionConfigOption, SessionConfigOptionCategory,
            SessionConfigSelectOption, ToolCallId, ToolCallUpdate,
            ToolCallUpdateFields, ToolKind,
        };
        use tempfile::TempDir;

        use super::{
            AcpProfileRef, compute_config_fingerprint, convert_mcp_servers,
            evaluate_permission, extract_models_from_config, resolve_launch,
            validate_dispatch_capabilities,
        };
        use crate::error::AiError;
        use crate::process::{HostOs, ProcessEnv};
        use crate::registry::AiRegistry;
        use crate::types::{
            CapabilityPolicy, McpServerSpec, PermissionPolicy, SubagentSpec,
            TaskDispatch, ToolDef, ToolExecutor,
        };

        struct NoopTool;

        impl ToolExecutor for NoopTool {
            fn execute<'a>(
                &'a self,
                _args: serde_json::Value,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<serde_json::Value, String>,
                        > + Send
                        + 'a,
                >,
            > {
                Box::pin(async { Ok(serde_json::json!({})) })
            }
        }

        fn empty_env(dir: &TempDir) -> ProcessEnv {
            ProcessEnv {
                os: HostOs::current(),
                home: Some(dir.path().to_path_buf()),
                path: OsString::from(dir.path()),
                local_app_data: None,
                app_data: None,
                extra_dirs: Vec::new(),
                use_login_shell_fallback: false,
            }
        }

        #[test]
        fn resolve_launch_fails_fast_with_needs_adapter_hint_for_missing_adapter()
         {
            let dir = TempDir::new().unwrap();
            let base_cli = dir.path().join("claude");
            fs::write(&base_cli, "#!/bin/sh\n").unwrap();

            let registry = AiRegistry::with_builtins().build();
            let env = empty_env(&dir);
            let err = resolve_launch(
                &registry,
                AcpProfileRef {
                    spec_id: "claude",
                    command_override: None,
                    args_override: None,
                    model: None,
                    session_mode_override: None,
                    permission_policy_override: None,
                },
                &env,
            )
            .unwrap_err();

            match err {
                AiError::Process(msg) => {
                    assert!(
                        msg.contains("NeedsAdapter"),
                        "expected NeedsAdapter in {msg}"
                    );
                    assert!(
                        msg.contains(
                            "npx -y @agentclientprotocol/claude-agent-acp"
                        ),
                        "expected fallback_npx hint in {msg}"
                    );
                }
                other => panic!("expected AiError::Process, got {other:?}"),
            }
        }

        #[test]
        fn resolve_launch_preserves_fallback_args_unless_overridden() {
            let dir = TempDir::new().unwrap();
            let qwen_bin = dir.path().join("qwen");
            fs::write(&qwen_bin, "#!/bin/sh\n").unwrap();

            let registry = AiRegistry::with_builtins().build();
            let env = empty_env(&dir);
            let resolved = resolve_launch(
                &registry,
                AcpProfileRef {
                    spec_id: "qwen",
                    command_override: None,
                    args_override: None,
                    model: None,
                    session_mode_override: None,
                    permission_policy_override: None,
                },
                &env,
            )
            .unwrap();
            assert_eq!(resolved.primary_args, vec!["--acp"]);
            assert_eq!(
                resolved.fallback_args.as_deref(),
                Some(&["--experimental-acp".to_owned()][..])
            );

            let custom_args = vec!["--custom".to_owned()];
            let overridden = resolve_launch(
                &registry,
                AcpProfileRef {
                    spec_id: "qwen",
                    command_override: None,
                    args_override: Some(&custom_args),
                    model: None,
                    session_mode_override: None,
                    permission_policy_override: None,
                },
                &env,
            )
            .unwrap();
            assert_eq!(overridden.primary_args, vec!["--custom"]);
            assert!(overridden.fallback_args.is_none());
        }

        #[test]
        fn permission_policy_evaluates_read_write_and_custom_predicates() {
            let make_req = |title: &str, kind: ToolKind| {
                let mut fields = ToolCallUpdateFields::new();
                fields.title = Some(title.into());
                fields.kind = Some(kind);
                RequestPermissionRequest::new(
                    "sess-1",
                    ToolCallUpdate::new(ToolCallId::new("tc-1"), fields),
                    vec![
                        PermissionOption::new(
                            PermissionOptionId::new("allow_once"),
                            "Allow once",
                            PermissionOptionKind::AllowOnce,
                        ),
                        PermissionOption::new(
                            PermissionOptionId::new("reject_once"),
                            "Reject once",
                            PermissionOptionKind::RejectOnce,
                        ),
                    ],
                )
            };

            let ro = make_req("read_file", ToolKind::Read);
            let wr = make_req("write_file", ToolKind::Edit);

            let pick_id = |out: RequestPermissionOutcome| match out {
                RequestPermissionOutcome::Selected(s) => s.option_id.0,
                _ => Arc::from("cancelled"),
            };

            assert_eq!(
                &*pick_id(evaluate_permission(&PermissionPolicy::DenyAll, &ro)),
                "reject_once"
            );
            assert_eq!(
                &*pick_id(evaluate_permission(
                    &PermissionPolicy::AllowReadOnly,
                    &ro
                )),
                "allow_once"
            );
            assert_eq!(
                &*pick_id(evaluate_permission(
                    &PermissionPolicy::AllowReadOnly,
                    &wr
                )),
                "reject_once"
            );
            assert_eq!(
                &*pick_id(evaluate_permission(
                    &PermissionPolicy::AllowAll,
                    &wr
                )),
                "allow_once"
            );

            let custom = PermissionPolicy::Custom(Arc::new(|name, _| {
                name == "write_file"
            }));
            assert_eq!(
                &*pick_id(evaluate_permission(&custom, &ro)),
                "reject_once"
            );
            assert_eq!(
                &*pick_id(evaluate_permission(&custom, &wr)),
                "allow_once"
            );
        }

        #[test]
        fn config_fingerprint_detects_cwd_and_mcp_changes() {
            let base = compute_config_fingerprint(
                "custom",
                &PathBuf::from("/bin/agent"),
                &["--acp".into()],
                &PathBuf::from("/work/a"),
                &[],
            );
            let same = compute_config_fingerprint(
                "custom",
                &PathBuf::from("/bin/agent"),
                &["--acp".into()],
                &PathBuf::from("/work/a"),
                &[],
            );
            let diff_cwd = compute_config_fingerprint(
                "custom",
                &PathBuf::from("/bin/agent"),
                &["--acp".into()],
                &PathBuf::from("/work/b"),
                &[],
            );
            let diff_mcp = compute_config_fingerprint(
                "custom",
                &PathBuf::from("/bin/agent"),
                &["--acp".into()],
                &PathBuf::from("/work/a"),
                &[McpServerSpec::stdio("s1", "/bin/s1", Vec::<String>::new())],
            );

            assert_eq!(base, same);
            assert_ne!(base, diff_cwd);
            assert_ne!(base, diff_mcp);
        }

        #[test]
        fn capability_checks_enforce_strict_vs_best_effort() {
            let tool =
                ToolDef::new("t", "d", serde_json::json!({"type": "object"}))
                    .with_executor(Arc::new(NoopTool));
            let strict_task = TaskDispatch::new("strict", "sys")
                .with_in_process_tool(tool.clone())
                .with_subagent(SubagentSpec::new("sub", "d", "i"))
                .with_capability_policy(CapabilityPolicy::Strict);
            let mut strict_warnings = Vec::new();
            assert!(matches!(
                validate_dispatch_capabilities(
                    &strict_task,
                    &mut strict_warnings
                ),
                Err(AiError::UnsupportedCapability(_))
            ));

            let best_task = TaskDispatch::new("best", "sys")
                .with_in_process_tool(tool)
                .with_subagent(SubagentSpec::new("sub", "d", "i"))
                .with_capability_policy(CapabilityPolicy::BestEffort);
            let mut best_warnings = Vec::new();
            validate_dispatch_capabilities(&best_task, &mut best_warnings)
                .unwrap();
            assert_eq!(best_warnings.len(), 2);

            let http_mcp = vec![McpServerSpec::http(
                "remote",
                "https://mcp.example.com/mcp",
            )];
            let mut http_warnings = Vec::new();
            let converted = convert_mcp_servers(
                &http_mcp,
                false,
                CapabilityPolicy::BestEffort,
                &mut http_warnings,
            )
            .unwrap();
            assert_eq!(converted.servers.len(), 0);
            assert_eq!(converted.skipped_http, vec!["remote".to_owned()]);
            assert_eq!(http_warnings.len(), 1);
            assert!(matches!(
                convert_mcp_servers(
                    &http_mcp,
                    false,
                    CapabilityPolicy::Strict,
                    &mut http_warnings,
                ),
                Err(AiError::UnsupportedCapability(_))
            ));
        }

        #[test]
        fn in_flight_guard_tracks_concurrent_counts_across_out_of_order_drops()
        {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::{Mutex as StdMutex, PoisonError};
            use std::time::Instant;

            use super::InFlightGuard;

            let t0 = Instant::now();
            let counter = Arc::new(AtomicUsize::new(0));
            let last_activity = Arc::new(StdMutex::new(t0));

            let g1 = InFlightGuard::acquire(&counter, &last_activity);
            let g2 = InFlightGuard::acquire(&counter, &last_activity);
            assert_eq!(counter.load(Ordering::Acquire), 2);

            drop(g1);
            assert_eq!(counter.load(Ordering::Acquire), 1);

            drop(g2);
            assert_eq!(counter.load(Ordering::Acquire), 0);
            let t_after =
                *last_activity.lock().unwrap_or_else(PoisonError::into_inner);
            assert!(t_after >= t0);
        }

        #[test]
        fn extract_models_reads_model_category_select_options() {
            let opt = SessionConfigOption::select(
                "model",
                "Model",
                "claude-sonnet",
                vec![
                    SessionConfigSelectOption::new(
                        "claude-sonnet",
                        "Claude Sonnet",
                    ),
                    SessionConfigSelectOption::new(
                        "claude-opus",
                        "Claude Opus",
                    ),
                ],
            )
            .category(SessionConfigOptionCategory::Model);

            let models = extract_models_from_config(&[opt], "claude");
            assert_eq!(models.len(), 2);
            assert_eq!(models[0].id, "claude-sonnet");
            assert_eq!(models[1].label, "Claude Opus");
            assert_eq!(models[0].provider.as_deref(), Some("claude"));
        }

        #[test]
        fn builtin_agy_spec_uses_acp_subcommand_with_flag_fallback() {
            let dir = TempDir::new().unwrap();
            let agy_bin = dir.path().join("agy");
            fs::write(&agy_bin, "#!/bin/sh\n").unwrap();

            let registry = AiRegistry::with_builtins().build();
            let env = empty_env(&dir);
            let resolved = resolve_launch(
                &registry,
                AcpProfileRef {
                    spec_id: "agy",
                    command_override: None,
                    args_override: None,
                    model: None,
                    session_mode_override: None,
                    permission_policy_override: None,
                },
                &env,
            )
            .unwrap();
            assert_eq!(resolved.primary_args, vec!["acp"]);
            assert_eq!(
                resolved.fallback_args.as_deref(),
                Some(&["--acp".to_owned()][..])
            );
        }

        #[test]
        fn resolve_launch_splits_multi_token_command_override_and_preserves_paths_with_spaces()
         {
            let dir = TempDir::new().unwrap();
            let fake_npx = dir.path().join("fake-npx");
            fs::write(&fake_npx, "#!/bin/sh\n").unwrap();

            let spaced_dir = dir.path().join("Program Files");
            fs::create_dir_all(&spaced_dir).unwrap();
            let spaced_bin = spaced_dir.join("my-agent");
            fs::write(&spaced_bin, "#!/bin/sh\n").unwrap();

            let registry = AiRegistry::with_builtins().build();
            let env = empty_env(&dir);

            let multi = resolve_launch(
                &registry,
                AcpProfileRef {
                    spec_id: "codex",
                    command_override: Some(
                        "fake-npx -y @agentclientprotocol/codex-acp",
                    ),
                    args_override: None,
                    model: None,
                    session_mode_override: None,
                    permission_policy_override: None,
                },
                &env,
            )
            .unwrap();
            assert_eq!(multi.program, fake_npx);
            assert_eq!(
                multi.primary_args,
                vec!["-y", "@agentclientprotocol/codex-acp"]
            );
            assert!(multi.fallback_args.is_none());

            let extra = vec!["--flag".to_owned()];
            let multi_with_extra = resolve_launch(
                &registry,
                AcpProfileRef {
                    spec_id: "codex",
                    command_override: Some(
                        "fake-npx -y @agentclientprotocol/codex-acp",
                    ),
                    args_override: Some(&extra),
                    model: None,
                    session_mode_override: None,
                    permission_policy_override: None,
                },
                &env,
            )
            .unwrap();
            assert_eq!(
                multi_with_extra.primary_args,
                vec!["-y", "@agentclientprotocol/codex-acp", "--flag"]
            );

            let spaced_cmd = spaced_bin.to_string_lossy().into_owned();
            let spaced = resolve_launch(
                &registry,
                AcpProfileRef {
                    spec_id: "custom",
                    command_override: Some(&spaced_cmd),
                    args_override: None,
                    model: None,
                    session_mode_override: None,
                    permission_policy_override: None,
                },
                &env,
            )
            .unwrap();
            assert_eq!(spaced.program, spaced_bin);
            assert_eq!(spaced.primary_args.len(), 0);
        }
    }
}

#[cfg(feature = "acp")]
#[allow(
    unused_imports,
    reason = "consumed by AiDock and AdkRuntime in Stage 2 (B5/B6)"
)]
pub(crate) use runtime::AcpRuntime;
