//! Core domain types shared across ADK, CLI, and ACP runtimes.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::api_preset::ApiProtocol;
use crate::cancel::CancelToken;
use crate::error::AiError;

/// Identifies one of the three first-class execution runtimes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuntimeKind {
    /// In-process ADK API agent runtime.
    AdkApi,
    /// Headless local CLI subprocess runtime.
    Cli,
    /// Agent Client Protocol JSON-RPC stdio runtime.
    Acp,
}

fn is_secret_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "authorization"
        || lower == "proxy-authorization"
        || lower == "x-api-key"
        || lower == "api-key"
        || lower == "x-goog-api-key"
}

pub(crate) fn redact_headers_for_debug(
    headers: &[(String, String)],
) -> Vec<(&str, &str)> {
    headers
        .iter()
        .map(|(k, v)| {
            if is_secret_header_name(k) {
                (k.as_str(), "<redacted>")
            } else {
                (k.as_str(), v.as_str())
            }
        })
        .collect()
}

/// Runtime-specific profile describing how to reach a provider or local tool.
#[derive(Clone)]
pub enum ProviderProfile {
    /// Cloud or local HTTP API endpoint executed via the ADK runtime.
    AdkApi {
        /// Preset identifier registered in [`crate::AiRegistry`].
        preset_id: String,
        /// Optional override of the preset's wire protocol.
        protocol_override: Option<ApiProtocol>,
        /// Optional override of the preset's base URL.
        base_url_override: Option<String>,
        /// Optional API key (redacted in `Debug` output).
        api_key: Option<String>,
        /// Optional model identifier override.
        model: Option<String>,
        /// Extra HTTP headers appended to requests.
        extra_headers: Vec<(String, String)>,
    },
    /// Local headless CLI tool executed via the CLI runtime.
    Cli {
        /// CLI specification identifier or alias in [`crate::AiRegistry`].
        spec_id: String,
        /// Optional executable name or path override.
        command_override: Option<String>,
        /// Optional full argument template override.
        args_override: Option<Vec<String>>,
        /// Optional model flag value.
        model: Option<String>,
        /// Optional working directory for the subprocess.
        working_dir: Option<PathBuf>,
        /// Additional trailing CLI arguments.
        extra_args: Vec<String>,
        /// Additional environment variables passed to the subprocess.
        env: Vec<(String, String)>,
    },
    /// Local ACP JSON-RPC agent executed via the ACP runtime.
    Acp {
        /// ACP specification identifier or alias in [`crate::AiRegistry`].
        spec_id: String,
        /// Optional executable name or path override.
        command_override: Option<String>,
        /// Optional full launch arguments override.
        args_override: Option<Vec<String>>,
        /// Optional model identifier.
        model: Option<String>,
        /// Optional session mode override.
        session_mode_override: Option<SessionMode>,
        /// Optional permission policy override.
        permission_policy_override: Option<PermissionPolicy>,
    },
}

impl ProviderProfile {
    /// Returns the runtime kind selected by this profile.
    pub const fn runtime_kind(&self) -> RuntimeKind {
        match self {
            Self::AdkApi { .. } => RuntimeKind::AdkApi,
            Self::Cli { .. } => RuntimeKind::Cli,
            Self::Acp { .. } => RuntimeKind::Acp,
        }
    }
}

impl fmt::Debug for ProviderProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AdkApi {
                preset_id,
                protocol_override,
                base_url_override,
                api_key,
                model,
                extra_headers,
            } => f
                .debug_struct("ProviderProfile::AdkApi")
                .field("preset_id", preset_id)
                .field("protocol_override", protocol_override)
                .field("base_url_override", base_url_override)
                .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
                .field("model", model)
                .field(
                    "extra_headers",
                    &redact_headers_for_debug(extra_headers),
                )
                .finish(),
            Self::Cli {
                spec_id,
                command_override,
                args_override,
                model,
                working_dir,
                extra_args,
                env,
            } => f
                .debug_struct("ProviderProfile::Cli")
                .field("spec_id", spec_id)
                .field("command_override", command_override)
                .field("args_override", args_override)
                .field("model", model)
                .field("working_dir", working_dir)
                .field("extra_args", extra_args)
                .field("env_count", &env.len())
                .finish(),
            Self::Acp {
                spec_id,
                command_override,
                args_override,
                model,
                session_mode_override,
                permission_policy_override,
            } => f
                .debug_struct("ProviderProfile::Acp")
                .field("spec_id", spec_id)
                .field("command_override", command_override)
                .field("args_override", args_override)
                .field("model", model)
                .field("session_mode_override", session_mode_override)
                .field("permission_policy_override", permission_policy_override)
                .finish(),
        }
    }
}

