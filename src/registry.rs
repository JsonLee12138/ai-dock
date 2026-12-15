//! Declarative registry of API presets, CLI specs, and ACP agent specs.

use crate::acp::builtins::builtin_acp_specs;
use crate::api_preset::{ApiPreset, ApiProtocol};
use crate::cli::builtins::builtin_cli_specs;

/// How a CLI tool accepts its prompt in headless non-interactive mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliPromptMode {
    /// Prompt is passed after a flag, e.g. `-p "{prompt}"`.
    Flag(String),
    /// Prompt follows a subcommand positionally, e.g. `exec "{prompt}"`.
    SubcommandPositional(String),
    /// Prompt is passed as a bare positional argument.
    Positional,
    /// Prompt is piped over `stdin`.
    Stdin,
}

/// Output format produced by a headless CLI invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliOutputFormat {
    /// Raw stdout text.
    PlainText,
    /// JSON object where the final answer resides in one of the listed fields.
    JsonField(Vec<String>),
    /// Newline-delimited JSON event stream.
    StreamJson,
}

/// Strategy used by a CLI tool to enumerate available models.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliModelListKind {
    /// Tool does not expose a local model listing command.
    None,
    /// Invoke the CLI with the given subcommand/flag arguments.
    Subcommand {
        /// Arguments passed to the CLI executable.
        args: Vec<String>,
    },
    /// Invoke the CLI with `primary_args`, falling back to `fallback_args` if
    /// the primary invocation exits non-zero or produces no models.
    SubcommandWithFallback {
        /// Primary arguments tried first (e.g. `["--list-models", "--offline"]`).
        primary_args: Vec<String>,
        /// Fallback arguments used when primary fails or yields no models.
        fallback_args: Vec<String>,
    },
    /// Read `~/.codex/models_cache.json`.
    CodexModelsCache,
}

/// Declarative specification for a headless local CLI AI tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliSpec {
    /// Canonical specification identifier (e.g. `"claude"`, `"kimi"`).
    pub id: String,
    /// Alternative lookup aliases (e.g. `["workbuddy"]` for `codebuddy`).
    pub aliases: Vec<String>,
    /// Human-readable tool name.
    pub display_name: String,
    /// Candidate executable names probed in order.
    pub executables: Vec<String>,
    /// Prompt passing convention.
    pub prompt_mode: CliPromptMode,
    /// Flags added when [`crate::IsolationPolicy::Isolated`] is active.
    pub isolation_args: Vec<String>,
    /// Flags added when [`crate::PermissionPolicy::DenyAll`] or
    /// [`crate::PermissionPolicy::AllowReadOnly`] is active.
    pub read_only_args: Vec<String>,
    /// Optional flag for selecting a model (e.g. `"--model"` or `"-m"`).
    pub model_flag: Option<String>,
    /// Extra flags appended to request JSON output.
    pub json_args: Vec<String>,
    /// Expected stdout format.
    pub output_format: CliOutputFormat,
    /// Optional flag accepting a temporary MCP JSON config path.
    pub mcp_flag: Option<String>,
    /// Arguments passed to query the installed version.
    pub version_args: Vec<String>,
    /// Model discovery strategy.
    pub model_list: CliModelListKind,
    /// Optional user-facing installation guidance.
    pub install_hint: Option<String>,
    /// Whether this tool primarily targets the Chinese domestic ecosystem.
    pub is_domestic: bool,
    /// Default extra flags always appended when invoking this CLI.
    pub extra_args: Vec<String>,
}

