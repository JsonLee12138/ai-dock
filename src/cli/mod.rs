//! Headless local CLI runtime and built-in tool specifications.

pub mod builtins;
#[cfg(feature = "cli")]
mod parsers;

#[cfg(feature = "cli")]
use std::fmt::Write as _;
#[cfg(feature = "cli")]
use std::fs::{self, OpenOptions};
#[cfg(feature = "cli")]
use std::io::Write as _;
#[cfg(feature = "cli")]
use std::path::{Path, PathBuf};
#[cfg(feature = "cli")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "cli")]
use std::time::{Duration, Instant};

#[cfg(feature = "cli")]
use serde_json::{Map, Value};

#[cfg(feature = "cli")]
use crate::cancel::CancelToken;
#[cfg(feature = "cli")]
use crate::error::AiError;
#[cfg(feature = "cli")]
use crate::process::{
    CommandOutput, CommandRequest, CommandRunner, ProcessEnv,
    SystemCommandRunner, is_executable_file,
};
#[cfg(feature = "cli")]
use crate::registry::{AiRegistry, CliModelListKind, CliPromptMode, CliSpec};
#[cfg(feature = "cli")]
use crate::text::first_line_snippet;
#[cfg(feature = "cli")]
use crate::types::{
    AiEvent, AiStage, CapabilityPolicy, ConnectionResult, DiscoveredModel,
    IsolationPolicy, McpServerSpec, ModelDiscoveryResult, ModelSpeedResult,
    PermissionPolicy, ProbeOptions, ProviderProfile, SessionMode,
    SkillInjectionMode, TaskDispatch, TaskInput, TaskResult,
};

#[cfg(feature = "cli")]
static TEMP_MCP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Pure-`std` headless CLI runtime executing local CLI tools via
/// [`SystemCommandRunner`].
#[cfg(feature = "cli")]
#[derive(Clone, Debug, Default)]
pub(crate) struct CliRuntime;

#[cfg(feature = "cli")]
impl CliRuntime {
    pub(crate) const fn new() -> Self {
        Self
    }

    #[expect(
        clippy::unused_self,
        reason = "uniform runtime method signature across Cli/Acp/Adk"
    )]
    pub(crate) fn test_connection(
        &self,
        registry: &AiRegistry,
        profile: &ProviderProfile,
        opts: &ProbeOptions,
    ) -> Result<ConnectionResult, AiError> {
        let env_ctx = env_context_for_profile(profile);
        test_connection_with(
            registry,
            profile,
            opts,
            &SystemCommandRunner,
            &env_ctx,
        )
    }

    #[expect(
        clippy::unused_self,
        reason = "uniform runtime method signature across Cli/Acp/Adk"
    )]
    pub(crate) fn discover_models(
        &self,
        registry: &AiRegistry,
        profile: &ProviderProfile,
        opts: &ProbeOptions,
    ) -> Result<ModelDiscoveryResult, AiError> {
        let env_ctx = env_context_for_profile(profile);
        let codex_dir = std::env::home_dir().map(|h| h.join(".codex"));
        discover_models_with(
            registry,
            profile,
            opts,
            &SystemCommandRunner,
            &env_ctx,
            codex_dir.as_deref(),
        )
    }

    #[expect(
        clippy::unused_self,
        reason = "uniform runtime method signature across Cli/Acp/Adk"
    )]
    pub(crate) fn probe_model(
        &self,
        registry: &AiRegistry,
        profile: &ProviderProfile,
        model: &str,
        cancel: Option<&CancelToken>,
    ) -> ModelSpeedResult {
        let env_ctx = env_context_for_profile(profile);
        probe_model_with(
            registry,
            profile,
            model,
            cancel,
            &SystemCommandRunner,
            &env_ctx,
        )
    }

    #[expect(
        clippy::unused_self,
        reason = "uniform runtime method signature across Cli/Acp/Adk"
    )]
    pub(crate) fn dispatch(
        &self,
        registry: &AiRegistry,
        profile: &ProviderProfile,
        task: &TaskDispatch,
    ) -> Result<TaskResult, AiError> {
        let env_ctx = env_context_for_profile(profile);
        dispatch_with(registry, profile, task, &SystemCommandRunner, &env_ctx)
    }
}

