//! Cross-platform local CLI and ACP installation detector.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::cancel::CancelToken;
use crate::process::{
    CommandRequest, CommandRunner, ProcessEnv, SystemCommandRunner,
};
use crate::registry::{AcpLaunchKind, AcpSpec, AiRegistry, CliSpec};
use crate::text::first_line_snippet;

/// Distinguishes between headless CLI tools and ACP stdio agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LocalToolKind {
    /// Headless local CLI tool.
    Cli,
    /// ACP JSON-RPC stdio agent.
    Acp,
}

/// Options controlling local tool detection and version probing.
#[derive(Clone, Debug)]
pub struct DetectOptions {
    /// Whether to invoke `--version` (or spec's `version_args`) when found.
    pub check_version: bool,
    /// Maximum concurrent probe workers.
    pub concurrency: usize,
    /// Additional binary directories prepended to the enriched `PATH`.
    pub extra_paths: Vec<PathBuf>,
    /// Optional cooperative cancellation token.
    pub cancel: Option<CancelToken>,
    /// Per-probe subprocess timeout.
    pub timeout: Duration,
}

impl Default for DetectOptions {
    fn default() -> Self {
        Self {
            check_version: true,
            concurrency: 6,
            extra_paths: Vec::new(),
            cancel: None,
            timeout: Duration::from_secs(5),
        }
    }
}

/// Installation status reported for a probed local CLI or ACP tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallStatus {
    /// Executable was located on disk (with optional probed version string).
    Installed {
        /// Resolved executable path.
        path: PathBuf,
        /// Cleaned single-line version string, if probed and available.
        version: Option<String>,
    },
    /// Base CLI is installed, but its ACP adapter binary is missing.
    NeedsAdapter {
        /// Path to the underlying base CLI binary.
        cli_path: PathBuf,
        /// Actionable hint explaining how to install or run the adapter.
        adapter_hint: String,
    },
    /// Neither the tool nor a base CLI was found.
    NotFound,
}

/// Detection outcome for a single registered CLI or ACP specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectionReport {
    /// Canonical specification identifier.
    pub spec_id: String,
    /// Human-readable tool name.
    pub display_name: String,
    /// Whether this report describes a CLI or ACP tool.
    pub kind: LocalToolKind,
    /// Probe result.
    pub status: InstallStatus,
    /// Optional installation guidance from the specification.
    pub install_hint: Option<String>,
    /// Whether this tool primarily targets the domestic ecosystem.
    pub is_domestic: bool,
}

/// Synchronous, bounded-concurrency detector for local CLI and ACP tools.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LocalDetector;

impl LocalDetector {
    /// Probes all registered CLI specs using a bounded `std::thread::scope`
    /// worker pool without requiring an async runtime.
    pub(crate) fn detect_cli_tools(
        registry: &AiRegistry,
        opts: &DetectOptions,
    ) -> Vec<DetectionReport> {
        let env =
            ProcessEnv::current().with_extra_dirs(opts.extra_paths.clone());
        let runner = SystemCommandRunner;
        Self::detect_cli_tools_with(registry.cli_specs(), &env, opts, &runner)
    }

    /// Probes all registered ACP specs using a bounded `std::thread::scope`
    /// worker pool without requiring an async runtime.
    pub(crate) fn detect_acp_agents(
        registry: &AiRegistry,
        opts: &DetectOptions,
    ) -> Vec<DetectionReport> {
        let env =
            ProcessEnv::current().with_extra_dirs(opts.extra_paths.clone());
        let runner = SystemCommandRunner;
        Self::detect_acp_agents_with(registry.acp_specs(), &env, opts, &runner)
    }

    fn detect_cli_tools_with(
        specs: &[CliSpec],
        env: &ProcessEnv,
        opts: &DetectOptions,
        runner: &dyn CommandRunner,
    ) -> Vec<DetectionReport> {
        run_bounded_probes(specs, opts, |spec| {
            probe_cli_spec(spec, env, opts, runner)
        })
    }

    fn detect_acp_agents_with(
        specs: &[AcpSpec],
        env: &ProcessEnv,
        opts: &DetectOptions,
        runner: &dyn CommandRunner,
    ) -> Vec<DetectionReport> {
        run_bounded_probes(specs, opts, |spec| {
            probe_acp_spec(spec, env, opts, runner)
        })
    }
}

fn is_cancelled(opts: &DetectOptions) -> bool {
    opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled)
}

