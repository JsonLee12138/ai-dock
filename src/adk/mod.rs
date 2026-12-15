//! ADK (`adk-* 3.0.0`) API agent runtime implementation.

#![allow(dead_code, reason = "wired into AiDock in Stage 2 (B6)")]

mod endpoints;
mod hooked_llm;
mod models;

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use adk_agent::LlmAgentBuilder;
use adk_core::{
    AdkError, Agent, Content, ErrorCategory, ErrorComponent, Event, Llm, Part,
    RunConfig, SessionId, StreamingMode, Tool, ToolContext, Toolset, UserId,
};
use adk_model::anthropic::{AnthropicClient, AnthropicConfig};
use adk_model::gemini::GeminiModel;
use adk_model::retry::RetryConfig;
use adk_model::{OpenAICompatible, OpenAICompatibleConfig};
use adk_runner::Runner;
use adk_session::{
    AppendEventRequest, CreateRequest, DeleteRequest, GetRequest,
    InMemorySessionService, SessionService,
};
use adk_skill::{
    ResourceAccessPolicy, SkillDocument, SkillIndex, SkillToolset,
    SkillToolsetConfig, ToolRegistry, ValidationMode,
};
use adk_tool::AgentTool;
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::Value;
#[cfg(any(feature = "cli", feature = "acp"))]
use serde_json::json;
use sha2::{Digest, Sha256};

use self::endpoints::{NormalizedEndpoints, normalize_endpoints_for_preset};
use self::hooked_llm::{HookedOpenAiConfig, HookedOpenAiLlm, build_header_map};
use crate::api_preset::{
    ApiAuth, ApiCallContext, ApiProbeHooks, ApiProtocol, ApiRequestHook,
    CustomLlmFactory,
};
use crate::cancel::{CancelToken, race_cancel};
use crate::error::{AiError, sanitize_secret};
use crate::registry::AiRegistry;
use crate::text::strip_thinking_from_text;
use crate::types::{
    AiEvent, AiStage, CapabilityPolicy, ConnectionResult, InProcessTool,
    McpServerSpec, ModelDiscoveryResult, ModelSpeedResult, ProbeOptions,
    ProviderProfile, SessionMode, SkillInjectionMode, SkillSpec, SubagentSpec,
    SubagentTarget, TaskDispatch, TaskInput, TaskResult, TokenUsage,
    ToolCallStatus,
};

const APP_NAME: &str = "ai-dock";
const DEFAULT_USER_ID: &str = "user";
const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_mins(1);
const DEFAULT_ANTHROPIC_MAX_TOKENS: u32 = 8192;

static TEMP_SKILL_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
static PERSISTENT_SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
struct PersistentAdkSession {
    session_id: String,
    last_used: Instant,
    idle_timeout: Option<Duration>,
}

/// In-process ADK (`adk-* 3.0.0`) API runtime with persistent session pooling.
#[derive(Clone)]
#[allow(
    clippy::redundant_pub_crate,
    reason = "explicit pub(crate) visibility per AiDock runtime contract"
)]
pub(crate) struct AdkRuntime {
    http: reqwest::Client,
    sessions: Arc<InMemorySessionService>,
    persistent_sessions:
        Arc<tokio::sync::Mutex<HashMap<String, PersistentAdkSession>>>,
}

impl fmt::Debug for AdkRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdkRuntime").finish_non_exhaustive()
    }
}

