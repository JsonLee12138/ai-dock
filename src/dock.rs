//! Unified async client dock orchestrating ADK, CLI, and ACP runtimes.

use crate::cancel::CancelToken;
use crate::detect::{DetectOptions, DetectionReport, LocalDetector};
use crate::error::AiError;
use crate::provision::{
    EnvProvisioner, ProvisionBundle, ProvisionReceipt, ProvisionStatus,
    ProvisionTarget,
};
use crate::registry::AiRegistry;
use crate::types::{
    AcpAuthStatus, ConnectionResult, ModelDiscoveryResult, ModelSpeedResult,
    ProbeOptions, ProviderProfile, TaskDispatch, TaskResult,
};

/// Unified async AI dock facade over ADK, CLI, and ACP runtimes.
#[derive(Clone, Debug)]
pub struct AiDock {
    registry: AiRegistry,
    #[cfg(feature = "cli")]
    cli: crate::cli::CliRuntime,
    #[cfg(feature = "acp")]
    acp: crate::acp::AcpRuntime,
    #[cfg(feature = "adk")]
    adk: crate::adk::AdkRuntime,
}

impl AiDock {
    /// Initializes an [`AiDock`] from an [`AiRegistry`].
    #[cfg_attr(
        not(any(feature = "adk", feature = "acp")),
        expect(
            clippy::missing_const_for_fn,
            reason = "initializes crypto provider and runtime handles when enabled"
        )
    )]
    pub fn new(registry: AiRegistry) -> Result<Self, AiError> {
        #[cfg(feature = "adk")]
        adk_core::ensure_crypto_provider();
        Ok(Self {
            registry,
            #[cfg(feature = "cli")]
            cli: crate::cli::CliRuntime::new(),
            #[cfg(feature = "acp")]
            acp: crate::acp::AcpRuntime::new(),
            #[cfg(feature = "adk")]
            adk: crate::adk::AdkRuntime::new()?,
        })
    }

    /// Returns a reference to the underlying [`AiRegistry`].
    pub const fn registry(&self) -> &AiRegistry {
        &self.registry
    }

    /// Probes all registered CLI tools on the local machine.
    #[cfg_attr(
        not(any(feature = "adk", feature = "acp", feature = "blocking")),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains runtime-free when only cli is enabled"
        )
    )]
    pub async fn detect_cli_tools(
        &self,
        opts: DetectOptions,
    ) -> Vec<DetectionReport> {
        #[cfg(any(feature = "adk", feature = "acp", feature = "blocking"))]
        {
            let registry = self.registry.clone();
            tokio::task::spawn_blocking(move || {
                LocalDetector::detect_cli_tools(&registry, &opts)
            })
            .await
            .unwrap_or_default()
        }
        #[cfg(not(any(
            feature = "adk",
            feature = "acp",
            feature = "blocking"
        )))]
        {
            LocalDetector::detect_cli_tools(&self.registry, &opts)
        }
    }

    /// Probes all registered ACP agents and adapter statuses on the local
    /// machine.
    #[cfg_attr(
        not(any(feature = "adk", feature = "acp", feature = "blocking")),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains runtime-free when only cli is enabled"
        )
    )]
    pub async fn detect_acp_agents(
        &self,
        opts: DetectOptions,
    ) -> Vec<DetectionReport> {
        #[cfg(any(feature = "adk", feature = "acp", feature = "blocking"))]
        {
            let registry = self.registry.clone();
            tokio::task::spawn_blocking(move || {
                LocalDetector::detect_acp_agents(&registry, &opts)
            })
            .await
            .unwrap_or_default()
        }
        #[cfg(not(any(
            feature = "adk",
            feature = "acp",
            feature = "blocking"
        )))]
        {
            LocalDetector::detect_acp_agents(&self.registry, &opts)
        }
    }

    /// Checks whether a [`ProvisionBundle`] is already synchronized on disk.
    #[cfg_attr(
        not(any(feature = "adk", feature = "acp", feature = "blocking")),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains runtime-free when only cli is enabled"
        )
    )]
    pub async fn check_provision(
        &self,
        target: &ProvisionTarget,
        bundle: &ProvisionBundle,
    ) -> Result<ProvisionStatus, AiError> {
        #[cfg(any(feature = "adk", feature = "acp", feature = "blocking"))]
        {
            let registry = self.registry.clone();
            let target = target.clone();
            let bundle = bundle.clone();
            tokio::task::spawn_blocking(move || {
                EnvProvisioner::check_provision(&registry, &target, &bundle)
            })
            .await
            .map_err(|err| {
                AiError::Runtime(format!("provision task failed: {err}"))
            })?
        }
        #[cfg(not(any(
            feature = "adk",
            feature = "acp",
            feature = "blocking"
        )))]
        {
            EnvProvisioner::check_provision(&self.registry, target, bundle)
        }
    }

    /// Idempotently synchronizes MCP servers and skills into `target`.
    #[cfg_attr(
        not(any(feature = "adk", feature = "acp", feature = "blocking")),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains runtime-free when only cli is enabled"
        )
    )]
    pub async fn provision(
        &self,
        target: &ProvisionTarget,
        bundle: &ProvisionBundle,
    ) -> Result<ProvisionReceipt, AiError> {
        #[cfg(any(feature = "adk", feature = "acp", feature = "blocking"))]
        {
            let registry = self.registry.clone();
            let target = target.clone();
            let bundle = bundle.clone();
            tokio::task::spawn_blocking(move || {
                EnvProvisioner::provision(&registry, &target, &bundle)
            })
            .await
            .map_err(|err| {
                AiError::Runtime(format!("provision task failed: {err}"))
            })?
        }
        #[cfg(not(any(
            feature = "adk",
            feature = "acp",
            feature = "blocking"
        )))]
        {
            EnvProvisioner::provision(&self.registry, target, bundle)
        }
    }

    /// Cleanly removes all artifacts provisioned under `app_namespace`.
    #[cfg_attr(
        not(any(feature = "adk", feature = "acp", feature = "blocking")),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains runtime-free when only cli is enabled"
        )
    )]
    pub async fn unprovision(
        &self,
        target: &ProvisionTarget,
        app_namespace: &str,
    ) -> Result<ProvisionReceipt, AiError> {
        #[cfg(any(feature = "adk", feature = "acp", feature = "blocking"))]
        {
            let registry = self.registry.clone();
            let target = target.clone();
            let app_namespace = app_namespace.to_owned();
            tokio::task::spawn_blocking(move || {
                EnvProvisioner::unprovision(&registry, &target, &app_namespace)
            })
            .await
            .map_err(|err| {
                AiError::Runtime(format!("unprovision task failed: {err}"))
            })?
        }
        #[cfg(not(any(
            feature = "adk",
            feature = "acp",
            feature = "blocking"
        )))]
        {
            EnvProvisioner::unprovision(&self.registry, target, app_namespace)
        }
    }

    /// Tests connectivity to the specified [`ProviderProfile`].
    pub async fn test_connection(
        &self,
        profile: &ProviderProfile,
    ) -> Result<ConnectionResult, AiError> {
        self.test_connection_with_options(profile, ProbeOptions::default())
            .await
    }

    /// Tests connectivity to the specified [`ProviderProfile`] with custom
    /// timeout and cancellation options.
    #[cfg_attr(
        not(any(
            feature = "adk",
            feature = "acp",
            all(feature = "cli", feature = "blocking")
        )),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains runtime-free when only cli is enabled"
        )
    )]
    pub async fn test_connection_with_options(
        &self,
        profile: &ProviderProfile,
        opts: ProbeOptions,
    ) -> Result<ConnectionResult, AiError> {
        if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(AiError::Cancelled);
        }
        match profile {
            ProviderProfile::AdkApi { .. } => {
                #[cfg(feature = "adk")]
                {
                    self.adk
                        .test_connection(&self.registry, profile, &opts)
                        .await
                }
                #[cfg(not(feature = "adk"))]
                {
                    Err(AiError::UnsupportedFeature("adk"))
                }
            }
            ProviderProfile::Cli { .. } => {
                #[cfg(feature = "cli")]
                {
                    #[cfg(any(
                        feature = "adk",
                        feature = "acp",
                        feature = "blocking"
                    ))]
                    {
                        let cli = self.cli.clone();
                        let registry = self.registry.clone();
                        let profile = profile.clone();
                        tokio::task::spawn_blocking(move || {
                            cli.test_connection(&registry, &profile, &opts)
                        })
                        .await
                        .map_err(|err| {
                            AiError::Process(format!(
                                "CLI connection test panicked: {err}"
                            ))
                        })?
                    }
                    #[cfg(not(any(
                        feature = "adk",
                        feature = "acp",
                        feature = "blocking"
                    )))]
                    {
                        self.cli.test_connection(&self.registry, profile, &opts)
                    }
                }
                #[cfg(not(feature = "cli"))]
                {
                    Err(AiError::UnsupportedFeature("cli"))
                }
            }
            ProviderProfile::Acp { .. } => {
                #[cfg(feature = "acp")]
                {
                    self.acp
                        .test_connection(&self.registry, profile, &opts)
                        .await
                }
                #[cfg(not(feature = "acp"))]
                {
                    Err(AiError::UnsupportedFeature("acp"))
                }
            }
        }
    }

    /// Discovers available models for the specified [`ProviderProfile`].
    pub async fn discover_models(
        &self,
        profile: &ProviderProfile,
    ) -> Result<ModelDiscoveryResult, AiError> {
        self.discover_models_with_options(profile, ProbeOptions::default())
            .await
    }

    /// Discovers available models for the specified [`ProviderProfile`] with
    /// custom timeout and cancellation options.
    #[cfg_attr(
        not(any(
            feature = "adk",
            feature = "acp",
            all(feature = "cli", feature = "blocking")
        )),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains runtime-free when only cli is enabled"
        )
    )]
    pub async fn discover_models_with_options(
        &self,
        profile: &ProviderProfile,
        opts: ProbeOptions,
    ) -> Result<ModelDiscoveryResult, AiError> {
        if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(AiError::Cancelled);
        }
        match profile {
            ProviderProfile::AdkApi { .. } => {
                #[cfg(feature = "adk")]
                {
                    self.adk
                        .discover_models(&self.registry, profile, &opts)
                        .await
                }
                #[cfg(not(feature = "adk"))]
                {
                    Err(AiError::UnsupportedFeature("adk"))
                }
            }
            ProviderProfile::Cli { .. } => {
                #[cfg(feature = "cli")]
                {
                    #[cfg(any(
                        feature = "adk",
                        feature = "acp",
                        feature = "blocking"
                    ))]
                    {
                        let cli = self.cli.clone();
                        let registry = self.registry.clone();
                        let profile = profile.clone();
                        tokio::task::spawn_blocking(move || {
                            cli.discover_models(&registry, &profile, &opts)
                        })
                        .await
                        .map_err(|err| {
                            AiError::Process(format!(
                                "CLI model discovery panicked: {err}"
                            ))
                        })?
                    }
                    #[cfg(not(any(
                        feature = "adk",
                        feature = "acp",
                        feature = "blocking"
                    )))]
                    {
                        self.cli.discover_models(&self.registry, profile, &opts)
                    }
                }
                #[cfg(not(feature = "cli"))]
                {
                    Err(AiError::UnsupportedFeature("cli"))
                }
            }
            ProviderProfile::Acp { .. } => {
                #[cfg(feature = "acp")]
                {
                    self.acp
                        .discover_models(&self.registry, profile, &opts)
                        .await
                }
                #[cfg(not(feature = "acp"))]
                {
                    Err(AiError::UnsupportedFeature("acp"))
                }
            }
        }
    }

    /// Probes ACP `initialize` capabilities, `authMethods`, and whether
    /// `session/new` succeeds without authentication.
    #[cfg_attr(
        not(feature = "acp"),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains uniform when acp feature is disabled"
        )
    )]
    pub async fn probe_acp_auth(
        &self,
        profile: &ProviderProfile,
        opts: ProbeOptions,
    ) -> Result<AcpAuthStatus, AiError> {
        #[cfg(feature = "acp")]
        {
            self.acp
                .probe_acp_auth(&self.registry, profile, &opts)
                .await
        }
        #[cfg(not(feature = "acp"))]
        {
            let _ = (profile, opts);
            Err(AiError::UnsupportedFeature("acp"))
        }
    }

    /// Executes ACP `authenticate` for `method_id` (defaulting to a 120s
    /// timeout for interactive OAuth flows) and verifies `session/new`.
    #[cfg_attr(
        not(feature = "acp"),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains uniform when acp feature is disabled"
        )
    )]
    pub async fn authenticate_acp(
        &self,
        profile: &ProviderProfile,
        method_id: &str,
        opts: ProbeOptions,
    ) -> Result<AcpAuthStatus, AiError> {
        #[cfg(feature = "acp")]
        {
            self.acp
                .authenticate_acp(&self.registry, profile, method_id, &opts)
                .await
        }
        #[cfg(not(feature = "acp"))]
        {
            let _ = (profile, method_id, opts);
            Err(AiError::UnsupportedFeature("acp"))
        }
    }

    /// Benchmarks a list of models concurrently with optional cancellation.
    #[cfg_attr(
        not(any(feature = "adk", feature = "acp")),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains runtime-free when only cli is enabled"
        )
    )]
    pub async fn benchmark_models<F>(
        &self,
        profile: &ProviderProfile,
        models: &[String],
        concurrency: usize,
        cancel: Option<&CancelToken>,
        on_progress: F,
    ) -> Vec<ModelSpeedResult>
    where
        F: Fn(&ModelSpeedResult) + Send + Sync,
    {
        if models.is_empty() || cancel.is_some_and(CancelToken::is_cancelled) {
            return Vec::new();
        }

        if let Some(disabled_feature) = missing_runtime_feature(profile) {
            let results: Vec<ModelSpeedResult> = models
                .iter()
                .map(|model| {
                    let res = ModelSpeedResult {
                        model: model.clone(),
                        ok: false,
                        elapsed_ms: 0,
                        ttft_ms: None,
                        budget_exhausted: false,
                        detail: format!(
                            "feature `{disabled_feature}` is not enabled in \
                             this build of ai-dock"
                        ),
                    };
                    on_progress(&res);
                    res
                })
                .collect();
            return results;
        }

        #[cfg(any(feature = "adk", feature = "acp"))]
        {
            use futures::stream::{self, StreamExt as _};

            let worker_limit = concurrency.max(1).min(models.len());
            let mut indexed: Vec<(usize, ModelSpeedResult)> =
                stream::iter(models.iter().cloned().enumerate())
                    .map(|(idx, model)| {
                        let on_progress_ref = &on_progress;
                        async move {
                            if cancel.is_some_and(CancelToken::is_cancelled) {
                                return None;
                            }
                            let res = self
                                .probe_single_model(profile, &model, cancel)
                                .await;
                            on_progress_ref(&res);
                            Some((idx, res))
                        }
                    })
                    .buffer_unordered(worker_limit)
                    .filter_map(|item| async move { item })
                    .collect()
                    .await;
            indexed.sort_by_key(|(idx, _)| *idx);
            indexed.into_iter().map(|(_, res)| res).collect()
        }

        #[cfg(not(any(feature = "adk", feature = "acp")))]
        {
            benchmark_models_sync(
                self,
                profile,
                models,
                concurrency,
                cancel,
                &on_progress,
            )
        }
    }

    /// Dispatches an isolated task to the runtime selected by `profile`.
    #[cfg_attr(
        not(any(
            feature = "adk",
            feature = "acp",
            all(feature = "cli", feature = "blocking")
        )),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains runtime-free when only cli is enabled"
        )
    )]
    pub async fn dispatch(
        &self,
        profile: &ProviderProfile,
        task: TaskDispatch,
    ) -> Result<TaskResult, AiError> {
        match profile {
            ProviderProfile::AdkApi { .. } => {
                #[cfg(feature = "adk")]
                {
                    self.adk
                        .dispatch(
                            &self.registry,
                            profile,
                            &task,
                            #[cfg(feature = "cli")]
                            Some(&self.cli),
                            #[cfg(feature = "acp")]
                            Some(&self.acp),
                        )
                        .await
                }
                #[cfg(not(feature = "adk"))]
                {
                    let _ = task;
                    Err(AiError::UnsupportedFeature("adk"))
                }
            }
            ProviderProfile::Cli { .. } => {
                #[cfg(feature = "cli")]
                {
                    #[cfg(any(
                        feature = "adk",
                        feature = "acp",
                        feature = "blocking"
                    ))]
                    {
                        let cli = self.cli.clone();
                        let registry = self.registry.clone();
                        let profile = profile.clone();
                        tokio::task::spawn_blocking(move || {
                            cli.dispatch(&registry, &profile, &task)
                        })
                        .await
                        .map_err(|err| {
                            AiError::Process(format!(
                                "CLI dispatch panicked: {err}"
                            ))
                        })?
                    }
                    #[cfg(not(any(
                        feature = "adk",
                        feature = "acp",
                        feature = "blocking"
                    )))]
                    {
                        self.cli.dispatch(&self.registry, profile, &task)
                    }
                }
                #[cfg(not(feature = "cli"))]
                {
                    let _ = task;
                    Err(AiError::UnsupportedFeature("cli"))
                }
            }
            ProviderProfile::Acp { .. } => {
                #[cfg(feature = "acp")]
                {
                    self.acp.dispatch(&self.registry, profile, &task).await
                }
                #[cfg(not(feature = "acp"))]
                {
                    let _ = task;
                    Err(AiError::UnsupportedFeature("acp"))
                }
            }
        }
    }

    /// Closes and reaps a pooled persistent session by `session_key`.
    #[cfg_attr(
        not(any(feature = "adk", feature = "acp")),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "async API contract remains runtime-free when only cli is enabled"
        )
    )]
    pub async fn close_persistent_session(
        &self,
        session_key: &str,
    ) -> Result<(), AiError> {
        #[cfg(not(any(feature = "adk", feature = "acp")))]
        {
            let _ = session_key;
            Err(AiError::UnsupportedFeature("acp"))
        }
        #[cfg(any(feature = "adk", feature = "acp"))]
        {
            #[cfg(feature = "adk")]
            self.adk.close_persistent_session(session_key).await?;
            #[cfg(feature = "acp")]
            self.acp.close_persistent_session(session_key).await?;
            Ok(())
        }
    }

    #[cfg(any(feature = "adk", feature = "acp"))]
    async fn probe_single_model(
        &self,
        profile: &ProviderProfile,
        model: &str,
        cancel: Option<&CancelToken>,
    ) -> ModelSpeedResult {
        match profile {
            ProviderProfile::AdkApi { .. } => {
                #[cfg(feature = "adk")]
                {
                    self.adk
                        .probe_model(&self.registry, profile, model, cancel)
                        .await
                }
                #[cfg(not(feature = "adk"))]
                {
                    unreachable!("checked by missing_runtime_feature")
                }
            }
            ProviderProfile::Cli { .. } => {
                #[cfg(feature = "cli")]
                {
                    let cli = self.cli.clone();
                    let registry = self.registry.clone();
                    let profile = profile.clone();
                    let model_owned = model.to_owned();
                    let cancel_owned = cancel.cloned();
                    tokio::task::spawn_blocking(move || {
                        cli.probe_model(
                            &registry,
                            &profile,
                            &model_owned,
                            cancel_owned.as_ref(),
                        )
                    })
                    .await
                    .unwrap_or_else(|err| {
                        ModelSpeedResult {
                            model: model.to_owned(),
                            ok: false,
                            elapsed_ms: 0,
                            ttft_ms: None,
                            budget_exhausted: false,
                            detail: format!("CLI probe panicked: {err}"),
                        }
                    })
                }
                #[cfg(not(feature = "cli"))]
                {
                    unreachable!("checked by missing_runtime_feature")
                }
            }
            ProviderProfile::Acp { .. } => {
                #[cfg(feature = "acp")]
                {
                    self.acp
                        .probe_model(&self.registry, profile, model, cancel)
                        .await
                }
                #[cfg(not(feature = "acp"))]
                {
                    unreachable!("checked by missing_runtime_feature")
                }
            }
        }
    }
}