#[cfg(feature = "cli")]
fn env_context_for_profile(profile: &ProviderProfile) -> ProcessEnv {
    let mut env_ctx = ProcessEnv::current();
    if let ProviderProfile::Cli { env, .. } = profile {
        let mut extra = Vec::new();
        for (k, v) in env {
            if k == "PATH" || (cfg!(windows) && k.eq_ignore_ascii_case("PATH"))
            {
                for dir in std::env::split_paths(v) {
                    if !dir.as_os_str().is_empty() && !extra.contains(&dir) {
                        extra.push(dir);
                    }
                }
            }
        }
        if !extra.is_empty() {
            env_ctx.extra_dirs.extend(extra);
        }
    }
    env_ctx
}

#[cfg(feature = "cli")]
fn validate_cli_token(label: &str, value: &str) -> Result<(), AiError> {
    if value.chars().any(char::is_control) {
        return Err(AiError::InvalidConfig(format!(
            "CLI `{label}` must not contain control characters or newlines"
        )));
    }
    Ok(())
}

#[cfg(feature = "cli")]
struct CliProfileRef<'a> {
    spec_id: &'a str,
    command_override: Option<&'a str>,
    working_dir: Option<&'a PathBuf>,
    env: &'a [(String, String)],
}

#[cfg(feature = "cli")]
fn extract_cli_profile(
    profile: &ProviderProfile,
) -> Result<CliProfileRef<'_>, AiError> {
    match profile {
        ProviderProfile::Cli {
            spec_id,
            command_override,
            working_dir,
            env,
            ..
        } => Ok(CliProfileRef {
            spec_id,
            command_override: command_override.as_deref(),
            working_dir: working_dir.as_ref(),
            env,
        }),
        _ => Err(AiError::InvalidConfig(
            "CliRuntime requires ProviderProfile::Cli".into(),
        )),
    }
}

#[cfg(feature = "cli")]
fn test_connection_with(
    registry: &AiRegistry,
    profile: &ProviderProfile,
    opts: &ProbeOptions,
    runner: &dyn CommandRunner,
    env_ctx: &ProcessEnv,
) -> Result<ConnectionResult, AiError> {
    if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Err(AiError::Cancelled);
    }
    let p = extract_cli_profile(profile)?;
    if let Some(cmd) = p.command_override {
        validate_cli_token("command_override", cmd)?;
    }

    let spec = resolve_cli_spec(registry, p.spec_id)?;
    let program = resolve_cli_program(spec, p.command_override, env_ctx)?;
    let endpoint = program.to_string_lossy().into_owned();

    if spec.version_args.is_empty() {
        if !is_executable_file(&program) {
            return Err(AiError::Process(format!(
                "CLI `{}` target `{endpoint}` is not an executable file",
                spec.id
            )));
        }
        return Ok(ConnectionResult {
            ok: true,
            summary: format!("CLI `{}` ready at {endpoint}", spec.id),
            endpoint,
            model_count: None,
            version: None,
        });
    }

    let out = runner.run(CommandRequest {
        program: program.clone(),
        args: spec.version_args.clone(),
        envs: p.env.to_vec(),
        cwd: p.working_dir.cloned(),
        stdin_data: None,
        timeout: opts.timeout.unwrap_or(Duration::from_secs(10)),
        cancel: opts.cancel.clone(),
        env_context: Some(env_ctx.clone()),
        max_output_bytes: None,
    })?;

    if out.status_code != 0 {
        if spec.id == "custom" && is_executable_file(&program) {
            return Ok(ConnectionResult {
                ok: true,
                summary: format!("CLI `{}` ready at {endpoint}", spec.id),
                endpoint,
                model_count: None,
                version: None,
            });
        }
        return Err(process_exit_error(&program, &out));
    }

    let ver = first_line_snippet(&out.stdout, 120);
    let ver = if ver.is_empty() {
        first_line_snippet(&out.stderr, 120)
    } else {
        ver
    };
    let version = (!ver.is_empty()).then_some(ver);
    let summary = match &version {
        Some(v) => format!("CLI `{}` ready at {endpoint}: {v}", spec.id),
        None => format!("CLI `{}` ready at {endpoint}", spec.id),
    };

    Ok(ConnectionResult {
        ok: true,
        summary,
        endpoint,
        model_count: None,
        version,
    })
}