impl CliSpec {
    /// Creates a new custom CLI specification using positional prompt mode.
    pub fn new(
        id: impl Into<String>,
        display_name: impl Into<String>,
        executable: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            aliases: Vec::new(),
            display_name: display_name.into(),
            executables: vec![executable.into()],
            prompt_mode: CliPromptMode::Positional,
            isolation_args: Vec::new(),
            read_only_args: Vec::new(),
            model_flag: None,
            json_args: Vec::new(),
            output_format: CliOutputFormat::PlainText,
            mcp_flag: None,
            version_args: vec!["--version".into()],
            model_list: CliModelListKind::None,
            install_hint: None,
            is_domestic: false,
            extra_args: Vec::new(),
        }
    }

    /// Registers an alias for this specification.
    #[must_use]
    pub fn with_alias(mut self, alias: impl Into<String>) -> Self {
        self.aliases.push(alias.into());
        self
    }

    /// Appends a fallback executable name.
    #[must_use]
    pub fn with_executable(mut self, exe: impl Into<String>) -> Self {
        self.executables.push(exe.into());
        self
    }

    /// Sets the headless prompt mode.
    #[must_use]
    pub fn with_prompt_mode(mut self, mode: CliPromptMode) -> Self {
        self.prompt_mode = mode;
        self
    }

    /// Sets arguments added under [`crate::IsolationPolicy::Isolated`].
    #[must_use]
    pub fn with_isolation_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.isolation_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Sets arguments added under read-only/deny permission policies.
    #[must_use]
    pub fn with_read_only_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.read_only_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the flag used to pass a model identifier.
    #[must_use]
    pub fn with_model_flag(mut self, flag: impl Into<String>) -> Self {
        self.model_flag = Some(flag.into());
        self
    }

    /// Sets arguments enabling structured JSON output.
    #[must_use]
    pub fn with_json_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.json_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the stdout parser mode.
    #[must_use]
    pub fn with_output_format(mut self, format: CliOutputFormat) -> Self {
        self.output_format = format;
        self
    }

    /// Sets the flag accepting a temporary MCP configuration file.
    #[must_use]
    pub fn with_mcp_flag(mut self, flag: impl Into<String>) -> Self {
        self.mcp_flag = Some(flag.into());
        self
    }

    /// Sets the arguments used for version probing.
    #[must_use]
    pub fn with_version_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.version_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the model discovery strategy.
    #[must_use]
    pub fn with_model_list(mut self, model_list: CliModelListKind) -> Self {
        self.model_list = model_list;
        self
    }

    /// Sets an installation hint shown when the CLI is not found.
    #[must_use]
    pub fn with_install_hint(mut self, hint: impl Into<String>) -> Self {
        self.install_hint = Some(hint.into());
        self
    }

    /// Marks whether this CLI is part of the domestic ecosystem.
    #[must_use]
    pub const fn with_domestic(mut self, is_domestic: bool) -> Self {
        self.is_domestic = is_domestic;
        self
    }

    /// Sets default extra arguments appended to every invocation.
    #[must_use]
    pub fn with_extra_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extra_args = args.into_iter().map(Into::into).collect();
        self
    }
}

/// How an ACP agent binary is packaged and launched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcpLaunchKind {
    /// Tool ships native ACP support directly in its CLI binary.
    Native,
    /// Official vendor ACP adapter wrapping an underlying CLI binary.
    OfficialAdapter {
        /// Base CLI executable names used to detect `NeedsAdapter`.
        base_clis: Vec<String>,
        /// Optional `npx` fallback command hint.
        fallback_npx: Option<String>,
    },
    /// Community-maintained ACP adapter wrapping an underlying CLI binary.
    CommunityAdapter {
        /// Base CLI executable names used to detect `NeedsAdapter`.
        base_clis: Vec<String>,
        /// Optional `npx` fallback command hint.
        fallback_npx: Option<String>,
    },
    /// User-defined custom ACP binary.
    UserSpec,
}

/// Declarative specification for an ACP JSON-RPC stdio agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcpSpec {
    /// Canonical specification identifier.
    pub id: String,
    /// Alternative lookup aliases.
    pub aliases: Vec<String>,
    /// Human-readable agent name.
    pub display_name: String,
    /// Candidate ACP executable names probed in order.
    pub executables: Vec<String>,
    /// Default launch arguments (e.g. `["--acp"]`).
    pub default_args: Vec<String>,
    /// Fallback arguments retried when older CLIs reject `default_args`.
    pub fallback_args: Vec<String>,
    /// Packaging and adapter classification.
    pub launch_kind: AcpLaunchKind,
    /// Arguments passed to query the installed version.
    pub version_args: Vec<String>,
    /// Optional user-facing installation guidance.
    pub install_hint: Option<String>,
    /// Whether this agent primarily targets the Chinese domestic ecosystem.
    pub is_domestic: bool,
}

impl AcpSpec {
    /// Creates a new user-defined ACP specification.
    pub fn new(
        id: impl Into<String>,
        display_name: impl Into<String>,
        executable: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            aliases: Vec::new(),
            display_name: display_name.into(),
            executables: vec![executable.into()],
            default_args: Vec::new(),
            fallback_args: Vec::new(),
            launch_kind: AcpLaunchKind::UserSpec,
            version_args: vec!["--version".into()],
            install_hint: None,
            is_domestic: false,
        }
    }

    /// Registers an alias for this ACP specification.
    #[must_use]
    pub fn with_alias(mut self, alias: impl Into<String>) -> Self {
        self.aliases.push(alias.into());
        self
    }

    /// Appends a fallback executable name.
    #[must_use]
    pub fn with_executable(mut self, exe: impl Into<String>) -> Self {
        self.executables.push(exe.into());
        self
    }

    /// Sets default launch arguments.
    #[must_use]
    pub fn with_default_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.default_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Sets fallback launch arguments for older CLIs.
    #[must_use]
    pub fn with_fallback_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.fallback_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the ACP launch classification.
    #[must_use]
    pub fn with_launch_kind(mut self, launch_kind: AcpLaunchKind) -> Self {
        self.launch_kind = launch_kind;
        self
    }

    /// Sets version probing arguments.
    #[must_use]
    pub fn with_version_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.version_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Sets an installation hint shown when the agent is missing.
    #[must_use]
    pub fn with_install_hint(mut self, hint: impl Into<String>) -> Self {
        self.install_hint = Some(hint.into());
        self
    }

    /// Marks whether this agent targets the domestic ecosystem.
    #[must_use]
    pub const fn with_domestic(mut self, is_domestic: bool) -> Self {
        self.is_domestic = is_domestic;
        self
    }
}

