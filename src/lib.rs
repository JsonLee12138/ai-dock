//! Unified Rust AI runtime dock converging **ADK**, **ACP**, and headless
//! **CLI** agent runtimes behind one dispatch, detection, and provisioning
//! surface.
//!
//! `ai-dock` is designed for desktop apps, TUI tools, and CLI hosts that need
//! to let end users choose among cloud/custom HTTP LLM APIs (`OpenAI`,
//! Anthropic, Gemini, and OpenAI-compatible gateways), Agent Client Protocol
//! (ACP) agents over JSON-RPC 2.0 stdio, or locally installed headless coding
//! CLIs without coupling application code to any single backend.
//!
//! # Feature Flags
//!
//! - `adk` *(default)*: Embedded agent runtime backed by `adk-* 3.0.0` with
//!   `OpenAI`, Anthropic, Gemini, progressive-disclosure `SKILL.md` skills,
//!   in-process tools, and heterogeneous subagent delegation.
//! - `adk-mcp`: Enables external stdio / Streamable HTTP MCP servers on ADK
//!   dispatches (`adk-tool/mcp`).
//! - `cli` *(default)*: Zero-HTTP headless CLI registry, cross-platform PATH
//!   detection, Windows `.cmd`/`.bat` shim unwrapping, and ephemeral MCP flags.
//! - `acp` *(default)*: Built-in ACP agent registry (`agent-client-protocol
//!   5.9.0`), `OneShot` / `Persistent` sessions, and permission gating.
//! - `blocking`: Synchronous [`BlockingAiDock`] facade backed by a shared
//!   Tokio runtime for GPUI and other non-Tokio host applications.
//!
//! # Quick Start
//!
//! ```no_run
//! use ai_dock::{AiDock, AiRegistry, ApiPreset, ApiProtocol};
//!
//! # #[cfg(feature = "adk")]
//! # async fn demo() -> Result<(), ai_dock::AiError> {
//! let registry = AiRegistry::with_builtins()
//!     .with_common_api_presets()
//!     .register_api_preset(
//!         ApiPreset::new("corp-gw", "Corp AI Gateway", ApiProtocol::OpenAi)
//!             .with_base_url("https://llm.corp.internal/v1"),
//!     )
//!     .build();
//!
//! let dock = AiDock::new(registry)?;
//! let cli_tools = dock.detect_cli_tools(Default::default()).await;
//! let acp_agents = dock.detect_acp_agents(Default::default()).await;
//! println!("cli={} acp={}", cli_tools.len(), acp_agents.len());
//! # Ok(())
//! # }
//! ```

pub mod acp;
#[cfg(feature = "adk")]
mod adk;
pub mod api_preset;
#[cfg(feature = "blocking")]
pub mod blocking;
pub mod cancel;
pub mod cli;
pub mod detect;
pub mod dock;
pub mod error;
mod process;
pub mod provision;
pub mod registry;
mod text;
pub mod types;

#[cfg(feature = "adk")]
pub use api_preset::{
    ApiAuth, ApiCallContext, ApiProbeHooks, ApiRequestContext, ApiRequestHook,
    AuthContext, CustomLlmFactory,
};
pub use api_preset::{ApiPreset, ApiProtocol, PresetMeta};
#[cfg(feature = "blocking")]
pub use blocking::BlockingAiDock;
pub use cancel::CancelToken;
pub use detect::{
    DetectOptions, DetectionReport, InstallStatus, LocalToolKind,
};
pub use dock::AiDock;
pub use error::AiError;
pub use provision::{
    ProvisionBundle, ProvisionReceipt, ProvisionStatus, ProvisionTarget,
};
pub use registry::{
    AcpLaunchKind, AcpSpec, AiRegistry, AiRegistryBuilder, CliModelListKind,
    CliOutputFormat, CliPromptMode, CliSpec,
};
pub use types::{
    AcpAuthMethod, AcpAuthStatus, AiEvent, AiStage, CapabilityPolicy,
    ConnectionResult, DiscoveredModel, InProcessTool, IsolationPolicy,
    McpServerSpec, Message, ModelDiscoveryResult, ModelSpeedResult,
    PermissionPolicy, ProbeOptions, ProviderProfile, RuntimeKind, SessionMode,
    SkillInjectionMode, SkillSpec, SubagentSpec, SubagentTarget, TaskDispatch,
    TaskInput, TaskResult, TokenUsage, ToolCallStatus, ToolDef, ToolExecutor,
};