#[cfg(feature = "cli")]
fn parse_models_for_spec(spec_id: &str, stdout: &str) -> Vec<DiscoveredModel> {
    match spec_id {
        "agy" => parsers::parse_agy_models(stdout),
        "pi" => parsers::parse_pi_models(stdout),
        "opencode" => parsers::parse_opencode_models(stdout),
        _ => parsers::parse_generic_models(stdout),
    }
}

#[cfg(feature = "cli")]
fn discover_models_with(
    registry: &AiRegistry,
    profile: &ProviderProfile,
    opts: &ProbeOptions,
    runner: &dyn CommandRunner,
    env_ctx: &ProcessEnv,
    codex_dir: Option<&Path>,
) -> Result<ModelDiscoveryResult, AiError> {
    if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Err(AiError::Cancelled);
    }
    let p = extract_cli_profile(profile)?;
    if let Some(cmd) = p.command_override {
        validate_cli_token("command_override", cmd)?;
    }

    let spec = resolve_cli_spec(registry, p.spec_id)?;

    match &spec.model_list {
        CliModelListKind::CodexModelsCache => {
            let models =
                codex_dir.map_or_default(parsers::discover_codex_models_in_dir);
            let note = if models.is_empty() {
                Some(
                    "No models found in ~/.codex/config.toml or \
                         models_cache.json."
                        .into(),
                )
            } else {
                Some("Loaded from ~/.codex config & cache.".into())
            };
            Ok(ModelDiscoveryResult { models, note })
        }
        CliModelListKind::Subcommand { args } => {
            let program =
                resolve_cli_program(spec, p.command_override, env_ctx)?;
            let timeout = opts.timeout.unwrap_or(Duration::from_secs(15));
            let out = runner.run(CommandRequest {
                program: program.clone(),
                args: args.clone(),
                envs: p.env.to_vec(),
                cwd: p.working_dir.cloned(),
                stdin_data: None,
                timeout,
                cancel: opts.cancel.clone(),
                env_context: Some(env_ctx.clone()),
                max_output_bytes: None,
            })?;
            if out.status_code != 0 {
                return Err(process_exit_error(&program, &out));
            }

            let models = parse_models_for_spec(&spec.id, &out.stdout);
            let note = models.is_empty().then(|| {
                format!(
                    "No models parsed from `{} {}`.",
                    spec.id,
                    args.join(" ")
                )
            });
            Ok(ModelDiscoveryResult { models, note })
        }
        CliModelListKind::SubcommandWithFallback {
            primary_args,
            fallback_args,
        } => {
            let program =
                resolve_cli_program(spec, p.command_override, env_ctx)?;
            let timeout = opts.timeout.unwrap_or(Duration::from_secs(15));
            let primary_out = runner.run(CommandRequest {
                program: program.clone(),
                args: primary_args.clone(),
                envs: p.env.to_vec(),
                cwd: p.working_dir.cloned(),
                stdin_data: None,
                timeout,
                cancel: opts.cancel.clone(),
                env_context: Some(env_ctx.clone()),
                max_output_bytes: None,
            })?;

            if primary_out.status_code == 0 {
                let primary_models =
                    parse_models_for_spec(&spec.id, &primary_out.stdout);
                if !primary_models.is_empty() {
                    return Ok(ModelDiscoveryResult {
                        models: primary_models,
                        note: None,
                    });
                }
            }

            if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                return Err(AiError::Cancelled);
            }

            let fallback_out = runner.run(CommandRequest {
                program: program.clone(),
                args: fallback_args.clone(),
                envs: p.env.to_vec(),
                cwd: p.working_dir.cloned(),
                stdin_data: None,
                timeout,
                cancel: opts.cancel.clone(),
                env_context: Some(env_ctx.clone()),
                max_output_bytes: None,
            })?;
            if fallback_out.status_code != 0 {
                return Err(process_exit_error(&program, &fallback_out));
            }

            let models = parse_models_for_spec(&spec.id, &fallback_out.stdout);
            let note = models.is_empty().then(|| {
                format!(
                    "No models parsed from `{} {}`.",
                    spec.id,
                    fallback_args.join(" ")
                )
            });
            Ok(ModelDiscoveryResult { models, note })
        }
        CliModelListKind::None => Ok(ModelDiscoveryResult {
            models: Vec::new(),
            note: Some(format!(
                "CLI `{}` does not provide a non-interactive model list \
                     command.",
                spec.id
            )),
        }),
    }
}

