//! API protocol descriptors, preset metadata, and ADK gateway hooks.

use std::fmt;
#[cfg(feature = "adk")]
use std::sync::Arc;

use serde::{Deserialize, Serialize};

#[cfg(feature = "adk")]
use crate::error::AiError;
#[cfg(feature = "adk")]
use crate::types::{AiEvent, DiscoveredModel, ModelSpeedResult, TaskResult};

/// Wire protocol family supported by [`ApiPreset`] and the ADK runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApiProtocol {
    /// `OpenAI` Chat Completions and `OpenAI`-compatible gateways.
    OpenAi,
    /// Anthropic Messages API.
    Anthropic,
    /// Google Gemini Generative Language API.
    Gemini,
}

impl ApiProtocol {
    /// Returns the canonical lowercase protocol identifier.
    pub const fn id(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }

    /// Parses a protocol identifier case-insensitively.
    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim().to_ascii_lowercase().as_str() {
            "openai" | "openai-compatible" => Some(Self::OpenAi),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "gemini" | "google" => Some(Self::Gemini),
            _ => None,
        }
    }

    /// Returns the default public API base URL for this protocol.
    pub const fn default_base_url(self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Gemini => "https://generativelanguage.googleapis.com",
        }
    }
}

impl fmt::Display for ApiProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// Static configuration metadata describing an [`ApiPreset`].
#[derive(Clone, PartialEq, Eq)]
pub struct PresetMeta {
    /// Unique preset identifier (e.g. `"openai"`, `"deepseek"`, `"my-cloud"`).
    pub id: String,
    /// Human-readable display label.
    pub display_name: String,
    /// Default wire protocol used by this preset.
    pub protocol: ApiProtocol,
    /// Optional default endpoint base URL.
    pub base_url: Option<String>,
    /// Optional default model identifier.
    pub default_model: Option<String>,
    /// Optional environment variable name searched for an API key.
    pub env_api_key: Option<String>,
    /// Default HTTP headers attached to every request for this preset.
    pub default_headers: Vec<(String, String)>,
    /// Whether non-loopback `http://` endpoints are permitted.
    pub allow_insecure_http: bool,
    /// Hint for host UIs to lock the endpoint URL input.
    pub locked_endpoint: bool,
    /// Whether callers are expected to supply an API key.
    pub requires_api_key: bool,
}

impl fmt::Debug for PresetMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PresetMeta")
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("default_model", &self.default_model)
            .field("env_api_key", &self.env_api_key)
            .field(
                "default_headers",
                &crate::types::redact_headers_for_debug(&self.default_headers),
            )
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("locked_endpoint", &self.locked_endpoint)
            .field("requires_api_key", &self.requires_api_key)
            .finish()
    }
}

/// Read-only authentication context passed to [`ApiAuth::apply_auth`].
#[cfg(feature = "adk")]
#[derive(Clone, Copy, Debug)]
pub struct AuthContext<'a> {
    /// Resolved preset identifier.
    pub preset_id: &'a str,
    /// Target model identifier, if known.
    pub model: Option<&'a str>,
    /// Normalized endpoint URL being called.
    pub endpoint: &'a str,
}

/// Pluggable dynamic authentication & 401 refresh handler for [`ApiPreset`].
#[cfg(feature = "adk")]
#[async_trait::async_trait]
pub trait ApiAuth: Send + Sync {
    /// Applies authentication headers prior to sending a request.
    async fn apply_auth(
        &self,
        headers: &mut http::HeaderMap,
        ctx: &AuthContext<'_>,
    ) -> Result<(), AiError>;

    /// Invoked on HTTP `401`. Returning `Ok(true)` triggers a single replay.
    async fn on_unauthorized(
        &self,
        _status: u16,
        _body: &str,
    ) -> Result<bool, AiError> {
        Ok(false)
    }
}

/// Mutable request context passed to [`ApiRequestHook::before_request`].
#[cfg(feature = "adk")]
#[derive(Debug)]
pub struct ApiRequestContext<'a> {
    /// Resolved preset identifier.
    pub preset_id: &'a str,
    /// Model identifier for the request.
    pub model: &'a str,
    /// Logical session identifier.
    pub session_id: &'a str,
    /// Mutable HTTP headers to be sent.
    pub headers: &'a mut http::HeaderMap,
    /// Mutable JSON request payload.
    pub body: &'a mut serde_json::Value,
}