impl AdkRuntime {
    /// Initializes the ADK runtime and ensures the `rustls` crypto provider.
    pub(crate) fn new() -> Result<Self, AiError> {
        adk_core::ensure_crypto_provider();
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_mins(1))
            .build()
            .map_err(|err| {
                AiError::Runtime(format!(
                    "failed to build ADK HTTP client: {err}"
                ))
            })?;
        Ok(Self {
            http,
            sessions: Arc::new(InMemorySessionService::new()),
            persistent_sessions: Arc::new(tokio::sync::Mutex::new(
                HashMap::new(),
            )),
        })
    }

    pub(crate) async fn test_connection(
        &self,
        registry: &AiRegistry,
        profile: &ProviderProfile,
        opts: &ProbeOptions,
    ) -> Result<ConnectionResult, AiError> {
        adk_core::ensure_crypto_provider();
        models::test_connection(&self.http, registry, profile, opts).await
    }

    pub(crate) async fn discover_models(
        &self,
        registry: &AiRegistry,
        profile: &ProviderProfile,
        opts: &ProbeOptions,
    ) -> Result<ModelDiscoveryResult, AiError> {
        adk_core::ensure_crypto_provider();
        models::discover_models(&self.http, registry, profile, opts).await
    }

    pub(crate) async fn probe_model(
        &self,
        registry: &AiRegistry,
        profile: &ProviderProfile,
        model: &str,
        cancel: Option<&CancelToken>,
    ) -> ModelSpeedResult {
        adk_core::ensure_crypto_provider();
        models::probe_model(&self.http, registry, profile, model, cancel).await
    }

    pub(crate) async fn dispatch(
        &self,
        registry: &AiRegistry,
        profile: &ProviderProfile,
        task: &TaskDispatch,
        #[cfg(feature = "cli")] cli: Option<&crate::cli::CliRuntime>,
        #[cfg(feature = "acp")] acp: Option<&crate::acp::AcpRuntime>,
    ) -> Result<TaskResult, AiError> {
        adk_core::ensure_crypto_provider();
        if task.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(AiError::Cancelled);
        }

        let resolved = resolve_adk_profile(registry, profile, None)?;
        let probe_hooks = resolved.probe_hooks.clone();
        let api_key_for_sanitize = resolved.api_key.clone();

        let started = Instant::now();
        let outcome = Box::pin(self.dispatch_inner(
            registry,
            profile,
            &resolved,
            task,
            #[cfg(feature = "cli")]
            cli,
            #[cfg(feature = "acp")]
            acp,
        ))
        .await
        .map(|mut res| {
            res.latency_ms = u64::try_from(started.elapsed().as_millis())
                .unwrap_or(u64::MAX);
            res
        })
        .map_err(|err| sanitize_ai_error(err, &api_key_for_sanitize));

        if let Some(hooks) = probe_hooks {
            hooks.after_run(&outcome).await;
        }
        outcome
    }

    pub(crate) async fn close_persistent_session(
        &self,
        session_key: &str,
    ) -> Result<(), AiError> {
        let removed = {
            let mut guard = self.persistent_sessions.lock().await;
            guard.remove(session_key)
        };
        if let Some(entry) = removed {
            let _ = self
                .sessions
                .delete(DeleteRequest {
                    app_name: APP_NAME.to_owned(),
                    user_id: DEFAULT_USER_ID.to_owned(),
                    session_id: entry.session_id,
                })
                .await;
        }
        Ok(())
    }

    async fn dispatch_inner(
        &self,
        registry: &AiRegistry,
        profile: &ProviderProfile,
        resolved: &ResolvedAdkProfile,
        task: &TaskDispatch,
        #[cfg(feature = "cli")] cli: Option<&crate::cli::CliRuntime>,
        #[cfg(feature = "acp")] acp: Option<&crate::acp::AcpRuntime>,
    ) -> Result<TaskResult, AiError> {
        let model_name = resolved
            .model
            .clone()
            .filter(|m| !m.trim().is_empty())
            .ok_or_else(|| {
                AiError::InvalidConfig(format!(
                    "model name is required for preset `{}`",
                    resolved.preset_id
                ))
            })?;

        let (session_id, is_persistent) =
            self.acquire_session(&task.session_mode).await?;

        let mut warnings = Vec::new();
        let mut temp_guards = Vec::new();

        let outcome = Box::pin(async {
            let llm = build_llm_for_resolved(
                resolved,
                &model_name,
                &session_id,
                task.cancel.clone(),
                task.on_event.clone(),
                task.max_output_tokens,
                false,
            )
            .await?;

            let agent_name = sanitize_agent_name(&task.name);
            let built = build_llm_agent(
                &agent_name,
                "ai-dock task agent",
                llm,
                &task.instruction,
                task.max_iterations.max(1),
                task.max_output_tokens,
                task.timeout
                    .min(DEFAULT_TOOL_TIMEOUT)
                    .max(Duration::from_secs(1)),
                &task.in_process_tools,
                &task.mcp_servers,
                &task.skills,
                task.skill_mode,
                &task.subagents,
                task.capability_policy,
                task.working_dir.as_deref(),
                task.cancel.as_ref(),
                registry,
                profile,
                &mut warnings,
                &mut temp_guards,
                #[cfg(feature = "cli")]
                cli,
                #[cfg(feature = "acp")]
                acp,
            )
            .await?;

            Box::pin(self.run_agent_stream(
                built,
                &model_name,
                &session_id,
                task,
                warnings,
                &resolved.api_key,
            ))
            .await
        })
        .await;

        if !is_persistent {
            let _ = self
                .sessions
                .delete(DeleteRequest {
                    app_name: APP_NAME.to_owned(),
                    user_id: DEFAULT_USER_ID.to_owned(),
                    session_id,
                })
                .await;
        }
        drop(temp_guards);
        outcome
    }

    async fn acquire_session(
        &self,
        mode: &SessionMode,
    ) -> Result<(String, bool), AiError> {
        match mode {
            SessionMode::OneShot => {
                let session = self
                    .sessions
                    .create(CreateRequest {
                        app_name: APP_NAME.to_owned(),
                        user_id: DEFAULT_USER_ID.to_owned(),
                        session_id: None,
                        state: HashMap::new(),
                    })
                    .await
                    .map_err(|err| AiError::Runtime(err.to_string()))?;
                Ok((session.id().to_owned(), false))
            }
            SessionMode::Persistent {
                session_key,
                idle_timeout,
            } => {
                let existing_opt = {
                    let guard = self.persistent_sessions.lock().await;
                    guard.get(session_key).cloned()
                };
                if let Some(existing) = existing_opt {
                    let expired = existing
                        .idle_timeout
                        .is_some_and(|ttl| existing.last_used.elapsed() >= ttl);
                    if expired {
                        let _ = self
                            .sessions
                            .delete(DeleteRequest {
                                app_name: APP_NAME.to_owned(),
                                user_id: DEFAULT_USER_ID.to_owned(),
                                session_id: existing.session_id,
                            })
                            .await;
                    } else {
                        let exists = self
                            .sessions
                            .get(GetRequest {
                                app_name: APP_NAME.to_owned(),
                                user_id: DEFAULT_USER_ID.to_owned(),
                                session_id: existing.session_id.clone(),
                                num_recent_events: None,
                                after: None,
                            })
                            .await
                            .is_ok();
                        if exists {
                            {
                                let mut guard =
                                    self.persistent_sessions.lock().await;
                                if let Some(slot) = guard.get_mut(session_key) {
                                    slot.last_used = Instant::now();
                                    slot.idle_timeout = *idle_timeout;
                                }
                            }
                            return Ok((existing.session_id, true));
                        }
                    }
                    let mut guard = self.persistent_sessions.lock().await;
                    guard.remove(session_key);
                }

                let preferred_id = if !session_key.trim().is_empty()
                    && SessionId::try_from(session_key.as_str()).is_ok()
                {
                    Some(session_key.clone())
                } else {
                    let n = PERSISTENT_SESSION_COUNTER
                        .fetch_add(1, Ordering::Relaxed);
                    Some(format!("persist-{n}"))
                };

                let session = match self
                    .sessions
                    .create(CreateRequest {
                        app_name: APP_NAME.to_owned(),
                        user_id: DEFAULT_USER_ID.to_owned(),
                        session_id: preferred_id.clone(),
                        state: HashMap::new(),
                    })
                    .await
                {
                    Ok(s) => s,
                    Err(_) => self
                        .sessions
                        .create(CreateRequest {
                            app_name: APP_NAME.to_owned(),
                            user_id: DEFAULT_USER_ID.to_owned(),
                            session_id: None,
                            state: HashMap::new(),
                        })
                        .await
                        .map_err(|err| AiError::Runtime(err.to_string()))?,
                };

                let sid = session.id().to_owned();
                {
                    let mut guard = self.persistent_sessions.lock().await;
                    guard.insert(
                        session_key.clone(),
                        PersistentAdkSession {
                            session_id: sid.clone(),
                            last_used: Instant::now(),
                            idle_timeout: *idle_timeout,
                        },
                    );
                }
                Ok((sid, true))
            }
        }
    }

    async fn run_agent_stream(
        &self,
        agent: adk_agent::LlmAgent,
        model_name: &str,
        session_id: &str,
        task: &TaskDispatch,
        warnings: Vec<String>,
        api_key: &str,
    ) -> Result<TaskResult, AiError> {
        let user_id = UserId::try_from(DEFAULT_USER_ID)
            .map_err(|err| AiError::InvalidConfig(err.to_string()))?;
        let typed_session_id = SessionId::try_from(session_id)
            .map_err(|err| AiError::InvalidConfig(err.to_string()))?;

        let user_content = seed_task_input(
            &self.sessions,
            &user_id,
            &typed_session_id,
            agent.name(),
            &task.input,
        )
        .await?;

        let adk_cancel = tokio_util::sync::CancellationToken::new();
        let cancel_bridge = task.cancel.as_ref().map(|token| {
            let t = token.clone();
            let c = adk_cancel.clone();
            tokio::spawn(async move {
                t.cancelled().await;
                c.cancel();
            })
        });

        let session_service: Arc<dyn SessionService> = self.sessions.clone();
        let runner = Runner::builder()
            .app_name(APP_NAME)
            .agent(Arc::new(agent))
            .session_service(session_service)
            .run_config(RunConfig {
                streaming_mode: StreamingMode::SSE,
                ..RunConfig::default()
            })
            .cancellation_token(adk_cancel)
            .build()
            .map_err(|err| map_adk_error(&err, api_key))?;

        emit_event(task.on_event.as_ref(), AiEvent::Stage(AiStage::Connecting));

        let drive_fut = async {
            let mut stream = runner
                .run(user_id, typed_session_id, user_content)
                .await
                .map_err(|err| map_adk_error(&err, api_key))?;

            let mut tool_calls_made = 0_usize;
            let mut reasoning_parts = Vec::new();
            let mut final_text: Option<String> = None;
            let mut last_finish_reason: Option<String> = None;
            let mut usage_accum: Option<TokenUsage> = None;
            let mut last_stage = AiStage::Connecting;
            let mut saw_partial_text = false;
            let mut saw_partial_thinking = false;

            while let Some(item) = stream.next().await {
                let event = match item {
                    Ok(ev) => ev,
                    Err(err) => return Err(map_adk_error(&err, api_key)),
                };

                if let Some(started_json) =
                    event.provider_metadata.get("adk_tool_started")
                    && let Ok(val) = serde_json::from_str::<Value>(started_json)
                    && let Some(name) = val.get("name").and_then(Value::as_str)
                {
                    if last_stage != AiStage::ToolRunning {
                        last_stage = AiStage::ToolRunning;
                        emit_event(
                            task.on_event.as_ref(),
                            AiEvent::Stage(AiStage::ToolRunning),
                        );
                    }
                    emit_event(
                        task.on_event.as_ref(),
                        AiEvent::ToolCall {
                            name: name.to_owned(),
                            status: ToolCallStatus::Started,
                        },
                    );
                }

                for tr in event.tool_results() {
                    let status = if let Some(err_msg) = tr
                        .response
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        ToolCallStatus::Failed(err_msg.to_owned())
                    } else if tr.response.get("status").and_then(Value::as_str)
                        == Some("error")
                    {
                        ToolCallStatus::Failed(tr.response.to_string())
                    } else {
                        ToolCallStatus::Completed
                    };
                    emit_event(
                        task.on_event.as_ref(),
                        AiEvent::ToolCall {
                            name: tr.name.to_owned(),
                            status,
                        },
                    );
                }

                if let Some(err_msg) = &event.llm_response.error_message {
                    return Err(AiError::Runtime(sanitize_secret(
                        err_msg, api_key,
                    )));
                }

                if event.llm_response.partial {
                    if let Some(content) = &event.llm_response.content {
                        for part in &content.parts {
                            match part {
                                Part::Thinking { thinking, .. }
                                    if !thinking.is_empty() =>
                                {
                                    saw_partial_thinking = true;
                                    if last_stage != AiStage::Thinking {
                                        last_stage = AiStage::Thinking;
                                        emit_event(
                                            task.on_event.as_ref(),
                                            AiEvent::Stage(AiStage::Thinking),
                                        );
                                    }
                                    emit_event(
                                        task.on_event.as_ref(),
                                        AiEvent::ThinkingDelta(
                                            thinking.clone(),
                                        ),
                                    );
                                }
                                Part::Text { text } if !text.is_empty() => {
                                    saw_partial_text = true;
                                    if last_stage != AiStage::Generating {
                                        last_stage = AiStage::Generating;
                                        emit_event(
                                            task.on_event.as_ref(),
                                            AiEvent::Stage(AiStage::Generating),
                                        );
                                    }
                                    emit_event(
                                        task.on_event.as_ref(),
                                        AiEvent::TextDelta(text.clone()),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    continue;
                }

                let turn_tool_calls = event.tool_calls().len();
                tool_calls_made += turn_tool_calls;
                if let Some(ref usage_meta) = event.llm_response.usage_metadata
                {
                    accumulate_usage(&mut usage_accum, usage_meta);
                }
                if let Some(fr) = event.llm_response.finish_reason {
                    let label = match fr {
                        adk_core::FinishReason::MaxTokens => "max_tokens",
                        adk_core::FinishReason::Stop => "stop",
                        adk_core::FinishReason::Safety => "safety",
                        adk_core::FinishReason::Recitation => "recitation",
                        _ => "other",
                    };
                    last_finish_reason = Some(label.to_owned());
                }

                let Some(content) = &event.llm_response.content else {
                    continue;
                };
                if !matches!(content.role.as_str(), "model" | "assistant") {
                    continue;
                }

                let mut raw_turn_text = String::new();
                for part in &content.parts {
                    match part {
                        Part::Thinking { thinking, .. } => {
                            let trimmed = thinking.trim();
                            if !trimmed.is_empty() {
                                reasoning_parts.push(trimmed.to_owned());
                                if !saw_partial_thinking {
                                    emit_event(
                                        task.on_event.as_ref(),
                                        AiEvent::ThinkingDelta(
                                            trimmed.to_owned(),
                                        ),
                                    );
                                }
                            }
                        }
                        Part::Text { text } => {
                            raw_turn_text.push_str(text);
                        }
                        _ => {}
                    }
                }

                let (turn_text, inline_think) =
                    strip_thinking_from_text(&raw_turn_text);
                if let Some(think) = inline_think {
                    if !saw_partial_thinking {
                        emit_event(
                            task.on_event.as_ref(),
                            AiEvent::ThinkingDelta(think.clone()),
                        );
                    }
                    reasoning_parts.push(think);
                }

                if turn_tool_calls == 0 && !turn_text.is_empty() {
                    if !saw_partial_text {
                        if last_stage != AiStage::Generating {
                            last_stage = AiStage::Generating;
                            emit_event(
                                task.on_event.as_ref(),
                                AiEvent::Stage(AiStage::Generating),
                            );
                        }
                        emit_event(
                            task.on_event.as_ref(),
                            AiEvent::TextDelta(turn_text.clone()),
                        );
                    }
                    final_text = Some(turn_text);
                }

                saw_partial_text = false;
                saw_partial_thinking = false;
            }

            let text = final_text.unwrap_or_default();
            let reasoning = if reasoning_parts.is_empty() {
                None
            } else {
                Some(reasoning_parts.join("\n"))
            };

            emit_event(
                task.on_event.as_ref(),
                AiEvent::Stage(AiStage::Completed),
            );

            Ok(TaskResult {
                text,
                reasoning,
                model: model_name.to_owned(),
                tool_calls_made,
                warnings,
                session_id: matches!(
                    task.session_mode,
                    SessionMode::Persistent { .. }
                )
                .then(|| session_id.to_owned()),
                finish_reason: last_finish_reason,
                usage: usage_accum,
                latency_ms: 0,
            })
        };

        let timed = async {
            tokio::time::timeout(task.timeout, Box::pin(drive_fut))
                .await
                .map_err(|_| AiError::Timeout(task.timeout))?
        };

        let run_res = race_cancel(task.cancel.as_ref(), Box::pin(timed)).await;

        if let Some(handle) = cancel_bridge {
            handle.abort();
        }
        runner.close().await;

        let res = run_res.map_err(|()| AiError::Cancelled)?;

        if task.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(AiError::Cancelled);
        }

        res
    }
}

fn accumulate_usage(
    accum: &mut Option<TokenUsage>,
    meta: &adk_core::UsageMetadata,
) {
    let prompt = u64::try_from(meta.prompt_token_count.max(0)).unwrap_or(0);
    let completion =
        u64::try_from(meta.candidates_token_count.max(0)).unwrap_or(0);
    let total_raw = u64::try_from(meta.total_token_count.max(0)).unwrap_or(0);
    let total = if total_raw == 0 {
        prompt.saturating_add(completion)
    } else {
        total_raw
    };

    let entry = accum.get_or_insert_with(TokenUsage::default);
    entry.prompt_tokens = entry.prompt_tokens.saturating_add(prompt);
    entry.completion_tokens =
        entry.completion_tokens.saturating_add(completion);
    entry.total_tokens = entry.total_tokens.saturating_add(total);

    add_opt_usage(
        &mut entry.cache_read_tokens,
        meta.cache_read_input_token_count,
    );
    add_opt_usage(
        &mut entry.cache_creation_tokens,
        meta.cache_creation_input_token_count,
    );
    add_opt_usage(&mut entry.thinking_tokens, meta.thinking_token_count);
}

fn add_opt_usage(target: &mut Option<u64>, raw: Option<i32>) {
    if let Some(val) = raw
        && val >= 0
    {
        let add = u64::try_from(val).unwrap_or(0);
        *target = Some(target.unwrap_or(0).saturating_add(add));
    }
}

/// Coalesces a trailing `choices: [], usage: {...}` SSE frame into the
/// preceding final response so `adk-agent` does not stop on `turn_complete`
/// before consuming token usage.
struct StreamUsageCoalescingLlm {
    inner: OpenAICompatible,
}

#[async_trait]
impl Llm for StreamUsageCoalescingLlm {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn generate_content(
        &self,
        req: adk_core::LlmRequest,
        stream: bool,
    ) -> adk_core::Result<adk_core::LlmResponseStream> {
        if !stream {
            return self.inner.generate_content(req, false).await;
        }
        let mut inner_stream = self.inner.generate_content(req, true).await?;
        let out = async_stream::try_stream! {
            let mut held_final: Option<adk_core::LlmResponse> = None;
            while let Some(item) = inner_stream.next().await {
                let resp = item?;
                if let Some(mut held) = held_final.take() {
                    let is_metadata_only =
                        resp.content.is_none() && resp.error_message.is_none();
                    if is_metadata_only {
                        if let Some(usage) = resp.usage_metadata {
                            held.usage_metadata = Some(usage);
                        }
                        if held.finish_reason.is_none() {
                            held.finish_reason = resp.finish_reason;
                        }
                        held.turn_complete |= resp.turn_complete;
                        held_final = Some(held);
                    } else {
                        yield held;
                        if !resp.partial
                            && resp.finish_reason.is_some()
                            && resp.usage_metadata.is_none()
                        {
                            held_final = Some(resp);
                        } else {
                            yield resp;
                        }
                    }
                } else if !resp.partial
                    && resp.finish_reason.is_some()
                    && resp.usage_metadata.is_none()
                {
                    held_final = Some(resp);
                } else {
                    yield resp;
                }
            }
            if let Some(held) = held_final {
                yield held;
            }
        };
        Ok(Box::pin(out))
    }
}

fn emit_event(
    sink: Option<&Arc<dyn Fn(AiEvent) + Send + Sync>>,
    event: AiEvent,
) {
    if let Some(cb) = sink {
        cb(event);
    }
}

async fn seed_task_input(
    sessions: &Arc<InMemorySessionService>,
    user_id: &UserId,
    session_id: &SessionId,
    agent_name: &str,
    input: &TaskInput,
) -> Result<Content, AiError> {
    match input {
        TaskInput::Text(text) => Ok(Content::new("user").with_text(text)),
        TaskInput::Messages(msgs) => {
            if msgs.is_empty() {
                return Ok(Content::new("user").with_text(""));
            }
            let identity = adk_core::identity::AdkIdentity::new(
                adk_core::identity::AppName::try_from(APP_NAME)
                    .map_err(|err| AiError::InvalidConfig(err.to_string()))?,
                user_id.clone(),
                session_id.clone(),
            );
            let split_idx = if msgs.last().is_some_and(|m| m.role == "user") {
                msgs.len() - 1
            } else {
                msgs.len()
            };
            for msg in &msgs[..split_idx] {
                let (author, role) = match msg.role.as_str() {
                    "assistant" | "model" => (agent_name, "model"),
                    "system" => ("user", "system"),
                    _ => ("user", "user"),
                };
                let mut ev = Event::new("seed");
                ev.author = author.to_owned();
                ev.llm_response.content =
                    Some(Content::new(role).with_text(&msg.content));
                sessions
                    .append_event_for_identity(AppendEventRequest {
                        identity: identity.clone(),
                        event: ev,
                    })
                    .await
                    .map_err(|err| AiError::Runtime(err.to_string()))?;
            }
            if split_idx < msgs.len() {
                Ok(Content::new("user").with_text(&msgs[split_idx].content))
            } else {
                Ok(Content::new("user").with_text("Continue."))
            }
        }
    }
}

pub struct ResolvedAdkProfile {
    pub preset_id: String,
    pub protocol: ApiProtocol,
    pub endpoints: NormalizedEndpoints,
    pub api_key: String,
    pub model: Option<String>,
    pub default_headers: Vec<(String, String)>,
    pub extra_headers: Vec<(String, String)>,
    pub allow_insecure_http: bool,
    pub auth: Option<Arc<dyn ApiAuth>>,
    pub request_hook: Option<Arc<dyn ApiRequestHook>>,
    pub probe_hooks: Option<Arc<dyn ApiProbeHooks>>,
    pub custom_llm_factory: Option<Arc<dyn CustomLlmFactory>>,
}

pub fn resolve_adk_profile(
    registry: &AiRegistry,
    profile: &ProviderProfile,
    model_override: Option<&str>,
) -> Result<ResolvedAdkProfile, AiError> {
    let ProviderProfile::AdkApi {
        preset_id,
        protocol_override,
        base_url_override,
        api_key,
        model,
        extra_headers,
    } = profile
    else {
        return Err(AiError::InvalidConfig(format!(
            "expected ProviderProfile::AdkApi for ADK runtime, got {:?}",
            profile.runtime_kind()
        )));
    };

    let preset = registry
        .api_preset(preset_id)
        .ok_or_else(|| AiError::UnknownSpec(preset_id.clone()))?;
    let meta = preset.meta();

    let protocol = protocol_override.unwrap_or(meta.protocol);
    if meta.locked_endpoint && base_url_override.is_some() {
        return Err(AiError::InvalidConfig(format!(
            "endpoint is locked by preset `{}`",
            meta.id
        )));
    }
    let raw_base = base_url_override.as_deref().or(meta.base_url.as_deref());
    let endpoints = normalize_endpoints_for_preset(
        &meta.id,
        protocol,
        raw_base,
        meta.allow_insecure_http,
    )?;

    let resolved_key = api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            meta.env_api_key.as_deref().and_then(|var| {
                std::env::var(var)
                    .ok()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            })
        })
        .unwrap_or_default();

    let resolved_model = model_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            meta.default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        });

    if meta.requires_api_key
        && resolved_key.is_empty()
        && preset.auth().is_none()
        && preset.custom_llm_factory().is_none()
        && !endpoints.is_loopback
    {
        return Err(AiError::InvalidConfig(format!(
            "missing API key for preset `{}`",
            meta.id
        )));
    }

    Ok(ResolvedAdkProfile {
        preset_id: meta.id.clone(),
        protocol,
        endpoints,
        api_key: resolved_key,
        model: resolved_model,
        default_headers: meta.default_headers.clone(),
        extra_headers: extra_headers.clone(),
        allow_insecure_http: meta.allow_insecure_http,
        auth: preset.auth().cloned(),
        request_hook: preset.request_hook().cloned(),
        probe_hooks: preset.probe_hooks().cloned(),
        custom_llm_factory: preset.custom_llm_factory().cloned(),
    })
}