fn run_bounded_probes<T, F>(
    items: &[T],
    opts: &DetectOptions,
    probe: F,
) -> Vec<DetectionReport>
where
    T: Sync,
    F: Fn(&T) -> Option<DetectionReport> + Sync,
{
    if items.is_empty() || is_cancelled(opts) {
        return Vec::new();
    }

    let worker_count = opts.concurrency.max(1).min(items.len());
    let next_idx = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<DetectionReport>>> =
        (0..items.len()).map(|_| Mutex::new(None)).collect();

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    if is_cancelled(opts) {
                        break;
                    }
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= items.len() {
                        break;
                    }
                    if let Some(report) = probe(&items[idx]) {
                        let mut guard = slots[idx]
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *guard = Some(report);
                    }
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

fn probe_cli_spec(
    spec: &CliSpec,
    env: &ProcessEnv,
    opts: &DetectOptions,
    runner: &dyn CommandRunner,
) -> Option<DetectionReport> {
    if is_cancelled(opts) {
        return None;
    }

    let resolved = spec
        .executables
        .iter()
        .filter(|exe| !exe.trim().is_empty())
        .find_map(|exe| env.resolve_executable(exe));

    let status = match resolved {
        Some(path) => {
            let version = if opts.check_version {
                if is_cancelled(opts) {
                    return None;
                }
                probe_version(&path, &spec.version_args, env, opts, runner)
            } else {
                None
            };
            InstallStatus::Installed { path, version }
        }
        None => InstallStatus::NotFound,
    };

    Some(DetectionReport {
        spec_id: spec.id.clone(),
        display_name: spec.display_name.clone(),
        kind: LocalToolKind::Cli,
        status,
        install_hint: spec.install_hint.clone(),
        is_domestic: spec.is_domestic,
    })
}

fn probe_acp_spec(
    spec: &AcpSpec,
    env: &ProcessEnv,
    opts: &DetectOptions,
    runner: &dyn CommandRunner,
) -> Option<DetectionReport> {
    if is_cancelled(opts) {
        return None;
    }

    let resolved = spec
        .executables
        .iter()
        .filter(|exe| !exe.trim().is_empty())
        .find_map(|exe| env.resolve_executable(exe));

    let status = match resolved {
        Some(path) => {
            let version = if opts.check_version {
                if is_cancelled(opts) {
                    return None;
                }
                probe_version(&path, &spec.version_args, env, opts, runner)
            } else {
                None
            };
            InstallStatus::Installed { path, version }
        }
        None => match &spec.launch_kind {
            AcpLaunchKind::OfficialAdapter {
                base_clis,
                fallback_npx,
            }
            | AcpLaunchKind::CommunityAdapter {
                base_clis,
                fallback_npx,
            } => {
                let base_path = base_clis
                    .iter()
                    .filter(|exe| !exe.trim().is_empty())
                    .find_map(|exe| env.resolve_executable(exe));
                match base_path {
                    Some(cli_path) => {
                        let adapter_hint = build_adapter_hint(
                            fallback_npx.as_deref(),
                            spec.install_hint.as_deref(),
                        );
                        InstallStatus::NeedsAdapter {
                            cli_path,
                            adapter_hint,
                        }
                    }
                    None => InstallStatus::NotFound,
                }
            }
            AcpLaunchKind::Native | AcpLaunchKind::UserSpec => {
                InstallStatus::NotFound
            }
        },
    };

    Some(DetectionReport {
        spec_id: spec.id.clone(),
        display_name: spec.display_name.clone(),
        kind: LocalToolKind::Acp,
        status,
        install_hint: spec.install_hint.clone(),
        is_domestic: spec.is_domestic,
    })
}

fn build_adapter_hint(
    fallback_npx: Option<&str>,
    install_hint: Option<&str>,
) -> String {
    match (fallback_npx, install_hint) {
        (Some(npx), Some(install)) if install != npx => {
            format!("Install adapter (`{install}`) or run via: {npx}")
        }
        (Some(npx), _) => format!("Install adapter or run via: {npx}"),
        (None, Some(install)) => install.to_owned(),
        (None, None) => "Install the ACP adapter for this CLI".to_owned(),
    }
}

fn probe_version(
    program: &std::path::Path,
    version_args: &[String],
    env: &ProcessEnv,
    opts: &DetectOptions,
    runner: &dyn CommandRunner,
) -> Option<String> {
    const MAX_VERSION_CHARS: usize = 120;

    if version_args.is_empty() {
        return None;
    }

    let output = runner
        .run(CommandRequest {
            program: program.to_path_buf(),
            args: version_args.to_vec(),
            envs: Vec::new(),
            cwd: None,
            stdin_data: None,
            timeout: opts.timeout,
            cancel: opts.cancel.clone(),
            env_context: Some(env.clone()),
            max_output_bytes: None,
        })
        .ok()?;

    let stdout_line = first_line_snippet(&output.stdout, MAX_VERSION_CHARS);
    if !stdout_line.is_empty() {
        return Some(stdout_line);
    }

    if output.status_code == 0 {
        let stderr_line = first_line_snippet(&output.stderr, MAX_VERSION_CHARS);
        if !stderr_line.is_empty() {
            return Some(stderr_line);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tempfile::TempDir;

    use super::{DetectOptions, InstallStatus, LocalDetector, LocalToolKind};
    use crate::cancel::CancelToken;
    use crate::error::AiError;
    use crate::process::{
        CommandOutput, CommandRequest, CommandRunner, HostOs, ProcessEnv,
    };
    use crate::registry::{AcpLaunchKind, AcpSpec, AiRegistry, CliSpec};

    fn write_stub_exe(dir: &Path, name: &str) -> PathBuf {
        #[cfg(unix)]
        let path = dir.join(name);
        #[cfg(windows)]
        let path = dir.join(format!("{name}.cmd"));
        fs::write(&path, "stub").expect("write stub");
        path
    }

    fn isolated_env(dir: &Path) -> ProcessEnv {
        ProcessEnv {
            os: HostOs::current(),
            home: None,
            path: OsString::from(dir.as_os_str()),
            local_app_data: None,
            app_data: None,
            extra_dirs: Vec::new(),
            use_login_shell_fallback: false,
        }
    }

    struct MockRunner {
        calls: AtomicUsize,
        output: Result<CommandOutput, String>,
    }

    impl CommandRunner for MockRunner {
        fn run(&self, _req: CommandRequest) -> Result<CommandOutput, AiError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            match &self.output {
                Ok(out) => Ok(out.clone()),
                Err(msg) => Err(AiError::Process(msg.clone())),
            }
        }
    }

    #[test]
    fn cli_detection_cleans_ansi_versions_and_skips_when_disabled() {
        let dir = TempDir::new().unwrap();
        let tool_path = write_stub_exe(dir.path(), "my-tool");

        let reg = AiRegistry::empty()
            .register_cli_spec(
                CliSpec::new("my-tool", "My Tool", "my-tool")
                    .with_domestic(true)
                    .with_install_hint("cargo install my-tool"),
            )
            .register_cli_spec(CliSpec::new("missing", "Missing", "nope"))
            .register_cli_spec({
                let mut custom = CliSpec::new("custom", "Custom", "");
                custom.executables.clear();
                custom
            })
            .build();

        let env = isolated_env(dir.path());
        let runner = MockRunner {
            calls: AtomicUsize::new(0),
            output: Ok(CommandOutput {
                status_code: 0,
                stdout: "spin\r\x1b[32mmy-tool 2.1.0\x1b[0m\nsecond line\n"
                    .into(),
                stderr: String::new(),
            }),
        };

        let opts = DetectOptions {
            check_version: true,
            concurrency: 0, // clamped to 1
            extra_paths: Vec::new(),
            cancel: None,
            timeout: Duration::from_secs(2),
        };
        let reports = LocalDetector::detect_cli_tools_with(
            reg.cli_specs(),
            &env,
            &opts,
            &runner,
        );
        assert_eq!(reports.len(), 3);
        assert_eq!(runner.calls.load(Ordering::Relaxed), 1);

        assert_eq!(reports[0].spec_id, "my-tool");
        assert_eq!(reports[0].kind, LocalToolKind::Cli);
        assert!(reports[0].is_domestic);
        assert_eq!(
            reports[0].status,
            InstallStatus::Installed {
                path: tool_path.clone(),
                version: Some("my-tool 2.1.0".into()),
            }
        );
        assert_eq!(reports[1].status, InstallStatus::NotFound);
        assert_eq!(reports[2].status, InstallStatus::NotFound);

        let no_ver_opts = DetectOptions {
            check_version: false,
            ..opts
        };
        let no_ver = LocalDetector::detect_cli_tools_with(
            reg.cli_specs(),
            &env,
            &no_ver_opts,
            &runner,
        );
        assert_eq!(runner.calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            no_ver[0].status,
            InstallStatus::Installed {
                path: tool_path,
                version: None,
            }
        );
    }

    #[test]
    fn acp_detection_handles_installed_needs_adapter_and_not_found() {
        let dir = TempDir::new().unwrap();
        let codex_base = write_stub_exe(dir.path(), "codex");
        let pi_base = write_stub_exe(dir.path(), "pi");
        let kimi_bin = write_stub_exe(dir.path(), "kimi");

        let reg = AiRegistry::empty()
            .register_acp_spec(
                AcpSpec::new("kimi", "Kimi ACP", "kimi")
                    .with_launch_kind(AcpLaunchKind::Native),
            )
            .register_acp_spec(
                AcpSpec::new("codex", "Codex ACP", "codex-acp")
                    .with_launch_kind(AcpLaunchKind::OfficialAdapter {
                        base_clis: vec!["codex".into()],
                        fallback_npx: Some(
                            "npx -y @agentclientprotocol/codex-acp".into(),
                        ),
                    })
                    .with_install_hint(
                        "npm i -g @agentclientprotocol/codex-acp",
                    ),
            )
            .register_acp_spec(
                AcpSpec::new("pi", "Pi ACP", "pi-acp").with_launch_kind(
                    AcpLaunchKind::CommunityAdapter {
                        base_clis: vec!["pi".into()],
                        fallback_npx: Some("npx -y pi-acp".into()),
                    },
                ),
            )
            .register_acp_spec(
                AcpSpec::new("claude", "Claude ACP", "claude-agent-acp")
                    .with_launch_kind(AcpLaunchKind::OfficialAdapter {
                        base_clis: vec!["claude".into()],
                        fallback_npx: Some(
                            "npx -y @agentclientprotocol/claude-agent-acp"
                                .into(),
                        ),
                    }),
            )
            .build();

        let env = isolated_env(dir.path());
        let runner = MockRunner {
            calls: AtomicUsize::new(0),
            output: Ok(CommandOutput {
                status_code: 0,
                stdout: "kimi 1.0.0\n".into(),
                stderr: String::new(),
            }),
        };
        let opts = DetectOptions {
            concurrency: 4,
            ..Default::default()
        };

        let reports = LocalDetector::detect_acp_agents_with(
            reg.acp_specs(),
            &env,
            &opts,
            &runner,
        );
        assert_eq!(reports.len(), 4);
        assert_eq!(reports[0].kind, LocalToolKind::Acp);
        assert_eq!(
            reports[0].status,
            InstallStatus::Installed {
                path: kimi_bin,
                version: Some("kimi 1.0.0".into()),
            }
        );

        match &reports[1].status {
            InstallStatus::NeedsAdapter {
                cli_path,
                adapter_hint,
            } => {
                assert_eq!(cli_path, &codex_base);
                assert!(
                    adapter_hint.contains("@agentclientprotocol/codex-acp")
                );
            }
            other => panic!("expected NeedsAdapter for codex, got {other:?}"),
        }

        match &reports[2].status {
            InstallStatus::NeedsAdapter {
                cli_path,
                adapter_hint,
            } => {
                assert_eq!(cli_path, &pi_base);
                assert!(adapter_hint.contains("npx -y pi-acp"));
            }
            other => panic!("expected NeedsAdapter for pi, got {other:?}"),
        }

        assert_eq!(reports[3].status, InstallStatus::NotFound);
    }

    #[test]
    fn detection_respects_cancel_token_and_empty_version_args_opt_out() {
        let dir = TempDir::new().unwrap();
        let _exe = write_stub_exe(dir.path(), "tool");
        let reg = AiRegistry::empty()
            .register_cli_spec({
                let mut spec = CliSpec::new("tool", "Tool", "tool");
                spec.version_args.clear();
                spec
            })
            .build();

        let cancel = CancelToken::new();
        cancel.cancel();

        let cancelled = LocalDetector::detect_cli_tools(
            &reg,
            &DetectOptions {
                extra_paths: vec![dir.path().to_path_buf()],
                cancel: Some(cancel),
                ..Default::default()
            },
        );
        assert_eq!(cancelled.len(), 0);

        let env = isolated_env(dir.path());
        let runner = MockRunner {
            calls: AtomicUsize::new(0),
            output: Err("should not be called".into()),
        };
        let reports = LocalDetector::detect_cli_tools_with(
            reg.cli_specs(),
            &env,
            &DetectOptions::default(),
            &runner,
        );
        assert_eq!(reports.len(), 1);
        assert_eq!(runner.calls.load(Ordering::Relaxed), 0);
        assert!(matches!(
            reports[0].status,
            InstallStatus::Installed { version: None, .. }
        ));
    }
}