/// Controls whether a dispatched task runs isolated from host global state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IsolationPolicy {
    /// Isolate instructions, skills, MCP servers, and session history.
    #[default]
    Isolated,
    /// Allow the target tool's host-wide configuration and history.
    SharedHost,
}

/// Controls how runtimes handle capabilities they do not natively support.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CapabilityPolicy {
    /// Degrade gracefully and record actionable warnings on [`TaskResult`].
    #[default]
    BestEffort,
    /// Fail fast with [`AiError::UnsupportedCapability`] or
    /// [`AiError::UnsupportedFeature`].
    Strict,
}

/// Controls session lifetime across dispatches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SessionMode {
    /// Create a fresh ephemeral session and tear it down on completion.
    #[default]
    OneShot,
    /// Reuse a pooled session identified by `session_key`.
    Persistent {
        /// Logical pool key identifying the reusable session.
        session_key: String,
        /// Optional idle eviction timeout.
        idle_timeout: Option<Duration>,
    },
}

/// Permission guardrail enforced for tool calls in ACP and CLI runtimes.
#[derive(Clone, Default)]
pub enum PermissionPolicy {
    /// Reject every permission request.
    #[default]
    DenyAll,
    /// Approve read-only operations and reject mutating/execution requests.
    AllowReadOnly,
    /// Approve all permission requests.
    AllowAll,
    /// Custom predicate receiving `(tool_name, raw_input)`.
    #[allow(
        clippy::type_complexity,
        reason = "public enum variant callback signature per API contract"
    )]
    Custom(Arc<dyn Fn(&str, &serde_json::Value) -> bool + Send + Sync>),
}

impl fmt::Debug for PermissionPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DenyAll => f.write_str("PermissionPolicy::DenyAll"),
            Self::AllowReadOnly => {
                f.write_str("PermissionPolicy::AllowReadOnly")
            }
            Self::AllowAll => f.write_str("PermissionPolicy::AllowAll"),
            Self::Custom(_) => f.write_str("PermissionPolicy::Custom(<fn>)"),
        }
    }
}

/// Declarative MCP server specification mounted into tasks or provisioned.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpServerSpec {
    /// Local stdio child-process MCP server.
    Stdio {
        /// Logical server name.
        name: String,
        /// Executable command or path.
        command: String,
        /// Command-line arguments.
        args: Vec<String>,
        /// Environment variables passed to the MCP process.
        env: Vec<(String, String)>,
    },
    /// Remote Streamable HTTP MCP endpoint.
    StreamableHttp {
        /// Logical server name.
        name: String,
        /// HTTP(S) endpoint URL.
        url: String,
        /// Extra HTTP headers attached to requests.
        headers: Vec<(String, String)>,
    },
}

impl fmt::Debug for McpServerSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio {
                name,
                command,
                args,
                env,
            } => {
                let redacted_env: Vec<(&str, &str)> = env
                    .iter()
                    .map(|(k, _)| (k.as_str(), "<redacted>"))
                    .collect();
                f.debug_struct("McpServerSpec::Stdio")
                    .field("name", name)
                    .field("command", command)
                    .field("args", args)
                    .field("env", &redacted_env)
                    .finish()
            }
            Self::StreamableHttp { name, url, headers } => f
                .debug_struct("McpServerSpec::StreamableHttp")
                .field("name", name)
                .field("url", url)
                .field("headers", &redact_headers_for_debug(headers))
                .finish(),
        }
    }
}

impl McpServerSpec {
    /// Constructs a stdio [`McpServerSpec`].
    pub fn stdio<I, S>(
        name: impl Into<String>,
        command: impl Into<String>,
        args: I,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Stdio {
            name: name.into(),
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
            env: Vec::new(),
        }
    }

    /// Constructs a Streamable HTTP [`McpServerSpec`].
    pub fn http(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self::StreamableHttp {
            name: name.into(),
            url: url.into(),
            headers: Vec::new(),
        }
    }