#[cfg(feature = "cli")]
fn probe_model_with(
    registry: &AiRegistry,
    profile: &ProviderProfile,
    model: &str,
    cancel: Option<&CancelToken>,
    runner: &dyn CommandRunner,
    env_ctx: &ProcessEnv,
) -> ModelSpeedResult {
    let trimmed_model = model.trim();
    let display_model = if trimmed_model.is_empty() {
        "(default)".to_owned()
    } else {
        trimmed_model.to_owned()
    };

    if cancel.is_some_and(CancelToken::is_cancelled) {
        return ModelSpeedResult {
            model: display_model,
            ok: false,
            elapsed_ms: 0,
            ttft_ms: None,
            budget_exhausted: false,
            detail: "cancelled".into(),
        };
    }

    let probe_profile = match profile {
        ProviderProfile::Cli {
            spec_id,
            command_override,
            args_override,
            model: _,
            working_dir,
            extra_args,
            env,
        } => ProviderProfile::Cli {
            spec_id: spec_id.clone(),
            command_override: command_override.clone(),
            args_override: args_override.clone(),
            model: if trimmed_model.is_empty() {
                None
            } else {
                Some(trimmed_model.to_owned())
            },
            working_dir: working_dir.clone(),
            extra_args: extra_args.clone(),
            env: env.clone(),
        },
        _ => {
            return ModelSpeedResult {
                model: display_model,
                ok: false,
                elapsed_ms: 0,
                ttft_ms: None,
                budget_exhausted: false,
                detail: "invalid profile: expected ProviderProfile::Cli".into(),
            };
        }
    };

    let mut task = TaskDispatch::new("probe", "Reply with only OK.")
        .with_input(TaskInput::text("OK"))
        .with_timeout(Duration::from_secs(30));
    if let Some(token) = cancel {
        task = task.with_cancel(token.clone());
    }

    let started = Instant::now();
    let outcome =
        dispatch_with(registry, &probe_profile, &task, runner, env_ctx);
    let elapsed_ms =
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    match outcome {
        Ok(res) => {
            let snippet = first_line_snippet(&res.text, 60);
            ModelSpeedResult {
                model: display_model,
                ok: true,
                elapsed_ms,
                ttft_ms: None,
                budget_exhausted: false,
                detail: if snippet.is_empty() {
                    "OK".into()
                } else {
                    snippet
                },
            }
        }
        Err(err) => ModelSpeedResult {
            model: display_model,
            ok: false,
            elapsed_ms,
            ttft_ms: None,
            budget_exhausted: false,
            detail: err.to_string(),
        },
    }
}