pub async fn build_llm_for_resolved(
    resolved: &ResolvedAdkProfile,
    model: &str,
    session_id: &str,
    cancel: Option<CancelToken>,
    on_event: Option<Arc<dyn Fn(AiEvent) + Send + Sync>>,
    max_tokens_override: Option<u32>,
    disable_retries: bool,
) -> Result<Arc<dyn Llm>, AiError> {
    if let Some(ref factory) = resolved.custom_llm_factory {
        let ctx = ApiCallContext {
            preset_id: &resolved.preset_id,
            protocol: resolved.protocol,
            base_url: &resolved.endpoints.sdk_base_url,
            api_key: &resolved.api_key,
            model: Some(model),
        };
        return factory.create_llm(&ctx).await;
    }

    let merged_headers =
        build_header_map(&resolved.default_headers, &resolved.extra_headers)?;

    match resolved.protocol {
        ApiProtocol::OpenAi => {
            if resolved.auth.is_some()
                || resolved.request_hook.is_some()
                || !merged_headers.is_empty()
            {
                let llm = HookedOpenAiLlm::new(HookedOpenAiConfig {
                    http: reqwest::Client::builder()
                        .redirect(reqwest::redirect::Policy::none())
                        .connect_timeout(Duration::from_mins(1))
                        .build()
                        .map_err(|err| {
                            AiError::Runtime(format!(
                                "failed to build OpenAI HTTP client: {err}"
                            ))
                        })?,
                    preset_id: resolved.preset_id.clone(),
                    model: model.to_owned(),
                    session_id: session_id.to_owned(),
                    chat_completions_url: resolved
                        .endpoints
                        .chat_completions_url
                        .clone(),
                    api_key: resolved.api_key.clone(),
                    default_headers: merged_headers,
                    auth: resolved.auth.clone(),
                    request_hook: resolved.request_hook.clone(),
                    cancel,
                    on_event,
                    timeout: Duration::from_mins(3),
                });
                Ok(Arc::new(llm))
            } else {
                let cfg = OpenAICompatibleConfig::new(&resolved.api_key, model)
                    .with_base_url(&resolved.endpoints.sdk_base_url)
                    .with_provider_name(&resolved.preset_id);
                let mut client = OpenAICompatible::new(cfg)
                    .map_err(|err| map_adk_error(&err, &resolved.api_key))?;
                if disable_retries {
                    client = client.with_retry_config(RetryConfig::disabled());
                }
                Ok(Arc::new(StreamUsageCoalescingLlm { inner: client }))
            }
        }
        ApiProtocol::Anthropic => {
            if resolved.auth.is_some() || resolved.request_hook.is_some() {
                return Err(AiError::UnsupportedCapability(
                    "ApiAuth and ApiRequestHook on Anthropic require \
                     CustomLlmFactory"
                        .into(),
                ));
            }
            let max_tokens =
                max_tokens_override.unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS);
            let mut cfg = AnthropicConfig::new(&resolved.api_key, model)
                .with_base_url(&resolved.endpoints.sdk_base_url)
                .with_max_tokens(max_tokens)
                .with_prompt_caching(resolved.endpoints.is_official_anthropic);
            if !resolved.endpoints.is_https
                && (resolved.endpoints.is_loopback
                    || resolved.allow_insecure_http)
            {
                cfg = cfg.allow_insecure_http();
            }
            let mut client = AnthropicClient::new(cfg)
                .map_err(|err| map_adk_error(&err, &resolved.api_key))?;
            if disable_retries {
                client = client.with_retry_config(RetryConfig::disabled());
            }
            if !merged_headers.is_empty() {
                client = client.with_default_headers(merged_headers);
            }
            Ok(Arc::new(client))
        }
        ApiProtocol::Gemini => {
            if resolved.auth.is_some()
                || resolved.request_hook.is_some()
                || !merged_headers.is_empty()
            {
                return Err(AiError::UnsupportedCapability(
                    "ApiAuth, ApiRequestHook, and custom headers on Gemini \
                     require CustomLlmFactory"
                        .into(),
                ));
            }
            let mut client = GeminiModel::new_with_base_url(
                &resolved.api_key,
                model,
                &resolved.endpoints.sdk_base_url,
            )
            .map_err(|err| map_adk_error(&err, &resolved.api_key))?;
            if disable_retries {
                client = client.with_retry_config(RetryConfig::disabled());
            }
            Ok(Arc::new(client))
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "recursive agent construction for root and nested subagents"
)]
async fn build_llm_agent_inner(
    name: &str,
    description: &str,
    llm: Arc<dyn Llm>,
    instruction: &str,
    max_iterations: u32,
    max_output_tokens: Option<u32>,
    tool_timeout: Duration,
    in_process_tools: &[InProcessTool],
    mcp_servers: &[McpServerSpec],
    skills: &[SkillSpec],
    skill_mode: SkillInjectionMode,
    subagents: &[SubagentSpec],
    capability_policy: CapabilityPolicy,
    working_dir: Option<&Path>,
    cancel: Option<&CancelToken>,
    registry: &AiRegistry,
    parent_profile: &ProviderProfile,
    warnings: &mut Vec<String>,
    temp_guards: &mut Vec<TempSkillDirGuard>,
    #[cfg(feature = "cli")] cli: Option<&crate::cli::CliRuntime>,
    #[cfg(feature = "acp")] acp: Option<&crate::acp::AcpRuntime>,
) -> Result<adk_agent::LlmAgent, AiError> {
    let mut full_instruction = instruction.to_owned();
    let mut tool_map: HashMap<String, Arc<dyn Tool>> = HashMap::new();

    let mut builder = LlmAgentBuilder::new(name)
        .description(description)
        .model(llm)
        .max_iterations(max_iterations)
        .tool_timeout(tool_timeout);
    if let Some(max_tok) = max_output_tokens {
        builder = builder
            .max_output_tokens(i32::try_from(max_tok).unwrap_or(i32::MAX));
    }

    for t in in_process_tools {
        let bridged: Arc<dyn Tool> =
            Arc::new(BridgedInProcessTool { tool: t.clone() });
        tool_map.insert(t.def.name.clone(), Arc::clone(&bridged));
        builder = builder.tool(bridged);
    }

    if !mcp_servers.is_empty() {
        let toolsets =
            connect_mcp_servers(mcp_servers, capability_policy, warnings)
                .await?;
        for ts in toolsets {
            builder = builder.toolset(ts);
        }
    }

    if !skills.is_empty() {
        match skill_mode {
            SkillInjectionMode::ProgressiveDisclosure => {
                let mut docs = Vec::with_capacity(skills.len());
                let mut catalog_lines = Vec::with_capacity(skills.len());
                for skill in skills {
                    let doc = skill_spec_to_document(skill, temp_guards)?;
                    catalog_lines
                        .push(format!("- `{}`: {}", doc.name, doc.description));
                    docs.push(doc);
                }
                let index = Arc::new(SkillIndex::new(docs));
                let skill_registry: Arc<dyn ToolRegistry> =
                    Arc::new(MapToolRegistry { tools: tool_map });
                let toolset = SkillToolset::new(
                    index,
                    skill_registry,
                    SkillToolsetConfig {
                        resource_access: ResourceAccessPolicy::ActivatedOnly,
                        validation_mode: ValidationMode::Permissive,
                        ..SkillToolsetConfig::default()
                    },
                );
                builder = builder.toolset(Arc::new(toolset));
                if !full_instruction.is_empty() {
                    full_instruction.push_str("\n\n");
                }
                full_instruction
                    .push_str("Available progressive-disclosure skills:\n");
                full_instruction.push_str(&catalog_lines.join("\n"));
            }
            SkillInjectionMode::Inline => {
                for skill in skills {
                    if !full_instruction.is_empty() {
                        full_instruction.push_str("\n\n");
                    }
                    let _ = write!(
                        full_instruction,
                        "[skill:{}]\n# {}\n{}\n\n{}\n[/skill]",
                        skill.name, skill.name, skill.description, skill.body
                    );
                }
            }
        }
    }

    for sub in subagents {
        let sub_tool = build_subagent_tool(
            sub,
            max_iterations,
            tool_timeout,
            skill_mode,
            capability_policy,
            working_dir,
            cancel,
            registry,
            parent_profile,
            warnings,
            temp_guards,
            #[cfg(feature = "cli")]
            cli,
            #[cfg(feature = "acp")]
            acp,
        )
        .await?;
        if let Some(tool) = sub_tool {
            builder = builder.tool(tool);
        }
    }

    if !full_instruction.trim().is_empty() {
        builder = builder.instruction(full_instruction);
    }

    builder
        .build()
        .map_err(|err| AiError::Runtime(err.to_string()))
}