    /// Appends an environment variable on a [`McpServerSpec::Stdio`] spec.
    #[must_use]
    pub fn with_env(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        if let Self::Stdio { env, .. } = &mut self {
            env.push((key.into(), value.into()));
        }
        self
    }

    /// Appends an HTTP header on a [`McpServerSpec::StreamableHttp`] spec.
    #[must_use]
    pub fn with_header(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        if let Self::StreamableHttp { headers, .. } = &mut self {
            headers.push((key.into(), value.into()));
        }
        self
    }

    /// Returns the configured server name.
    pub fn name(&self) -> &str {
        match self {
            Self::Stdio { name, .. } | Self::StreamableHttp { name, .. } => {
                name
            }
        }
    }
}

/// JSON-schema descriptor for an in-process Rust tool.
#[derive(Clone, Debug)]
pub struct ToolDef {
    /// Tool identifier exposed to the model.
    pub name: String,
    /// Description explaining when and how to invoke the tool.
    pub description: String,
    /// JSON Schema object describing accepted arguments.
    pub parameters_schema: serde_json::Value,
}

impl ToolDef {
    /// Creates a new tool definition.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters_schema: serde_json::Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters_schema,
        }
    }

    /// Pairs this definition with an executor to produce an [`InProcessTool`].
    pub fn with_executor(
        self,
        executor: Arc<dyn ToolExecutor>,
    ) -> InProcessTool {
        InProcessTool {
            def: self,
            executor,
        }
    }
}

/// Runtime-agnostic async executor for an [`InProcessTool`].
pub trait ToolExecutor: Send + Sync {
    /// Executes the tool with parsed JSON arguments.
    fn execute<'a>(
        &'a self,
        args: serde_json::Value,
    ) -> Pin<
        Box<dyn Future<Output = Result<serde_json::Value, String>> + Send + 'a>,
    >;
}

/// In-process Rust tool zero-overhead-bridged into the ADK runtime.
#[derive(Clone)]
pub struct InProcessTool {
    /// Tool schema and metadata.
    pub def: ToolDef,
    /// Tool implementation.
    pub executor: Arc<dyn ToolExecutor>,
}

impl fmt::Debug for InProcessTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InProcessTool")
            .field("def", &self.def)
            .field("executor", &"<executor>")
            .finish()
    }
}

impl From<(ToolDef, Arc<dyn ToolExecutor>)> for InProcessTool {
    fn from((def, executor): (ToolDef, Arc<dyn ToolExecutor>)) -> Self {
        Self { def, executor }
    }
}

/// Controls how [`SkillSpec`] entries are presented to a runtime.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SkillInjectionMode {
    /// Expose skill index/tools for on-demand loading (`adk-skill`).
    #[default]
    ProgressiveDisclosure,
    /// Inline skill instructions directly into the task prompt/instruction.
    Inline,
}

/// Agent skill conforming to the `agentskills.io` `SKILL.md` format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillSpec {
    /// Skill identifier (kebab-case).
    pub name: String,
    /// Short summary used for progressive-disclosure matching.
    pub description: String,
    /// Markdown body of `SKILL.md` (excluding YAML frontmatter).
    pub body: String,
    /// Source directory when loaded from disk.
    pub dir: Option<PathBuf>,
    /// Optional `allowed-tools` entries declared in frontmatter.
    pub allowed_tools: Vec<String>,
    /// Bundled relative resource files `(relative_path, contents)`.
    pub resources: Vec<(String, String)>,
}

impl SkillSpec {
    /// Loads a `SKILL.md` skill directory and its bundled resources.
    pub fn from_dir(path: impl AsRef<Path>) -> Result<Self, AiError> {
        let dir = path.as_ref();
        let skill_md_path = dir.join("SKILL.md");
        let raw = std::fs::read_to_string(&skill_md_path).map_err(|err| {
            AiError::InvalidConfig(format!(
                "failed to read `{}`: {err}",
                skill_md_path.display()
            ))
        })?;

        let (name, description, allowed_tools, body) =
            parse_skill_markdown(&raw, &skill_md_path)?;

        let mut resources = Vec::new();
        for sub in ["references", "assets", "scripts"] {
            let sub_dir = dir.join(sub);
            if sub_dir.is_dir() {
                collect_skill_resources(dir, &sub_dir, &mut resources)?;
            }
        }
        resources.sort_by(|a, b| a.0.cmp(&b.0));

        Ok(Self {
            name,
            description,
            body,
            dir: Some(dir.to_path_buf()),
            allowed_tools,
            resources,
        })
    }