/// Immutable registry of API presets, CLI specs, and ACP specs.
#[derive(Clone, Debug)]
pub struct AiRegistry {
    api_presets: Vec<ApiPreset>,
    cli_specs: Vec<CliSpec>,
    acp_specs: Vec<AcpSpec>,
}

impl AiRegistry {
    /// Starts a builder pre-populated with all built-in protocols, CLIs, and
    /// ACP agents.
    pub fn with_builtins() -> AiRegistryBuilder {
        let mut builder = Self::empty();
        for preset in builtin_api_presets() {
            builder = builder.register_api_preset(preset);
        }
        for spec in builtin_cli_specs() {
            builder = builder.register_cli_spec(spec);
        }
        for spec in builtin_acp_specs() {
            builder = builder.register_acp_spec(spec);
        }
        builder
    }

    /// Starts an empty registry builder with no built-ins.
    pub fn empty() -> AiRegistryBuilder {
        AiRegistryBuilder::default()
    }

    /// Looks up an [`ApiPreset`] by identifier (exact, then case-insensitive).
    pub fn api_preset(&self, id: &str) -> Option<&ApiPreset> {
        let key = id.trim();
        self.api_presets
            .iter()
            .find(|p| p.meta().id == key)
            .or_else(|| {
                self.api_presets
                    .iter()
                    .find(|p| p.meta().id.eq_ignore_ascii_case(key))
            })
    }

    /// Looks up a [`CliSpec`] by canonical `id` or alias.
    pub fn cli_spec(&self, id: &str) -> Option<&CliSpec> {
        let key = id.trim();
        self.cli_specs
            .iter()
            .find(|s| s.id == key || s.aliases.iter().any(|a| a == key))
            .or_else(|| {
                self.cli_specs.iter().find(|s| {
                    s.id.eq_ignore_ascii_case(key)
                        || s.aliases.iter().any(|a| a.eq_ignore_ascii_case(key))
                })
            })
    }

    /// Looks up an [`AcpSpec`] by canonical `id` or alias.
    pub fn acp_spec(&self, id: &str) -> Option<&AcpSpec> {
        let key = id.trim();
        self.acp_specs
            .iter()
            .find(|s| s.id == key || s.aliases.iter().any(|a| a == key))
            .or_else(|| {
                self.acp_specs.iter().find(|s| {
                    s.id.eq_ignore_ascii_case(key)
                        || s.aliases.iter().any(|a| a.eq_ignore_ascii_case(key))
                })
            })
    }

    /// Returns all registered [`ApiPreset`] entries.
    pub fn api_presets(&self) -> &[ApiPreset] {
        &self.api_presets
    }

    /// Returns all registered [`CliSpec`] entries.
    pub fn cli_specs(&self) -> &[CliSpec] {
        &self.cli_specs
    }

    /// Returns all registered [`AcpSpec`] entries.
    pub fn acp_specs(&self) -> &[AcpSpec] {
        &self.acp_specs
    }
}

/// Fluent builder for [`AiRegistry`].
#[derive(Clone, Debug, Default)]
pub struct AiRegistryBuilder {
    api_presets: Vec<ApiPreset>,
    cli_specs: Vec<CliSpec>,
    acp_specs: Vec<AcpSpec>,
}

impl AiRegistryBuilder {
    /// Appends common domestic and international model provider presets
    /// (`deepseek`, `moonshot`, `qwen`, `zhipu`, `minimax`, `bytedance`,
    /// `baidu`, `openrouter`, `ollama`, `xai`, `groq`).
    #[must_use]
    pub fn with_common_api_presets(mut self) -> Self {
        for preset in common_api_presets() {
            self = self.register_api_preset(preset);
        }
        self
    }

    /// Registers or replaces an [`ApiPreset`] by `id`.
    #[must_use]
    pub fn register_api_preset(mut self, preset: ApiPreset) -> Self {
        if let Some(slot) = self
            .api_presets
            .iter_mut()
            .find(|p| p.meta().id == preset.meta().id)
        {
            *slot = preset;
        } else {
            self.api_presets.push(preset);
        }
        self
    }