#[cfg(feature = "cli")]
fn dispatch_with(
    registry: &AiRegistry,
    profile: &ProviderProfile,
    task: &TaskDispatch,
    runner: &dyn CommandRunner,
    env_ctx: &ProcessEnv,
) -> Result<TaskResult, AiError> {
    let ProviderProfile::Cli {
        spec_id,
        command_override,
        args_override,
        model,
        working_dir: profile_working_dir,
        extra_args,
        env,
    } = profile
    else {
        return Err(AiError::InvalidConfig(
            "CliRuntime requires ProviderProfile::Cli".into(),
        ));
    };

    if task.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Err(AiError::Cancelled);
    }

    let started = Instant::now();
    if let Some(cmd) = command_override.as_deref() {
        validate_cli_token("command_override", cmd)?;
    }
    if let Some(m) = model.as_deref() {
        validate_cli_token("model", m)?;
    }
    for arg in extra_args {
        validate_cli_token("extra_args", arg)?;
    }
    if let Some(tmpl) = args_override.as_deref() {
        for arg in tmpl {
            validate_cli_token("args_override", arg)?;
        }
    }

    let spec = resolve_cli_spec(registry, spec_id)?;
    let warnings = check_capabilities(spec, task)?;

    let program =
        resolve_cli_program(spec, command_override.as_deref(), env_ctx)?;

    let temp_mcp = if !task.mcp_servers.is_empty() && spec.mcp_flag.is_some() {
        Some(TempMcpFile::create(&task.mcp_servers)?)
    } else {
        None
    };

    let effective_model = model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned);

    let prompt = render_task_prompt(task);
    let (args, stdin_data) = build_cli_args(
        spec,
        args_override.as_deref(),
        extra_args,
        effective_model.as_deref(),
        temp_mcp.as_ref().map(TempMcpFile::path),
        task,
        &prompt,
    );

    let effective_cwd = task
        .working_dir
        .clone()
        .or_else(|| profile_working_dir.clone())
        .or_else(|| std::env::current_dir().ok());

    emit_event(task, AiEvent::Stage(AiStage::Connecting));
    emit_event(task, AiEvent::Stage(AiStage::Generating));

    let out = runner.run(CommandRequest {
        program: program.clone(),
        args,
        envs: env.clone(),
        cwd: effective_cwd,
        stdin_data,
        timeout: task.timeout,
        cancel: task.cancel.clone(),
        env_context: Some(env_ctx.clone()),
        max_output_bytes: None,
    })?;

    drop(temp_mcp);

    if out.status_code != 0 {
        return Err(process_exit_error(&program, &out));
    }

    let raw_output =
        if out.stdout.trim().is_empty() && !out.stderr.trim().is_empty() {
            &out.stderr
        } else {
            &out.stdout
        };
    let parsed = parsers::parse_cli_output(raw_output, &spec.output_format);
    if let Some(ref reasoning) = parsed.reasoning
        && !reasoning.is_empty()
    {
        emit_event(task, AiEvent::ThinkingDelta(reasoning.clone()));
    }
    if !parsed.text.is_empty() {
        emit_event(task, AiEvent::TextDelta(parsed.text.clone()));
    }
    emit_event(task, AiEvent::Stage(AiStage::Completed));

    Ok(TaskResult {
        text: parsed.text,
        reasoning: parsed.reasoning,
        model: effective_model.unwrap_or_else(|| spec.id.clone()),
        tool_calls_made: parsed.tool_calls_made,
        warnings,
        session_id: parsed.session_id,
        finish_reason: None,
        usage: None,
        latency_ms: u64::try_from(started.elapsed().as_millis())
            .unwrap_or(u64::MAX),
    })
}

#[cfg(feature = "cli")]
struct TempMcpFile {
    path: PathBuf,
}