    /// Creates an in-memory inline skill without a backing directory.
    pub fn inline(
        name: impl Into<String>,
        description: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            body: body.into(),
            dir: None,
            allowed_tools: Vec::new(),
            resources: Vec::new(),
        }
    }
}

/// Target runtime or profile for a delegated [`SubagentSpec`].
#[derive(Clone, Debug)]
pub enum SubagentTarget {
    /// Inherit the parent dispatch's provider profile.
    Inherit,
    /// Delegate to a specific (possibly heterogeneous) provider profile.
    Profile(Box<ProviderProfile>),
}

/// Declarative subagent specification attached to a [`TaskDispatch`].
#[derive(Clone, Debug)]
pub struct SubagentSpec {
    /// Subagent tool/agent name.
    pub name: String,
    /// Description used by the parent agent to decide when to delegate.
    pub description: String,
    /// Isolated system instruction for the subagent.
    pub instruction: String,
    /// Execution target for the subagent.
    pub target: SubagentTarget,
    /// Isolation policy applied to the subagent.
    pub isolation: IsolationPolicy,
    /// Skills mounted exclusively for the subagent.
    pub skills: Vec<SkillSpec>,
    /// MCP servers mounted exclusively for the subagent.
    pub mcp_servers: Vec<McpServerSpec>,
    /// In-process Rust tools mounted exclusively for the subagent.
    pub in_process_tools: Vec<InProcessTool>,
}

impl SubagentSpec {
    /// Creates a new subagent specification inheriting the parent profile.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        instruction: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            instruction: instruction.into(),
            target: SubagentTarget::Inherit,
            isolation: IsolationPolicy::Isolated,
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            in_process_tools: Vec::new(),
        }
    }

    /// Sets the execution target for this subagent.
    #[must_use]
    pub fn with_target(mut self, target: SubagentTarget) -> Self {
        self.target = target;
        self
    }

    /// Sets the isolation policy for this subagent.
    #[must_use]
    pub const fn with_isolation(mut self, isolation: IsolationPolicy) -> Self {
        self.isolation = isolation;
        self
    }

    /// Attaches a skill to this subagent.
    #[must_use]
    pub fn with_skill(mut self, skill: SkillSpec) -> Self {
        self.skills.push(skill);
        self
    }

    /// Attaches an MCP server to this subagent.
    #[must_use]
    pub fn with_mcp_server(mut self, server: McpServerSpec) -> Self {
        self.mcp_servers.push(server);
        self
    }

    /// Attaches an in-process Rust tool to this subagent.
    #[must_use]
    pub fn with_in_process_tool(
        mut self,
        tool: impl Into<InProcessTool>,
    ) -> Self {
        self.in_process_tools.push(tool.into());
        self
    }
}

/// Single conversational message passed inside [`TaskInput::Messages`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Role name (e.g. `"user"`, `"assistant"`, `"system"`).
    pub role: String,
    /// Textual message content.
    pub content: String,
}

impl Message {
    /// Creates a `"user"` message.
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
        }
    }

    /// Creates an `"assistant"` message.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
        }
    }

    /// Creates a `"system"` message.
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
        }
    }
}

/// Input payload passed to a [`TaskDispatch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskInput {
    /// Single user prompt string.
    Text(String),
    /// Multi-turn message sequence.
    Messages(Vec<Message>),
}