const fn missing_runtime_feature(
    profile: &ProviderProfile,
) -> Option<&'static str> {
    match profile {
        ProviderProfile::AdkApi { .. } if !cfg!(feature = "adk") => Some("adk"),
        ProviderProfile::Cli { .. } if !cfg!(feature = "cli") => Some("cli"),
        ProviderProfile::Acp { .. } if !cfg!(feature = "acp") => Some("acp"),
        _ => None,
    }
}

#[cfg(not(any(feature = "adk", feature = "acp")))]
#[cfg_attr(
    not(feature = "cli"),
    expect(
        clippy::missing_const_for_fn,
        reason = "uses std::thread::scope when cli feature is enabled"
    )
)]
fn benchmark_models_sync<F>(
    dock: &AiDock,
    profile: &ProviderProfile,
    models: &[String],
    concurrency: usize,
    cancel: Option<&CancelToken>,
    on_progress: &F,
) -> Vec<ModelSpeedResult>
where
    F: Fn(&ModelSpeedResult) + Send + Sync,
{
    #[cfg(not(feature = "cli"))]
    {
        let _ = (dock, profile, models, concurrency, cancel, on_progress);
        Vec::new()
    }
    #[cfg(feature = "cli")]
    {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let worker_count = concurrency.max(1).min(models.len());
        let next_idx = AtomicUsize::new(0);
        let slots: Vec<Mutex<Option<ModelSpeedResult>>> =
            (0..models.len()).map(|_| Mutex::new(None)).collect();

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        if cancel.is_some_and(CancelToken::is_cancelled) {
                            break;
                        }
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= models.len() {
                            break;
                        }
                        let (Some(model), Some(slot)) =
                            (models.get(idx), slots.get(idx))
                        else {
                            break;
                        };
                        let res = dock.cli.probe_model(
                            &dock.registry,
                            profile,
                            model,
                            cancel,
                        );
                        on_progress(&res);
                        let mut guard = slot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *guard = Some(res);
                    }
                });
            }
        });

        slots
            .into_iter()
            .filter_map(|slot| {
                slot.into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
            .collect()
    }
}