    /// Registers or replaces a [`CliSpec`] by `id`.
    #[must_use]
    pub fn register_cli_spec(mut self, spec: CliSpec) -> Self {
        if let Some(slot) = self.cli_specs.iter_mut().find(|s| s.id == spec.id)
        {
            *slot = spec;
        } else {
            self.cli_specs.push(spec);
        }
        self
    }

    /// Registers or replaces an [`AcpSpec`] by `id`.
    #[must_use]
    pub fn register_acp_spec(mut self, spec: AcpSpec) -> Self {
        if let Some(slot) = self.acp_specs.iter_mut().find(|s| s.id == spec.id)
        {
            *slot = spec;
        } else {
            self.acp_specs.push(spec);
        }
        self
    }

    /// Finalizes the immutable [`AiRegistry`].
    pub fn build(self) -> AiRegistry {
        AiRegistry {
            api_presets: self.api_presets,
            cli_specs: self.cli_specs,
            acp_specs: self.acp_specs,
        }
    }
}

fn builtin_api_presets() -> Vec<ApiPreset> {
    vec![
        ApiPreset::new("openai", "OpenAI", ApiProtocol::OpenAi)
            .with_base_url("https://api.openai.com/v1")
            .with_env_api_key("OPENAI_API_KEY"),
        ApiPreset::new("anthropic", "Anthropic", ApiProtocol::Anthropic)
            .with_base_url("https://api.anthropic.com")
            .with_env_api_key("ANTHROPIC_API_KEY"),
        ApiPreset::new("gemini", "Google Gemini", ApiProtocol::Gemini)
            .with_base_url("https://generativelanguage.googleapis.com")
            .with_env_api_key("GEMINI_API_KEY"),
        ApiPreset::new("custom", "Custom API", ApiProtocol::OpenAi)
            .with_requires_api_key(false),
    ]
}

fn common_api_presets() -> Vec<ApiPreset> {
    vec![
        ApiPreset::new("deepseek", "DeepSeek", ApiProtocol::OpenAi)
            .with_base_url("https://api.deepseek.com/v1")
            .with_default_model("deepseek-chat")
            .with_env_api_key("DEEPSEEK_API_KEY"),
        ApiPreset::new("moonshot", "Moonshot AI (Kimi)", ApiProtocol::OpenAi)
            .with_base_url("https://api.moonshot.cn/v1")
            .with_default_model("kimi-k2-0905-preview")
            .with_env_api_key("MOONSHOT_API_KEY"),
        ApiPreset::new("qwen", "Qwen (Alibaba DashScope)", ApiProtocol::OpenAi)
            .with_base_url("https://dashscope.aliyuncs.com/compatible-mode/v1")
            .with_default_model("qwen-plus")
            .with_env_api_key("DASHSCOPE_API_KEY"),
        ApiPreset::new("zhipu", "Zhipu AI (GLM)", ApiProtocol::OpenAi)
            .with_base_url("https://open.bigmodel.cn/api/paas/v4")
            .with_default_model("glm-4-plus")
            .with_env_api_key("ZHIPU_API_KEY"),
        ApiPreset::new("minimax", "MiniMax", ApiProtocol::OpenAi)
            .with_base_url("https://api.minimax.chat/v1")
            .with_default_model("MiniMax-Text-01")
            .with_env_api_key("MINIMAX_API_KEY"),
        ApiPreset::new(
            "bytedance",
            "ByteDance Doubao (Volcengine Ark)",
            ApiProtocol::OpenAi,
        )
        .with_base_url("https://ark.cn-beijing.volces.com/api/v3")
        .with_env_api_key("ARK_API_KEY"),
        ApiPreset::new("baidu", "Baidu Qianfan", ApiProtocol::OpenAi)
            .with_base_url("https://qianfan.baidubce.com/v2")
            .with_env_api_key("QIANFAN_API_KEY"),
        ApiPreset::new("openrouter", "OpenRouter", ApiProtocol::OpenAi)
            .with_base_url("https://openrouter.ai/api/v1")
            .with_env_api_key("OPENROUTER_API_KEY"),
        ApiPreset::new("ollama", "Ollama (Local)", ApiProtocol::OpenAi)
            .with_base_url("http://127.0.0.1:11434/v1")
            .with_requires_api_key(false),
        ApiPreset::new("xai", "xAI (Grok)", ApiProtocol::OpenAi)
            .with_base_url("https://api.x.ai/v1")
            .with_default_model("grok-3")
            .with_env_api_key("XAI_API_KEY"),
        ApiPreset::new("groq", "Groq", ApiProtocol::OpenAi)
            .with_base_url("https://api.groq.com/openai/v1")
            .with_default_model("llama-3.3-70b-versatile")
            .with_env_api_key("GROQ_API_KEY"),
    ]
}