#[cfg(feature = "cli")]
impl TempMcpFile {
    fn create(servers: &[McpServerSpec]) -> Result<Self, AiError> {
        let mut mcp_servers = Map::new();
        for server in servers {
            match server {
                McpServerSpec::Stdio {
                    name,
                    command,
                    args,
                    env,
                } => {
                    let mut entry = Map::new();
                    entry.insert(
                        "command".into(),
                        Value::String(command.clone()),
                    );
                    entry.insert(
                        "args".into(),
                        Value::Array(
                            args.iter()
                                .map(|a| Value::String(a.clone()))
                                .collect(),
                        ),
                    );
                    if !env.is_empty() {
                        let env_map = env
                            .iter()
                            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                            .collect();
                        entry.insert("env".into(), Value::Object(env_map));
                    }
                    mcp_servers.insert(name.clone(), Value::Object(entry));
                }
                McpServerSpec::StreamableHttp { name, url, headers } => {
                    let mut entry = Map::new();
                    entry.insert("type".into(), Value::String("http".into()));
                    entry.insert("url".into(), Value::String(url.clone()));
                    if !headers.is_empty() {
                        let hdr_map = headers
                            .iter()
                            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                            .collect();
                        entry.insert("headers".into(), Value::Object(hdr_map));
                    }
                    mcp_servers.insert(name.clone(), Value::Object(entry));
                }
            }
        }

        let payload = serde_json::json!({ "mcpServers": mcp_servers });
        let bytes = serde_json::to_vec_pretty(&payload).map_err(|err| {
            AiError::InvalidConfig(format!(
                "failed to serialize ephemeral MCP config: {err}"
            ))
        })?;

        let temp_dir = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..16 {
            let seq = TEMP_MCP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = temp_dir.join(format!("ai-dock-mcp-{pid}-{seq}.json"));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    file.write_all(&bytes)?;
                    file.flush()?;
                    return Ok(Self { path });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                }
                Err(err) => return Err(AiError::Io(err)),
            }
        }

        Err(AiError::Provision(
            "failed to allocate unique ephemeral MCP config file".into(),
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(feature = "cli")]
impl Drop for TempMcpFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(feature = "cli")]
fn resolve_cli_spec<'a>(
    registry: &'a AiRegistry,
    spec_id: &str,
) -> Result<&'a CliSpec, AiError> {
    registry
        .cli_spec(spec_id)
        .ok_or_else(|| AiError::UnknownSpec(spec_id.to_owned()))
}

#[cfg(feature = "cli")]
fn resolve_cli_program(
    spec: &CliSpec,
    command_override: Option<&str>,
    env_ctx: &ProcessEnv,
) -> Result<PathBuf, AiError> {
    if let Some(cmd) = command_override.map(str::trim).filter(|c| !c.is_empty())
    {
        return env_ctx.resolve_executable(cmd).ok_or_else(|| {
            AiError::Process(format!(
                "CLI executable `{cmd}` for spec `{}` not found",
                spec.id
            ))
        });
    }

    if spec.executables.is_empty() {
        return Err(AiError::InvalidConfig(format!(
            "CLI spec `{}` has no default executable; provide `command_override`",
            spec.id
        )));
    }

    for candidate in &spec.executables {
        if let Some(path) = env_ctx.resolve_executable(candidate) {
            return Ok(path);
        }
    }

    let hint = spec
        .install_hint
        .as_deref()
        .map_or_default(|h| format!(" (install hint: {h})"));
    Err(AiError::Process(format!(
        "CLI `{}` executable not found (tried: {}){hint}",
        spec.id,
        spec.executables.join(", ")
    )))
}