impl Default for TaskInput {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl TaskInput {
    /// Creates a single-prompt [`TaskInput::Text`].
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    /// Creates a multi-turn [`TaskInput::Messages`].
    pub const fn messages(messages: Vec<Message>) -> Self {
        Self::Messages(messages)
    }
}

/// Complete, isolated task description dispatched via [`crate::AiDock::dispatch`].
#[derive(Clone)]
pub struct TaskDispatch {
    /// Logical task name used in logs and agent identifiers.
    pub name: String,
    /// Explicit system instruction for the task.
    pub instruction: String,
    /// Task input prompt or message history.
    pub input: TaskInput,
    /// Isolation policy (defaults to [`IsolationPolicy::Isolated`]).
    pub isolation: IsolationPolicy,
    /// Task-scoped MCP servers.
    pub mcp_servers: Vec<McpServerSpec>,
    /// Task-scoped in-process Rust tools.
    pub in_process_tools: Vec<InProcessTool>,
    /// Task-scoped agent skills.
    pub skills: Vec<SkillSpec>,
    /// Skill injection mode.
    pub skill_mode: SkillInjectionMode,
    /// Task-scoped subagents.
    pub subagents: Vec<SubagentSpec>,
    /// Permission policy applied to tool calls.
    pub permissions: PermissionPolicy,
    /// Session lifetime policy.
    pub session_mode: SessionMode,
    /// Policy for handling runtime-unsupported capabilities.
    pub capability_policy: CapabilityPolicy,
    /// Optional working directory override.
    pub working_dir: Option<PathBuf>,
    /// Overall task execution timeout (defaults to 180s).
    pub timeout: Duration,
    /// Maximum agent reasoning/tool-use iterations (defaults to 8).
    pub max_iterations: u32,
    /// Optional maximum output tokens requested from the model.
    pub max_output_tokens: Option<u32>,
    /// Optional cooperative cancellation token.
    pub cancel: Option<CancelToken>,
    /// Optional streaming event callback.
    pub on_event: Option<Arc<dyn Fn(AiEvent) + Send + Sync>>,
}

impl fmt::Debug for TaskDispatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskDispatch")
            .field("name", &self.name)
            .field("instruction_len", &self.instruction.len())
            .field("input", &self.input)
            .field("isolation", &self.isolation)
            .field("mcp_servers", &self.mcp_servers)
            .field("in_process_tools", &self.in_process_tools)
            .field("skills_count", &self.skills.len())
            .field("skill_mode", &self.skill_mode)
            .field("subagents_count", &self.subagents.len())
            .field("permissions", &self.permissions)
            .field("session_mode", &self.session_mode)
            .field("capability_policy", &self.capability_policy)
            .field("working_dir", &self.working_dir)
            .field("timeout", &self.timeout)
            .field("max_iterations", &self.max_iterations)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("cancel", &self.cancel)
            .field("on_event", &self.on_event.as_ref().map(|_| "<callback>"))
            .finish()
    }
}

impl TaskDispatch {
    /// Creates a new isolated task dispatch with 180s timeout and 8 iterations.
    pub fn new(
        name: impl Into<String>,
        instruction: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            instruction: instruction.into(),
            input: TaskInput::default(),
            isolation: IsolationPolicy::Isolated,
            mcp_servers: Vec::new(),
            in_process_tools: Vec::new(),
            skills: Vec::new(),
            skill_mode: SkillInjectionMode::ProgressiveDisclosure,
            subagents: Vec::new(),
            permissions: PermissionPolicy::DenyAll,
            session_mode: SessionMode::OneShot,
            capability_policy: CapabilityPolicy::BestEffort,
            working_dir: None,
            timeout: Duration::from_mins(3),
            max_iterations: 8,
            max_output_tokens: None,
            cancel: None,
            on_event: None,
        }
    }

    /// Sets the task input payload.
    #[must_use]
    pub fn with_input(mut self, input: TaskInput) -> Self {
        self.input = input;
        self
    }

    /// Sets the task isolation policy.
    #[must_use]
    pub const fn with_isolation(mut self, isolation: IsolationPolicy) -> Self {
        self.isolation = isolation;
        self
    }

    /// Appends an MCP server to this task.
    #[must_use]
    pub fn with_mcp_server(mut self, server: McpServerSpec) -> Self {
        self.mcp_servers.push(server);
        self
    }

    /// Appends an in-process Rust tool to this task.
    #[must_use]
    pub fn with_in_process_tool(
        mut self,
        tool: impl Into<InProcessTool>,
    ) -> Self {
        self.in_process_tools.push(tool.into());
        self
    }

    /// Appends a skill to this task.
    #[must_use]
    pub fn with_skill(mut self, skill: SkillSpec) -> Self {
        self.skills.push(skill);
        self
    }

    /// Sets the skill injection mode.
    #[must_use]
    pub const fn with_skill_mode(mut self, mode: SkillInjectionMode) -> Self {
        self.skill_mode = mode;
        self
    }

    /// Appends a subagent specification to this task.
    #[must_use]
    pub fn with_subagent(mut self, subagent: SubagentSpec) -> Self {
        self.subagents.push(subagent);
        self
    }

    /// Sets the permission policy for tool execution.
    #[must_use]
    pub fn with_permissions(mut self, permissions: PermissionPolicy) -> Self {
        self.permissions = permissions;
        self
    }

    /// Sets the session lifetime mode.
    #[must_use]
    pub fn with_session_mode(mut self, mode: SessionMode) -> Self {
        self.session_mode = mode;
        self
    }

    /// Sets the capability degradation policy.
    #[must_use]
    pub const fn with_capability_policy(
        mut self,
        policy: CapabilityPolicy,
    ) -> Self {
        self.capability_policy = policy;
        self
    }

    /// Sets the working directory for local runtimes and tools.
    #[must_use]
    pub fn with_working_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(dir.into());
        self
    }

    /// Sets the overall task execution timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the maximum number of agent iterations.
    #[must_use]
    pub const fn with_max_iterations(mut self, max_iterations: u32) -> Self {
        self.max_iterations = max_iterations;
        self
    }

    /// Sets the maximum output tokens requested from the model.
    #[must_use]
    pub const fn with_max_output_tokens(
        mut self,
        max_output_tokens: u32,
    ) -> Self {
        self.max_output_tokens = Some(max_output_tokens);
        self
    }

    /// Attaches a cooperative cancellation token.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Attaches a streaming event listener.
    #[must_use]
    pub fn with_on_event<F>(mut self, f: F) -> Self
    where
        F: Fn(AiEvent) + Send + Sync + 'static,
    {
        self.on_event = Some(Arc::new(f));
        self
    }
}