#[allow(
    clippy::too_many_arguments,
    reason = "passes task execution context into recursive agent builder"
)]
fn build_llm_agent<'a>(
    name: &'a str,
    description: &'a str,
    llm: Arc<dyn Llm>,
    instruction: &'a str,
    max_iterations: u32,
    max_output_tokens: Option<u32>,
    tool_timeout: Duration,
    in_process_tools: &'a [InProcessTool],
    mcp_servers: &'a [McpServerSpec],
    skills: &'a [SkillSpec],
    skill_mode: SkillInjectionMode,
    subagents: &'a [SubagentSpec],
    capability_policy: CapabilityPolicy,
    working_dir: Option<&'a Path>,
    cancel: Option<&'a CancelToken>,
    registry: &'a AiRegistry,
    parent_profile: &'a ProviderProfile,
    warnings: &'a mut Vec<String>,
    temp_guards: &'a mut Vec<TempSkillDirGuard>,
    #[cfg(feature = "cli")] cli: Option<&'a crate::cli::CliRuntime>,
    #[cfg(feature = "acp")] acp: Option<&'a crate::acp::AcpRuntime>,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<adk_agent::LlmAgent, AiError>>
            + Send
            + 'a,
    >,
> {
    Box::pin(build_llm_agent_inner(
        name,
        description,
        llm,
        instruction,
        max_iterations,
        max_output_tokens,
        tool_timeout,
        in_process_tools,
        mcp_servers,
        skills,
        skill_mode,
        subagents,
        capability_policy,
        working_dir,
        cancel,
        registry,
        parent_profile,
        warnings,
        temp_guards,
        #[cfg(feature = "cli")]
        cli,
        #[cfg(feature = "acp")]
        acp,
    ))
}