/// Request/SSE lifecycle hook for custom cloud gateways.
#[cfg(feature = "adk")]
#[async_trait::async_trait]
pub trait ApiRequestHook: Send + Sync {
    /// Runs before dispatching an inference request.
    async fn before_request(
        &self,
        _ctx: &mut ApiRequestContext<'_>,
    ) -> Result<(), AiError> {
        Ok(())
    }

    /// Invoked for each SSE comment line (`: ...`) received during streaming.
    fn on_sse_comment(&self, _comment: &str, _emit: &dyn Fn(AiEvent)) {}

    /// Returns whether a retryable HTTP status (`429` or `503`) should trigger
    /// transient exponential backoff retry. Returning `false` surfaces the error
    /// immediately (for example on quota exhaustion or billing blocks).
    fn should_retry_http(&self, _status: u16, _body: &str) -> bool {
        true
    }
}

/// Resolved endpoint & credential context passed to probe hooks and factories.
#[cfg(feature = "adk")]
#[derive(Clone, Copy)]
pub struct ApiCallContext<'a> {
    /// Resolved preset identifier.
    pub preset_id: &'a str,
    /// Resolved wire protocol.
    pub protocol: ApiProtocol,
    /// Normalized base URL.
    pub base_url: &'a str,
    /// Resolved API key (redacted in `Debug`).
    pub api_key: &'a str,
    /// Optional resolved model identifier.
    pub model: Option<&'a str>,
}

#[cfg(feature = "adk")]
impl fmt::Debug for ApiCallContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_key = if self.api_key.is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        };
        f.debug_struct("ApiCallContext")
            .field("preset_id", &self.preset_id)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("api_key", &redacted_key)
            .field("model", &self.model)
            .finish()
    }
}

/// Custom model discovery, speed probe, and post-run hooks for [`ApiPreset`].
#[cfg(feature = "adk")]
#[async_trait::async_trait]
pub trait ApiProbeHooks: Send + Sync {
    /// Overrides remote model discovery when returning `Some(...)`.
    async fn discover_models(
        &self,
        _ctx: &ApiCallContext<'_>,
    ) -> Option<Result<Vec<DiscoveredModel>, AiError>> {
        None
    }

    /// Overrides model speed probing when returning `Some(...)`.
    async fn probe_model(
        &self,
        _ctx: &ApiCallContext<'_>,
        _model: &str,
    ) -> Option<Result<ModelSpeedResult, AiError>> {
        None
    }

    /// Notified once an ADK dispatch finishes.
    async fn after_run(&self, _outcome: &Result<TaskResult, AiError>) {}
}

/// Escape hatch producing a custom `adk_core::Llm` for non-standard gateways.
#[cfg(feature = "adk")]
#[async_trait::async_trait]
pub trait CustomLlmFactory: Send + Sync {
    /// Constructs a custom `adk_core::Llm` instance for the given call context.
    async fn create_llm(
        &self,
        ctx: &ApiCallContext<'_>,
    ) -> Result<Arc<dyn adk_core::Llm>, AiError>;
}

/// Declarative API preset template registered in [`crate::AiRegistry`].
#[derive(Clone)]
pub struct ApiPreset {
    meta: PresetMeta,
    #[cfg(feature = "adk")]
    auth: Option<Arc<dyn ApiAuth>>,
    #[cfg(feature = "adk")]
    request_hook: Option<Arc<dyn ApiRequestHook>>,
    #[cfg(feature = "adk")]
    probe_hooks: Option<Arc<dyn ApiProbeHooks>>,
    #[cfg(feature = "adk")]
    custom_llm_factory: Option<Arc<dyn CustomLlmFactory>>,
}

impl fmt::Debug for ApiPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut ds = f.debug_struct("ApiPreset");
        ds.field("meta", &self.meta);
        #[cfg(feature = "adk")]
        {
            ds.field("has_auth", &self.auth.is_some())
                .field("has_request_hook", &self.request_hook.is_some())
                .field("has_probe_hooks", &self.probe_hooks.is_some())
                .field(
                    "has_custom_llm_factory",
                    &self.custom_llm_factory.is_some(),
                );
        }
        ds.finish()
    }
}

impl ApiPreset {
    /// Creates a new API preset with default flags (`requires_api_key = true`).
    pub fn new(
        id: impl Into<String>,
        display_name: impl Into<String>,
        protocol: ApiProtocol,
    ) -> Self {
        Self {
            meta: PresetMeta {
                id: id.into(),
                display_name: display_name.into(),
                protocol,
                base_url: None,
                default_model: None,
                env_api_key: None,
                default_headers: Vec::new(),
                allow_insecure_http: false,
                locked_endpoint: false,
                requires_api_key: true,
            },
            #[cfg(feature = "adk")]
            auth: None,
            #[cfg(feature = "adk")]
            request_hook: None,
            #[cfg(feature = "adk")]
            probe_hooks: None,
            #[cfg(feature = "adk")]
            custom_llm_factory: None,
        }
    }