/// High-level lifecycle stage emitted during [`AiEvent::Stage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiStage {
    /// Task queued before connection/execution begins.
    Queued,
    /// Connecting to remote endpoint or spawning local runtime process.
    Connecting,
    /// Model is emitting reasoning tokens.
    Thinking,
    /// Model is generating answer tokens.
    Generating,
    /// Runtime is executing a tool call.
    ToolRunning,
    /// Execution finished.
    Completed,
}

/// Execution status of a tool invocation in [`AiEvent::ToolCall`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolCallStatus {
    /// Tool execution started.
    Started,
    /// Tool execution succeeded.
    Completed,
    /// Tool execution failed with an error summary.
    Failed(String),
}

/// Unified streaming event emitted by all three runtimes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiEvent {
    /// Lifecycle stage transition.
    Stage(AiStage),
    /// Incremental reasoning/thinking text.
    ThinkingDelta(String),
    /// Incremental assistant answer text.
    TextDelta(String),
    /// Tool execution lifecycle notification.
    ToolCall {
        /// Invoked tool name.
        name: String,
        /// Current tool execution status.
        status: ToolCallStatus,
    },
}

/// Token usage metrics reported by an LLM runtime.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct TokenUsage {
    /// Prompt / input tokens consumed.
    pub prompt_tokens: u64,
    /// Completion / output tokens generated.
    pub completion_tokens: u64,
    /// Total tokens consumed (`prompt_tokens + completion_tokens` when
    /// upstream omits an explicit total).
    pub total_tokens: u64,
    /// Cached input tokens read from prompt cache, when reported.
    pub cache_read_tokens: Option<u64>,
    /// Tokens written into prompt cache, when reported.
    pub cache_creation_tokens: Option<u64>,
    /// Reasoning / thinking tokens billed as output, when reported.
    pub thinking_tokens: Option<u64>,
}

/// Final output returned from [`crate::AiDock::dispatch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskResult {
    /// Final trimmed answer text.
    pub text: String,
    /// Extracted thinking/reasoning text, if present.
    pub reasoning: Option<String>,
    /// Model or runtime label that served the request.
    pub model: String,
    /// Total tool calls observed during execution.
    pub tool_calls_made: usize,
    /// Capability degradation warnings collected under
    /// [`CapabilityPolicy::BestEffort`].
    pub warnings: Vec<String>,
    /// Session identifier when persistent or session-tracked.
    pub session_id: Option<String>,
    /// Canonical termination reason from the underlying model when available
    /// (`"stop"`, `"max_tokens"`, `"safety"`, `"recitation"`, or `"other"`).
    pub finish_reason: Option<String>,
    /// Aggregated token usage across all LLM turns, when available.
    pub usage: Option<TokenUsage>,
    /// End-to-end dispatch latency in milliseconds.
    pub latency_ms: u64,
}