#[allow(
    clippy::too_many_arguments,
    reason = "maps SubagentTarget across ADK, CLI, and ACP runtimes"
)]
async fn build_subagent_tool(
    sub: &SubagentSpec,
    max_iterations: u32,
    tool_timeout: Duration,
    skill_mode: SkillInjectionMode,
    capability_policy: CapabilityPolicy,
    working_dir: Option<&Path>,
    cancel: Option<&CancelToken>,
    registry: &AiRegistry,
    parent_profile: &ProviderProfile,
    warnings: &mut Vec<String>,
    temp_guards: &mut Vec<TempSkillDirGuard>,
    #[cfg(feature = "cli")] cli: Option<&crate::cli::CliRuntime>,
    #[cfg(feature = "acp")] acp: Option<&crate::acp::AcpRuntime>,
) -> Result<Option<Arc<dyn Tool>>, AiError> {
    let target_profile = match &sub.target {
        SubagentTarget::Inherit => parent_profile,
        SubagentTarget::Profile(p) => p.as_ref(),
    };

    match target_profile {
        ProviderProfile::AdkApi { .. } => {
            let resolved = resolve_adk_profile(registry, target_profile, None)?;
            let model_name = resolved
                .model
                .clone()
                .filter(|m| !m.trim().is_empty())
                .ok_or_else(|| {
                    AiError::InvalidConfig(format!(
                        "model name is required for subagent `{}`",
                        sub.name
                    ))
                })?;
            let llm = build_llm_for_resolved(
                &resolved,
                &model_name,
                &format!("subagent-{}", sub.name),
                cancel.cloned(),
                None,
                None,
                false,
            )
            .await?;

            let sub_agent = build_llm_agent(
                &sub.name,
                &sub.description,
                llm,
                &sub.instruction,
                max_iterations,
                None,
                tool_timeout,
                &sub.in_process_tools,
                &sub.mcp_servers,
                &sub.skills,
                skill_mode,
                &[],
                capability_policy,
                working_dir,
                cancel,
                registry,
                target_profile,
                warnings,
                temp_guards,
                #[cfg(feature = "cli")]
                cli,
                #[cfg(feature = "acp")]
                acp,
            )
            .await?;
            Ok(Some(Arc::new(AgentTool::new(Arc::new(sub_agent)))))
        }
        ProviderProfile::Cli { .. } => {
            #[cfg(feature = "cli")]
            {
                if let Some(cli_rt) = cli {
                    return Ok(Some(Arc::new(CliSubagentBridgeTool {
                        sub: sub.clone(),
                        registry: registry.clone(),
                        profile: target_profile.clone(),
                        cli: cli_rt.clone(),
                        working_dir: working_dir.map(Path::to_path_buf),
                        cancel: cancel.cloned(),
                    })));
                }
                if capability_policy == CapabilityPolicy::Strict {
                    return Err(AiError::UnsupportedCapability(format!(
                        "CLI runtime handle unavailable for subagent `{}`",
                        sub.name
                    )));
                }
                warnings.push(format!(
                    "skipping CLI subagent `{}`: CLI runtime unavailable",
                    sub.name
                ));
                Ok(None)
            }
            #[cfg(not(feature = "cli"))]
            {
                if capability_policy == CapabilityPolicy::Strict {
                    return Err(AiError::UnsupportedFeature("cli"));
                }
                warnings.push(format!(
                    "skipping CLI subagent `{}`: `cli` feature is disabled",
                    sub.name
                ));
                Ok(None)
            }
        }
        ProviderProfile::Acp { .. } => {
            #[cfg(feature = "acp")]
            {
                if let Some(acp_rt) = acp {
                    return Ok(Some(Arc::new(AcpSubagentBridgeTool {
                        sub: sub.clone(),
                        registry: registry.clone(),
                        profile: target_profile.clone(),
                        acp: acp_rt.clone(),
                        working_dir: working_dir.map(Path::to_path_buf),
                        cancel: cancel.cloned(),
                    })));
                }
                if capability_policy == CapabilityPolicy::Strict {
                    return Err(AiError::UnsupportedCapability(format!(
                        "ACP runtime handle unavailable for subagent `{}`",
                        sub.name
                    )));
                }
                warnings.push(format!(
                    "skipping ACP subagent `{}`: ACP runtime unavailable",
                    sub.name
                ));
                Ok(None)
            }
            #[cfg(not(feature = "acp"))]
            {
                if capability_policy == CapabilityPolicy::Strict {
                    return Err(AiError::UnsupportedFeature("acp"));
                }
                warnings.push(format!(
                    "skipping ACP subagent `{}`: `acp` feature is disabled",
                    sub.name
                ));
                Ok(None)
            }
        }
    }
}