    /// Sets the default base URL for this preset.
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.meta.base_url = Some(base_url.into());
        self
    }

    /// Sets the default model identifier for this preset.
    #[must_use]
    pub fn with_default_model(mut self, model: impl Into<String>) -> Self {
        self.meta.default_model = Some(model.into());
        self
    }

    /// Sets the environment variable name checked for an API key fallback.
    #[must_use]
    pub fn with_env_api_key(mut self, env_var: impl Into<String>) -> Self {
        self.meta.env_api_key = Some(env_var.into());
        self
    }

    /// Appends a default HTTP header to every request made via this preset.
    #[must_use]
    pub fn with_default_header(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.meta.default_headers.push((key.into(), value.into()));
        self
    }

    /// Controls whether non-loopback `http://` URLs are allowed.
    #[must_use]
    pub const fn with_allow_insecure_http(mut self, allow: bool) -> Self {
        self.meta.allow_insecure_http = allow;
        self
    }

    /// Marks the preset endpoint as locked in host configuration UIs.
    #[must_use]
    pub const fn with_locked_endpoint(mut self, locked: bool) -> Self {
        self.meta.locked_endpoint = locked;
        self
    }

    /// Sets whether callers must supply an API key for this preset.
    #[must_use]
    pub const fn with_requires_api_key(mut self, requires: bool) -> Self {
        self.meta.requires_api_key = requires;
        self
    }

    /// Attaches a dynamic authentication handler.
    #[cfg(feature = "adk")]
    #[must_use]
    pub fn with_auth(mut self, auth: Arc<dyn ApiAuth>) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Attaches a request/SSE comment hook.
    #[cfg(feature = "adk")]
    #[must_use]
    pub fn with_request_hook(mut self, hook: Arc<dyn ApiRequestHook>) -> Self {
        self.request_hook = Some(hook);
        self
    }

    /// Attaches custom discovery, speed probe, and post-run hooks.
    #[cfg(feature = "adk")]
    #[must_use]
    pub fn with_probe_hooks(mut self, hooks: Arc<dyn ApiProbeHooks>) -> Self {
        self.probe_hooks = Some(hooks);
        self
    }

    /// Attaches a custom `adk_core::Llm` factory.
    #[cfg(feature = "adk")]
    #[must_use]
    pub fn with_custom_llm_factory(
        mut self,
        factory: Arc<dyn CustomLlmFactory>,
    ) -> Self {
        self.custom_llm_factory = Some(factory);
        self
    }

    /// Returns the static preset metadata.
    pub const fn meta(&self) -> &PresetMeta {
        &self.meta
    }

    /// Returns the attached dynamic authentication handler, if any.
    #[cfg(feature = "adk")]
    pub fn auth(&self) -> Option<&Arc<dyn ApiAuth>> {
        self.auth.as_ref()
    }

    /// Returns the attached request/SSE hook, if any.
    #[cfg(feature = "adk")]
    pub fn request_hook(&self) -> Option<&Arc<dyn ApiRequestHook>> {
        self.request_hook.as_ref()
    }

    /// Returns the attached probe hooks, if any.
    #[cfg(feature = "adk")]
    pub fn probe_hooks(&self) -> Option<&Arc<dyn ApiProbeHooks>> {
        self.probe_hooks.as_ref()
    }

    /// Returns the attached custom LLM factory, if any.
    #[cfg(feature = "adk")]
    pub fn custom_llm_factory(&self) -> Option<&Arc<dyn CustomLlmFactory>> {
        self.custom_llm_factory.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiPreset, ApiProtocol};

    #[test]
    fn preset_meta_and_api_preset_debug_redact_secret_headers() {
        let preset = ApiPreset::new("gw", "Gateway", ApiProtocol::OpenAi)
            .with_default_header("Authorization", "Bearer gw-secret-jwt")
            .with_default_header("x-api-key", "gw-secret-key")
            .with_default_header("X-Tenant", "public-tenant");

        let meta_dbg = format!("{:?}", preset.meta());
        let preset_dbg = format!("{preset:?}");

        for s in [&meta_dbg, &preset_dbg] {
            assert!(!s.contains("gw-secret-jwt"), "leaked: {s}");
            assert!(!s.contains("gw-secret-key"), "leaked: {s}");
            assert!(s.contains("public-tenant"));
        }
    }
}