/// Options controlling connection probes, model discovery, and ACP auth RPCs.
#[derive(Clone, Debug, Default)]
pub struct ProbeOptions {
    /// Optional timeout override for the probe or authentication operation.
    pub timeout: Option<Duration>,
    /// Optional cooperative cancellation token.
    pub cancel: Option<CancelToken>,
}

impl ProbeOptions {
    /// Sets the timeout override.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Attaches a cooperative cancellation token.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// Agent-handled authentication method advertised during ACP `initialize`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpAuthMethod {
    /// Method identifier passed to `authenticate`.
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Optional description of the authentication flow.
    pub description: Option<String>,
}

/// Authentication status returned by [`crate::AiDock::probe_acp_auth`] and
/// [`crate::AiDock::authenticate_acp`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpAuthStatus {
    /// Whether the ACP `initialize` handshake succeeded.
    pub handshake_ok: bool,
    /// Whether creating a session succeeded without authentication errors.
    pub authenticated: bool,
    /// Agent display name reported during `initialize`.
    pub agent_name: String,
    /// Agent version reported during `initialize`, if available.
    pub agent_version: Option<String>,
    /// Negotiated ACP protocol version string.
    pub protocol_version: String,
    /// Resolved executable path.
    pub endpoint: String,
    /// Agent-supported interactive authentication methods (excluding terminal).
    pub auth_methods: Vec<AcpAuthMethod>,
    /// Optional diagnostic detail when unauthenticated or partially initialized.
    pub detail: Option<String>,
}

/// Outcome of [`crate::AiDock::test_connection`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionResult {
    /// Whether the connection check succeeded.
    pub ok: bool,
    /// Human-readable status summary.
    pub summary: String,
    /// Probed endpoint URL or executable path.
    pub endpoint: String,
    /// Number of discovered models if available.
    pub model_count: Option<usize>,
    /// Reported tool/agent version if available.
    pub version: Option<String>,
}

/// Single model entry returned by [`crate::AiDock::discover_models`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredModel {
    /// Canonical model identifier passed to requests.
    pub id: String,
    /// Human-readable label.
    pub label: String,
    /// Optional provider namespace (e.g. `"openai"`, `"anthropic"`).
    pub provider: Option<String>,
}

/// Outcome of [`crate::AiDock::discover_models`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelDiscoveryResult {
    /// Discovered models.
    pub models: Vec<DiscoveredModel>,
    /// Optional explanatory note (for example when runtime discovery is N/A).
    pub note: Option<String>,
}

/// Speed probe outcome for a single model during [`crate::AiDock::benchmark_models`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSpeedResult {
    /// Model identifier that was probed.
    pub model: String,
    /// Whether the probe succeeded.
    pub ok: bool,
    /// Total round-trip elapsed time in milliseconds.
    pub elapsed_ms: u64,
    /// Time to first token in milliseconds, when streaming was measured.
    pub ttft_ms: Option<u64>,
    /// Whether the probe stopped due to token/time budget exhaustion.
    pub budget_exhausted: bool,
    /// Diagnostic detail or error summary.
    pub detail: String,
}