#[cfg(feature = "adk-mcp")]
async fn connect_mcp_servers(
    servers: &[McpServerSpec],
    _policy: CapabilityPolicy,
    _warnings: &mut Vec<String>,
) -> Result<Vec<Arc<dyn Toolset>>, AiError> {
    use adk_tool::mcp::rmcp::{ServiceExt, transport::TokioChildProcess};
    use adk_tool::mcp::{
        AdkClientHandler, AutoDeclineElicitationHandler, McpHttpClientBuilder,
        McpToolset,
    };

    use crate::process::{ProcessAdapterFactory, ProcessEnv};

    let mut out: Vec<Arc<dyn Toolset>> = Vec::with_capacity(servers.len());
    for server in servers {
        match server {
            McpServerSpec::Stdio {
                name,
                command,
                args,
                env,
            } => {
                let proc_env = ProcessEnv::current();
                let resolved_prog = proc_env
                    .resolve_executable(command)
                    .unwrap_or_else(|| PathBuf::from(command));
                let adapter = ProcessAdapterFactory::create_for(proc_env.os);
                let prepared = adapter.prepare_batch_invocation(
                    &resolved_prog,
                    args,
                    &proc_env,
                );

                let mut cmd = tokio::process::Command::new(&prepared.program);
                cmd.args(&prepared.args);
                cmd.env(
                    "PATH",
                    proc_env.enriched_path_var_for(&[
                        &prepared.program,
                        &resolved_prog,
                    ]),
                );
                for (k, v) in env {
                    cmd.env(k, v);
                }
                #[cfg(windows)]
                {
                    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }

                let transport = TokioChildProcess::new(cmd).map_err(|err| {
                    AiError::Process(format!(
                        "failed to spawn MCP stdio server `{name}`: {err}"
                    ))
                })?;
                let client = AdkClientHandler::new(Arc::new(
                    AutoDeclineElicitationHandler,
                ))
                .serve(transport)
                .await
                .map_err(|err| {
                    AiError::Protocol(format!(
                        "failed to initialize MCP stdio server `{name}`: {err}"
                    ))
                })?;
                out.push(Arc::new(McpToolset::new(client)));
            }
            McpServerSpec::StreamableHttp { name, url, headers } => {
                let mut builder = McpHttpClientBuilder::new(url)
                    .timeout(Duration::from_secs(30));
                for (k, v) in headers {
                    builder = builder.header(k, v);
                }
                let toolset = builder.connect().await.map_err(|err| {
                    AiError::Protocol(format!(
                        "failed to connect MCP HTTP server `{name}`: {err}"
                    ))
                })?;
                out.push(Arc::new(toolset));
            }
        }
    }
    Ok(out)
}