#[cfg(feature = "cli")]
fn check_capabilities(
    spec: &CliSpec,
    task: &TaskDispatch,
) -> Result<Vec<String>, AiError> {
    let mut warnings = Vec::new();
    let strict = task.capability_policy == CapabilityPolicy::Strict;

    if !task.in_process_tools.is_empty() {
        let msg = format!(
            "CLI runtime cannot execute {} in-process Rust tool(s); use stdio \
             MCP servers instead",
            task.in_process_tools.len()
        );
        if strict {
            return Err(AiError::UnsupportedCapability(msg));
        }
        warnings.push(msg);
    }

    if !task.subagents.is_empty() {
        let msg = format!(
            "CLI runtime does not natively support {} host-declared \
             subagent(s); skipped",
            task.subagents.len()
        );
        if strict {
            return Err(AiError::UnsupportedCapability(msg));
        }
        warnings.push(msg);
    }

    if !task.mcp_servers.is_empty() && spec.mcp_flag.is_none() {
        let msg = format!(
            "CLI `{}` does not support ephemeral MCP config injection; {} \
             MCP server(s) skipped (consider pre-provisioning via \
             EnvProvisioner)",
            spec.id,
            task.mcp_servers.len()
        );
        if strict {
            return Err(AiError::UnsupportedCapability(msg));
        }
        warnings.push(msg);
    }

    if matches!(task.session_mode, SessionMode::Persistent { .. }) {
        let msg = format!(
            "CLI `{}` runs in OneShot mode; Persistent session pooling is not \
             supported",
            spec.id
        );
        if strict {
            return Err(AiError::UnsupportedCapability(msg));
        }
        warnings.push(msg);
    }

    if matches!(task.permissions, PermissionPolicy::Custom(_)) {
        let msg = format!(
            "CLI `{}` cannot invoke custom interactive PermissionPolicy \
             callbacks across process boundaries",
            spec.id
        );
        if strict {
            return Err(AiError::UnsupportedCapability(msg));
        }
        warnings.push(msg);
    }

    Ok(warnings)
}

#[cfg(feature = "cli")]
fn render_task_prompt(task: &TaskDispatch) -> String {
    let mut sections = Vec::new();

    let instruction = task.instruction.trim();
    if !instruction.is_empty() {
        sections.push(format!("System Instructions:\n{instruction}"));
    }

    if !task.skills.is_empty() {
        let mut block = String::from("Skills:\n");
        for skill in &task.skills {
            match task.skill_mode {
                SkillInjectionMode::Inline => {
                    let _ = writeln!(
                        block,
                        "## {}\nDescription: {}\n{}",
                        skill.name,
                        skill.description,
                        skill.body.trim()
                    );
                }
                SkillInjectionMode::ProgressiveDisclosure => {
                    if let Some(ref dir) = skill.dir {
                        let _ = writeln!(
                            block,
                            "- {}: {} (SKILL.md at {})",
                            skill.name,
                            skill.description,
                            dir.join("SKILL.md").display()
                        );
                    } else {
                        let _ = writeln!(
                            block,
                            "## {}\nDescription: {}\n{}",
                            skill.name,
                            skill.description,
                            skill.body.trim()
                        );
                    }
                }
            }
        }
        sections.push(block.trim_end().to_owned());
    }

    let input_text = match &task.input {
        TaskInput::Text(t) => t.clone(),
        TaskInput::Messages(msgs) => msgs
            .iter()
            .map(|m| format!("[{}]\n{}", m.role, m.content))
            .collect::<Vec<_>>()
            .join("\n\n"),
    };
    if !input_text.trim().is_empty() {
        sections.push(input_text);
    }

    sections.join("\n\n").replace('\0', "")
}