fn parse_skill_markdown(
    raw: &str,
    path: &Path,
) -> Result<(String, String, Vec<String>, String), AiError> {
    let normalized = raw.replace("\r\n", "\n");
    let rest = normalized.strip_prefix("---\n").ok_or_else(|| {
        AiError::InvalidConfig(format!(
            "`{}` is missing YAML frontmatter `---`",
            path.display()
        ))
    })?;
    let Some(end_idx) = rest.find("\n---") else {
        return Err(AiError::InvalidConfig(format!(
            "`{}` has unclosed YAML frontmatter",
            path.display()
        )));
    };
    let frontmatter = &rest[..end_idx];
    let after_close = &rest[end_idx + "\n---".len()..];
    let body = after_close.trim_start_matches(['\n', '\r']).to_owned();

    let mut name = String::new();
    let mut description = String::new();
    let mut allowed_tools = Vec::new();
    let mut in_allowed_list = false;

    for line in frontmatter.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if in_allowed_list && trimmed.starts_with("- ") {
            let item = strip_yaml_quotes(trimmed[2..].trim());
            if !item.is_empty() {
                allowed_tools.push(item.to_owned());
            }
            continue;
        }
        in_allowed_list = false;
        let Some((key, val)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "name" => strip_yaml_quotes(val).clone_into(&mut name),
            "description" => {
                strip_yaml_quotes(val).clone_into(&mut description);
            }
            "allowed-tools" => {
                if val.is_empty() {
                    in_allowed_list = true;
                } else {
                    let inner = val
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(val);
                    for part in inner.split(',') {
                        let item = strip_yaml_quotes(part.trim());
                        if !item.is_empty() {
                            allowed_tools.push(item.to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.chars().any(char::is_control)
    {
        return Err(AiError::InvalidConfig(format!(
            "invalid skill name `{name}` in `{}`",
            path.display()
        )));
    }
    if description.is_empty() {
        return Err(AiError::InvalidConfig(format!(
            "missing non-empty `description` in `{}`",
            path.display()
        )));
    }

    Ok((name, description, allowed_tools, body))
}

fn strip_yaml_quotes(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(s)
}

fn collect_skill_resources(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, String)>,
) -> Result<(), AiError> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_skill_resources(root, &path, out)?;
        } else if path.is_file() {
            let rel = path.strip_prefix(root).map_err(|err| {
                AiError::InvalidConfig(format!(
                    "failed to relativize skill resource `{}`: {err}",
                    path.display()
                ))
            })?;
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            let content = std::fs::read_to_string(&path).map_err(|err| {
                AiError::InvalidConfig(format!(
                    "skill resource `{}` must be valid UTF-8 text: {err}",
                    path.display()
                ))
            })?;
            out.push((rel_posix, content));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use tempfile::TempDir;

    use super::SkillSpec;
    use crate::error::AiError;

    #[test]
    fn skill_spec_from_dir_parses_frontmatter_and_resources() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("references")).unwrap();
        fs::create_dir_all(dir.path().join("scripts")).unwrap();
        fs::write(
            dir.path().join("SKILL.md"),
            "---\nname: code-audit\ndescription: \"Audit boundaries\"\n\
             allowed-tools: read_file, list_dir\n---\n\n# Audit\nBody\n",
        )
        .unwrap();
        fs::write(dir.path().join("references").join("guide.md"), "Guide")
            .unwrap();
        fs::write(dir.path().join("scripts").join("check.sh"), "echo ok")
            .unwrap();

        let spec = SkillSpec::from_dir(dir.path()).unwrap();
        assert_eq!(spec.name, "code-audit");
        assert_eq!(spec.description, "Audit boundaries");
        assert_eq!(spec.allowed_tools, vec!["read_file", "list_dir"]);
        assert_eq!(spec.body, "# Audit\nBody\n");
        assert_eq!(
            spec.resources,
            vec![
                ("references/guide.md".into(), "Guide".into()),
                ("scripts/check.sh".into(), "echo ok".into()),
            ]
        );
    }

    #[test]
    fn skill_spec_from_dir_rejects_missing_frontmatter_or_bad_name() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("SKILL.md"),
            "---\nname: ../escape\ndescription: Bad\n---\nBody\n",
        )
        .unwrap();
        assert!(matches!(
            SkillSpec::from_dir(dir.path()),
            Err(AiError::InvalidConfig(_))
        ));
    }

    #[test]
    fn mcp_server_spec_and_task_dispatch_debug_redact_secrets() {
        use super::{McpServerSpec, TaskDispatch};

        let stdio = McpServerSpec::stdio("srv", "/bin/mcp", ["--ro"])
            .with_env("API_TOKEN", "super-secret-env-token-999");
        let http = McpServerSpec::http("remote", "https://mcp.example.com")
            .with_header("Authorization", "Bearer top-secret-bearer-123")
            .with_header("x-api-key", "secret-x-api-456")
            .with_header("X-Public", "visible-val");
        let task = TaskDispatch::new("audit", "sys")
            .with_mcp_server(stdio.clone())
            .with_mcp_server(http.clone());

        let stdio_dbg = format!("{stdio:?}");
        let http_dbg = format!("{http:?}");
        let task_dbg = format!("{task:?}");

        for s in [&stdio_dbg, &task_dbg] {
            assert!(!s.contains("super-secret-env-token-999"), "leaked: {s}");
            assert!(s.contains("API_TOKEN"));
        }
        for s in [&http_dbg, &task_dbg] {
            assert!(!s.contains("top-secret-bearer-123"), "leaked: {s}");
            assert!(!s.contains("secret-x-api-456"), "leaked: {s}");
            assert!(s.contains("visible-val"));
        }
    }
}