#[cfg(not(feature = "adk-mcp"))]
#[allow(
    clippy::unused_async,
    reason = "matches async signature of adk-mcp-enabled build"
)]
async fn connect_mcp_servers(
    servers: &[McpServerSpec],
    policy: CapabilityPolicy,
    warnings: &mut Vec<String>,
) -> Result<Vec<Arc<dyn Toolset>>, AiError> {
    if !servers.is_empty() {
        if policy == CapabilityPolicy::Strict {
            return Err(AiError::UnsupportedFeature("adk-mcp"));
        }
        warnings.push(
            "MCP servers skipped because `adk-mcp` feature is not enabled"
                .into(),
        );
    }
    Ok(Vec::new())
}

struct BridgedInProcessTool {
    tool: InProcessTool,
}

#[async_trait]
impl Tool for BridgedInProcessTool {
    fn name(&self) -> &str {
        &self.tool.def.name
    }

    fn description(&self) -> &str {
        &self.tool.def.description
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(self.tool.def.parameters_schema.clone())
    }

    async fn execute(
        &self,
        _ctx: Arc<dyn ToolContext>,
        args: Value,
    ) -> adk_core::Result<Value> {
        self.tool
            .executor
            .execute(args)
            .await
            .map_err(AdkError::tool)
    }
}

#[cfg(feature = "cli")]
struct CliSubagentBridgeTool {
    sub: SubagentSpec,
    registry: AiRegistry,
    profile: ProviderProfile,
    cli: crate::cli::CliRuntime,
    working_dir: Option<PathBuf>,
    cancel: Option<CancelToken>,
}

#[cfg(feature = "cli")]
#[async_trait]
impl Tool for CliSubagentBridgeTool {
    fn name(&self) -> &str {
        &self.sub.name
    }

    fn description(&self) -> &str {
        &self.sub.description
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "request": {
                    "type": "string",
                    "description": format!("Request to send to CLI subagent `{}`", self.sub.name)
                }
            },
            "required": ["request"]
        }))
    }

    async fn execute(
        &self,
        _ctx: Arc<dyn ToolContext>,
        args: Value,
    ) -> adk_core::Result<Value> {
        let prompt = extract_subagent_request(&args);
        let mut sub_task =
            TaskDispatch::new(&self.sub.name, &self.sub.instruction)
                .with_input(TaskInput::text(prompt))
                .with_isolation(self.sub.isolation);
        for s in &self.sub.skills {
            sub_task = sub_task.with_skill(s.clone());
        }
        for m in &self.sub.mcp_servers {
            sub_task = sub_task.with_mcp_server(m.clone());
        }
        if let Some(ref wd) = self.working_dir {
            sub_task = sub_task.with_working_dir(wd);
        }
        if let Some(ref c) = self.cancel {
            sub_task = sub_task.with_cancel(c.clone());
        }

        let cli = self.cli.clone();
        let registry = self.registry.clone();
        let profile = self.profile.clone();
        let res = tokio::task::spawn_blocking(move || {
            cli.dispatch(&registry, &profile, &sub_task)
        })
        .await
        .map_err(|err| {
            AdkError::tool(format!("CLI subagent join error: {err}"))
        })?
        .map_err(|err| AdkError::tool(err.to_string()))?;

        Ok(json!({ "response": res.text }))
    }
}

#[cfg(feature = "acp")]
struct AcpSubagentBridgeTool {
    sub: SubagentSpec,
    registry: AiRegistry,
    profile: ProviderProfile,
    acp: crate::acp::AcpRuntime,
    working_dir: Option<PathBuf>,
    cancel: Option<CancelToken>,
}

#[cfg(feature = "acp")]
#[async_trait]
impl Tool for AcpSubagentBridgeTool {
    fn name(&self) -> &str {
        &self.sub.name
    }

    fn description(&self) -> &str {
        &self.sub.description
    }

    fn parameters_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "request": {
                    "type": "string",
                    "description": format!("Request to send to ACP subagent `{}`", self.sub.name)
                }
            },
            "required": ["request"]
        }))
    }

    async fn execute(
        &self,
        _ctx: Arc<dyn ToolContext>,
        args: Value,
    ) -> adk_core::Result<Value> {
        let prompt = extract_subagent_request(&args);
        let mut sub_task =
            TaskDispatch::new(&self.sub.name, &self.sub.instruction)
                .with_input(TaskInput::text(prompt))
                .with_isolation(self.sub.isolation);
        for s in &self.sub.skills {
            sub_task = sub_task.with_skill(s.clone());
        }
        for m in &self.sub.mcp_servers {
            sub_task = sub_task.with_mcp_server(m.clone());
        }
        if let Some(ref wd) = self.working_dir {
            sub_task = sub_task.with_working_dir(wd);
        }
        if let Some(ref c) = self.cancel {
            sub_task = sub_task.with_cancel(c.clone());
        }

        let res = self
            .acp
            .dispatch(&self.registry, &self.profile, &sub_task)
            .await
            .map_err(|err| AdkError::tool(err.to_string()))?;

        Ok(json!({ "response": res.text }))
    }
}

#[cfg(any(feature = "cli", feature = "acp"))]
fn extract_subagent_request(args: &Value) -> String {
    if let Some(req) = args.get("request").and_then(Value::as_str) {
        return req.to_owned();
    }
    match args {
        Value::String(s) => s.clone(),
        _ => serde_json::to_string(args).unwrap_or_default(),
    }
}

struct MapToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry for MapToolRegistry {
    fn resolve(&self, tool_name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(tool_name).cloned()
    }
}

struct TempSkillDirGuard {
    dir: PathBuf,
}

impl TempSkillDirGuard {
    fn create(skill_name: &str) -> Result<Self, AiError> {
        let seq = TEMP_SKILL_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let safe_name: String = skill_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dir = std::env::temp_dir()
            .join(format!("ai-dock-skill-{pid}-{seq}-{safe_name}"));
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempSkillDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn validate_safe_relative_path(rel: &str) -> Result<&Path, AiError> {
    if rel.trim().is_empty() || rel.starts_with(['/', '\\']) {
        return Err(AiError::InvalidConfig(format!(
            "unsafe skill resource relative path `{rel}`"
        )));
    }
    let p = Path::new(rel);
    if p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                Component::ParentDir
                    | Component::Prefix(_)
                    | Component::RootDir
            )
        })
    {
        return Err(AiError::InvalidConfig(format!(
            "unsafe skill resource relative path `{rel}`"
        )));
    }
    let segments: Vec<&str> = rel
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();
    if segments.is_empty()
        || segments.contains(&"..")
        || (segments.len() == 1 && segments[0].eq_ignore_ascii_case("SKILL.md"))
    {
        return Err(AiError::InvalidConfig(format!(
            "unsafe skill resource relative path `{rel}`"
        )));
    }
    Ok(p)
}