#[cfg(feature = "cli")]
fn build_cli_args(
    spec: &CliSpec,
    args_override: Option<&[String]>,
    profile_extra_args: &[String],
    model: Option<&str>,
    temp_mcp_path: Option<&Path>,
    task: &TaskDispatch,
    prompt: &str,
) -> (Vec<String>, Option<Vec<u8>>) {
    if let Some(template) = args_override {
        const PROMPT_PLACEHOLDER: &str = concat!("{", "prompt", "}");
        const MODEL_PLACEHOLDER: &str = concat!("{", "model", "}");
        let mut replaced_prompt = false;
        let mut args = Vec::with_capacity(template.len() + 4);
        for item in template {
            if item.contains(PROMPT_PLACEHOLDER) {
                replaced_prompt = true;
            }
            let mut value = item.replace(PROMPT_PLACEHOLDER, prompt);
            if let Some(m) = model {
                value = value.replace(MODEL_PLACEHOLDER, m);
            }
            args.push(value);
        }
        let mut stdin_data = None;
        if !replaced_prompt {
            append_prompt_arg(
                &spec.prompt_mode,
                prompt,
                &mut args,
                &mut stdin_data,
            );
        }
        args.extend(profile_extra_args.iter().cloned());
        return (args, stdin_data);
    }

    let mut args = Vec::new();
    let mut stdin_data = None;
    let mut extra_args_consumed = false;
    match &spec.prompt_mode {
        CliPromptMode::SubcommandPositional(sub) => {
            args.push(sub.clone());
            // Subcommand flags (e.g. goose `run -t "<prompt>"`) must precede
            // the positional prompt argument.
            args.extend(spec.extra_args.iter().cloned());
            args.push(prompt.to_owned());
            extra_args_consumed = true;
        }
        other => {
            append_prompt_arg(other, prompt, &mut args, &mut stdin_data);
        }
    }

    if task.isolation == IsolationPolicy::Isolated {
        args.extend(spec.isolation_args.iter().cloned());
    }

    if matches!(
        task.permissions,
        PermissionPolicy::DenyAll | PermissionPolicy::AllowReadOnly
    ) {
        args.extend(spec.read_only_args.iter().cloned());
    }

    if !spec.json_args.is_empty() {
        args.extend(spec.json_args.iter().cloned());
    }

    if let Some(m) = model
        && let Some(ref flag) = spec.model_flag
    {
        args.push(flag.clone());
        args.push(m.to_owned());
    }

    if let Some(mcp_path) = temp_mcp_path
        && let Some(ref flag) = spec.mcp_flag
    {
        args.push(flag.clone());
        args.push(mcp_path.to_string_lossy().into_owned());
        if spec.id == "claude" && task.isolation == IsolationPolicy::Isolated {
            args.push("--strict-mcp-config".into());
        }
    }

    if !extra_args_consumed {
        args.extend(spec.extra_args.iter().cloned());
    }
    args.extend(profile_extra_args.iter().cloned());

    (args, stdin_data)
}

#[cfg(feature = "cli")]
fn append_prompt_arg(
    mode: &CliPromptMode,
    prompt: &str,
    args: &mut Vec<String>,
    stdin_data: &mut Option<Vec<u8>>,
) {
    match mode {
        CliPromptMode::Flag(flag) => {
            args.push(flag.clone());
            args.push(prompt.to_owned());
        }
        CliPromptMode::SubcommandPositional(sub) => {
            args.push(sub.clone());
            args.push(prompt.to_owned());
        }
        CliPromptMode::Positional => {
            args.push(prompt.to_owned());
        }
        CliPromptMode::Stdin => {
            *stdin_data = Some(prompt.as_bytes().to_vec());
        }
    }
}

#[cfg(feature = "cli")]
fn emit_event(task: &TaskDispatch, event: AiEvent) {
    if let Some(ref cb) = task.on_event {
        cb(event);
    }
}

#[cfg(feature = "cli")]
fn process_exit_error(program: &Path, out: &CommandOutput) -> AiError {
    let err_snippet = first_line_snippet(&out.stderr, 160);
    let snippet = if err_snippet.is_empty() {
        first_line_snippet(&out.stdout, 160)
    } else {
        err_snippet
    };
    if snippet.is_empty() {
        AiError::Process(format!(
            "`{}` exited with status {}",
            program.display(),
            out.status_code
        ))
    } else {
        AiError::Process(format!(
            "`{}` exited with status {}: {snippet}",
            program.display(),
            out.status_code
        ))
    }
}