fn skill_spec_to_document(
    skill: &SkillSpec,
    temp_guards: &mut Vec<TempSkillDirGuard>,
) -> Result<SkillDocument, AiError> {
    let mut hasher = Sha256::new();
    hasher.update(skill.name.as_bytes());
    hasher.update(b"\n");
    hasher.update(skill.description.as_bytes());
    hasher.update(b"\n");
    hasher.update(skill.body.as_bytes());
    let hash = format!("{:x}", hasher.finalize());
    let short_hash: String = hash.chars().take(12).collect();
    let id = format!("{}-{short_hash}", skill.name);

    let path = if let Some(ref dir) = skill.dir {
        dir.join("SKILL.md")
    } else if skill.resources.is_empty() {
        PathBuf::new()
    } else {
        let guard = TempSkillDirGuard::create(&skill.name)?;
        let skill_md = guard.path().join("SKILL.md");
        let frontmatter = format!(
            "---\nname: {}\ndescription: {}\n---\n\n{}",
            skill.name, skill.description, skill.body
        );
        std::fs::write(&skill_md, frontmatter)?;
        for (rel, content) in &skill.resources {
            let safe_rel = validate_safe_relative_path(rel)?;
            let dest = guard.path().join(safe_rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(dest, content)?;
        }
        temp_guards.push(guard);
        skill_md
    };

    Ok(SkillDocument {
        id,
        name: skill.name.clone(),
        description: skill.description.clone(),
        version: None,
        license: None,
        compatibility: None,
        tags: Vec::new(),
        allowed_tools: skill.allowed_tools.clone(),
        references: skill
            .resources
            .iter()
            .map(|(rel, _)| rel.clone())
            .collect(),
        trigger: false,
        hint: None,
        metadata: HashMap::new(),
        body: skill.body.clone(),
        path,
        hash,
        last_modified: None,
        triggers: Vec::new(),
    })
}

fn sanitize_agent_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "ai_dock_agent".to_owned()
    } else {
        cleaned
    }
}

fn map_adk_error(err: &AdkError, api_key: &str) -> AiError {
    let msg = sanitize_secret(&err.message, api_key);
    let status = err.details.upstream_status_code;

    if err.category == ErrorCategory::Cancelled {
        return AiError::Cancelled;
    }
    if matches!(
        err.category,
        ErrorCategory::Unauthorized | ErrorCategory::Forbidden
    ) || matches!(status, Some(401 | 403))
    {
        return AiError::Unauthorized {
            status: status.unwrap_or(401),
            message: msg,
        };
    }
    if err.category == ErrorCategory::Timeout
        || matches!(status, Some(408 | 504))
    {
        return AiError::Runtime(format!("request timed out: {msg}"));
    }
    if err.component == ErrorComponent::Model
        && let Some(code) = status
    {
        return AiError::Http {
            status: Some(code),
            message: msg,
        };
    }
    AiError::Runtime(msg)
}

fn sanitize_ai_error(err: AiError, secret: &str) -> AiError {
    if secret.is_empty() {
        return err;
    }
    match err {
        AiError::InvalidConfig(m) => {
            AiError::InvalidConfig(sanitize_secret(&m, secret))
        }
        AiError::InsecureEndpoint(m) => {
            AiError::InsecureEndpoint(sanitize_secret(&m, secret))
        }
        AiError::Unauthorized { status, message } => AiError::Unauthorized {
            status,
            message: sanitize_secret(&message, secret),
        },
        AiError::Http { status, message } => AiError::Http {
            status,
            message: sanitize_secret(&message, secret),
        },
        AiError::Process(m) => AiError::Process(sanitize_secret(&m, secret)),
        AiError::Protocol(m) => AiError::Protocol(sanitize_secret(&m, secret)),
        AiError::Runtime(m) => AiError::Runtime(sanitize_secret(&m, secret)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        AdkRuntime, build_llm_for_resolved, resolve_adk_profile,
        skill_spec_to_document, validate_safe_relative_path,
    };
    use crate::api_preset::{
        ApiAuth, ApiPreset, ApiProtocol, ApiRequestHook, AuthContext,
    };
    use crate::error::AiError;
    use crate::registry::AiRegistry;
    use crate::types::{ProviderProfile, SkillSpec};

    struct DummyAuth;

    #[async_trait::async_trait]
    impl ApiAuth for DummyAuth {
        async fn apply_auth(
            &self,
            _headers: &mut http::HeaderMap,
            _ctx: &AuthContext<'_>,
        ) -> Result<(), AiError> {
            Ok(())
        }
    }

    struct DummyHook;

    #[async_trait::async_trait]
    impl ApiRequestHook for DummyHook {}

    #[tokio::test]
    async fn anthropic_and_gemini_reject_unsupported_hooks_without_factory() {
        let reg = AiRegistry::with_builtins()
            .register_api_preset(
                ApiPreset::new("ant-auth", "Ant Auth", ApiProtocol::Anthropic)
                    .with_base_url("https://ant.example.com")
                    .with_auth(Arc::new(DummyAuth)),
            )
            .register_api_preset(
                ApiPreset::new("gem-hook", "Gem Hook", ApiProtocol::Gemini)
                    .with_base_url("https://gem.example.com")
                    .with_request_hook(Arc::new(DummyHook)),
            )
            .build();

        let ant_profile = ProviderProfile::AdkApi {
            preset_id: "ant-auth".into(),
            protocol_override: None,
            base_url_override: None,
            api_key: Some("k".into()),
            model: Some("claude-sonnet-4-6".into()),
            extra_headers: vec![],
        };
        let ant_resolved =
            resolve_adk_profile(&reg, &ant_profile, None).unwrap();
        let ant_err = build_llm_for_resolved(
            &ant_resolved,
            "claude-sonnet-4-6",
            "s",
            None,
            None,
            None,
            false,
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(ant_err, AiError::UnsupportedCapability(_)));

        let gem_profile = ProviderProfile::AdkApi {
            preset_id: "gem-hook".into(),
            protocol_override: None,
            base_url_override: None,
            api_key: Some("k".into()),
            model: Some("gemini-2.5-pro".into()),
            extra_headers: vec![],
        };
        let gem_resolved =
            resolve_adk_profile(&reg, &gem_profile, None).unwrap();
        let gem_err = build_llm_for_resolved(
            &gem_resolved,
            "gemini-2.5-pro",
            "s",
            None,
            None,
            None,
            false,
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(gem_err, AiError::UnsupportedCapability(_)));

        let gem_hdr_profile = ProviderProfile::AdkApi {
            preset_id: "gemini".into(),
            protocol_override: None,
            base_url_override: None,
            api_key: Some("k".into()),
            model: Some("gemini-2.5-pro".into()),
            extra_headers: vec![("X-Custom".into(), "1".into())],
        };
        let gem_hdr_resolved =
            resolve_adk_profile(&reg, &gem_hdr_profile, None).unwrap();
        let gem_hdr_err = build_llm_for_resolved(
            &gem_hdr_resolved,
            "gemini-2.5-pro",
            "s",
            None,
            None,
            None,
            false,
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(gem_hdr_err, AiError::UnsupportedCapability(_)));
    }

    #[tokio::test]
    async fn inline_skill_with_resources_materializes_and_cleans_up_temp_dir() {
        let mut skill = SkillSpec::inline("mem-skill", "Desc", "Body");
        skill
            .resources
            .push(("references/doc.md".into(), "hello".into()));
        let mut guards = Vec::new();
        let doc = skill_spec_to_document(&skill, &mut guards).unwrap();
        assert!(doc.path.is_file());
        let parent = doc.path.parent().unwrap().to_path_buf();
        assert!(parent.join("references").join("doc.md").is_file());
        drop(guards);
        assert!(!parent.exists());

        let rt = AdkRuntime::new().unwrap();
        rt.close_persistent_session("nonexistent").await.unwrap();
    }

    #[test]
    fn validate_safe_relative_path_rejects_unsafe_inputs() {
        for bad in [
            "",
            "   ",
            ".",
            "./",
            "SKILL.md",
            "./SKILL.md",
            "skill.md",
            "/etc/passwd",
            "\\Windows\\System32\\cmd.exe",
            "../secret.txt",
            "references/../SKILL.md",
            "sub\\..\\SKILL.md",
        ] {
            assert!(
                validate_safe_relative_path(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
        assert!(validate_safe_relative_path("references/doc.md").is_ok());
    }
}
