//! README §5, §6: Cross-platform local CLI and ACP installation detection.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ai_dock::{
    AcpLaunchKind, AcpSpec, AiDock, AiRegistry, CancelToken, CliSpec,
    DetectOptions, InstallStatus, LocalToolKind,
};
use tempfile::TempDir;

fn write_version_stub(
    dir: &Path,
    base_name: &str,
    version_line: &str,
) -> PathBuf {
    let unix_body = format!("printf '%s\\n' '{version_line}'");
    let windows_body = format!("echo {version_line}");
    common::write_mock_executable(dir, base_name, &unix_body, &windows_body)
}

fn write_sleeping_stub(dir: &Path, base_name: &str) -> PathBuf {
    let unix_body = "sleep 5\nprintf '%s\\n' 'late'";
    let windows_body = "ping -n 6 127.0.0.1 >nul\r\necho late";
    common::write_mock_executable(dir, base_name, unix_body, windows_body)
}

#[tokio::test]
async fn detects_installed_needs_adapter_not_found_and_version_toggle() {
    let bin_dir = TempDir::new().expect("temp dir");
    let alpha_path =
        write_version_stub(bin_dir.path(), "ai-dock-alpha", "alpha-cli 3.2.1");
    let base_cli_path = write_version_stub(
        bin_dir.path(),
        "ai-dock-base-cli",
        "base-cli 1.0.0",
    );
    let comm_base_path = write_version_stub(
        bin_dir.path(),
        "ai-dock-comm-base",
        "comm-base 0.4.0",
    );

    let registry = AiRegistry::empty()
        .register_cli_spec(
            CliSpec::new("alpha", "Alpha CLI", "ai-dock-alpha")
                .with_install_hint("cargo install alpha")
                .with_domestic(true),
        )
        .register_cli_spec(
            CliSpec::new("missing-cli", "Missing CLI", "ai-dock-never-exists")
                .with_install_hint("npm i -g missing-cli"),
        )
        .register_acp_spec(
            AcpSpec::new(
                "official-agent",
                "Official Adapter Agent",
                "ai-dock-official-acp",
            )
            .with_launch_kind(AcpLaunchKind::OfficialAdapter {
                base_clis: vec!["ai-dock-base-cli".into()],
                fallback_npx: Some("npx -y @example/official-acp".into()),
            })
            .with_install_hint("npm i -g @example/official-acp"),
        )
        .register_acp_spec(
            AcpSpec::new(
                "community-agent",
                "Community Adapter Agent",
                "ai-dock-comm-acp",
            )
            .with_launch_kind(AcpLaunchKind::CommunityAdapter {
                base_clis: vec!["ai-dock-comm-base".into()],
                fallback_npx: Some("npx -y comm-acp".into()),
            }),
        )
        .register_acp_spec(
            AcpSpec::new("missing-acp", "Missing ACP", "ai-dock-no-acp")
                .with_launch_kind(AcpLaunchKind::Native)
                .with_install_hint("install missing-acp"),
        )
        .build();

    let dock = AiDock::new(registry).expect("AiDock::new");

    let opts = DetectOptions {
        check_version: true,
        concurrency: 6,
        extra_paths: vec![bin_dir.path().to_path_buf()],
        ..Default::default()
    };

    let cli_reports = dock.detect_cli_tools(opts.clone()).await;
    assert_eq!(cli_reports.len(), 2);

    let alpha = cli_reports
        .iter()
        .find(|r| r.spec_id == "alpha")
        .expect("alpha report");
    assert_eq!(alpha.kind, LocalToolKind::Cli);
    assert!(alpha.is_domestic);
    match &alpha.status {
        InstallStatus::Installed { path, version } => {
            assert_eq!(path, &alpha_path);
            assert_eq!(version.as_deref(), Some("alpha-cli 3.2.1"));
        }
        other => panic!("expected Installed for alpha, got {other:?}"),
    }

    let missing_cli = cli_reports
        .iter()
        .find(|r| r.spec_id == "missing-cli")
        .expect("missing-cli report");
    assert_eq!(missing_cli.status, InstallStatus::NotFound);
    assert_eq!(
        missing_cli.install_hint.as_deref(),
        Some("npm i -g missing-cli")
    );

    let acp_reports = dock.detect_acp_agents(opts.clone()).await;
    assert_eq!(acp_reports.len(), 3);

    let official = acp_reports
        .iter()
        .find(|r| r.spec_id == "official-agent")
        .expect("official-agent");
    assert_eq!(official.kind, LocalToolKind::Acp);
    match &official.status {
        InstallStatus::NeedsAdapter {
            cli_path,
            adapter_hint,
        } => {
            assert_eq!(cli_path, &base_cli_path);
            assert!(
                adapter_hint.contains("@example/official-acp"),
                "expected fallback_npx in adapter_hint, got {adapter_hint}"
            );
        }
        other => panic!("expected NeedsAdapter for official, got {other:?}"),
    }

    let community = acp_reports
        .iter()
        .find(|r| r.spec_id == "community-agent")
        .expect("community-agent");
    match &community.status {
        InstallStatus::NeedsAdapter {
            cli_path,
            adapter_hint,
        } => {
            assert_eq!(cli_path, &comm_base_path);
            assert!(adapter_hint.contains("comm-acp"));
        }
        other => panic!("expected NeedsAdapter for community, got {other:?}"),
    }

    let missing_acp = acp_reports
        .iter()
        .find(|r| r.spec_id == "missing-acp")
        .expect("missing-acp");
    assert_eq!(missing_acp.status, InstallStatus::NotFound);

    // Disable version probing and verify `version` is `None`.
    let no_ver_opts = DetectOptions {
        check_version: false,
        ..opts.clone()
    };
    let no_ver_cli = dock.detect_cli_tools(no_ver_opts).await;
    let alpha_no_ver =
        no_ver_cli.iter().find(|r| r.spec_id == "alpha").unwrap();
    match &alpha_no_ver.status {
        InstallStatus::Installed { path, version } => {
            assert_eq!(path, &alpha_path);
            assert!(
                version.is_none(),
                "expected None when check_version=false"
            );
        }
        other => panic!("expected Installed, got {other:?}"),
    }

    // Installing the adapter binary transitions NeedsAdapter -> Installed.
    let adapter_path = write_version_stub(
        bin_dir.path(),
        "ai-dock-official-acp",
        "official-acp 0.9.0",
    );
    let after_acp = dock.detect_acp_agents(opts).await;
    let official_after = after_acp
        .iter()
        .find(|r| r.spec_id == "official-agent")
        .unwrap();
    match &official_after.status {
        InstallStatus::Installed { path, version } => {
            assert_eq!(path, &adapter_path);
            assert_eq!(version.as_deref(), Some("official-acp 0.9.0"));
        }
        other => {
            panic!("expected Installed after adding adapter, got {other:?}")
        }
    }
}

#[tokio::test]
async fn detects_builtin_tools_via_extra_paths_and_respects_cancel_token() {
    let bin_dir = TempDir::new().expect("temp dir");
    let kimi_path = write_version_stub(bin_dir.path(), "kimi", "kimi 1.5.0");
    let trae_path = write_version_stub(bin_dir.path(), "traecli", "trae 2.0.0");
    let qoder_path =
        write_version_stub(bin_dir.path(), "qodercli", "qoder 0.8.1");

    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    let opts = DetectOptions {
        check_version: true,
        concurrency: 6,
        extra_paths: vec![bin_dir.path().to_path_buf()],
        ..Default::default()
    };

    let cli_reports = dock.detect_cli_tools(opts.clone()).await;
    assert!(cli_reports.len() >= 21);

    let kimi_cli = cli_reports.iter().find(|r| r.spec_id == "kimi").unwrap();
    assert!(kimi_cli.is_domestic);
    assert_eq!(
        kimi_cli.status,
        InstallStatus::Installed {
            path: kimi_path.clone(),
            version: Some("kimi 1.5.0".into()),
        }
    );

    let trae_cli = cli_reports.iter().find(|r| r.spec_id == "trae").unwrap();
    assert_eq!(
        trae_cli.status,
        InstallStatus::Installed {
            path: trae_path.clone(),
            version: Some("trae 2.0.0".into()),
        }
    );

    let qoder_cli = cli_reports.iter().find(|r| r.spec_id == "qoder").unwrap();
    assert_eq!(
        qoder_cli.status,
        InstallStatus::Installed {
            path: qoder_path,
            version: Some("qoder 0.8.1".into()),
        }
    );

    let acp_reports = dock.detect_acp_agents(opts).await;
    assert!(acp_reports.len() >= 20);
    let kimi_acp = acp_reports.iter().find(|r| r.spec_id == "kimi").unwrap();
    assert_eq!(
        kimi_acp.status,
        InstallStatus::Installed {
            path: kimi_path,
            version: Some("kimi 1.5.0".into()),
        }
    );
    let trae_acp = acp_reports.iter().find(|r| r.spec_id == "trae").unwrap();
    assert_eq!(
        trae_acp.status,
        InstallStatus::Installed {
            path: trae_path,
            version: Some("trae 2.0.0".into()),
        }
    );

    // Pre-cancelled token short-circuits without running slow `--version`.
    let slow_dir = TempDir::new().expect("slow dir");
    write_sleeping_stub(slow_dir.path(), "ai-dock-slow");
    let slow_reg = AiRegistry::empty()
        .register_cli_spec(CliSpec::new("slow", "Slow CLI", "ai-dock-slow"))
        .build();
    let slow_dock = AiDock::new(slow_reg).expect("slow dock");
    let cancel = CancelToken::new();
    cancel.cancel();

    let started = Instant::now();
    let cancelled_reports = slow_dock
        .detect_cli_tools(DetectOptions {
            check_version: true,
            concurrency: 2,
            extra_paths: vec![slow_dir.path().to_path_buf()],
            cancel: Some(cancel),
            timeout: Duration::from_secs(5),
        })
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "pre-cancelled detection should return immediately"
    );
    assert!(
        cancelled_reports.is_empty()
            || matches!(cancelled_reports[0].status, InstallStatus::NotFound)
    );

    // Empty `version_args` opts out of version probing even when `check_version: true`.
    let no_ver_dir = TempDir::new().expect("no_ver dir");
    let no_ver_path =
        write_sleeping_stub(no_ver_dir.path(), "ai-dock-no-ver-args");
    let no_ver_reg = AiRegistry::empty()
        .register_cli_spec({
            let mut spec =
                CliSpec::new("no-ver", "No Ver CLI", "ai-dock-no-ver-args");
            spec.version_args.clear();
            spec
        })
        .build();
    let no_ver_dock = AiDock::new(no_ver_reg).expect("no_ver dock");
    let no_ver_started = Instant::now();
    let no_ver_reports = no_ver_dock
        .detect_cli_tools(DetectOptions {
            check_version: true,
            concurrency: 1,
            extra_paths: vec![no_ver_dir.path().to_path_buf()],
            cancel: None,
            timeout: Duration::from_secs(5),
        })
        .await;
    assert!(
        no_ver_started.elapsed() < Duration::from_secs(2),
        "empty version_args must skip running the stub"
    );
    assert_eq!(no_ver_reports.len(), 1);
    assert_eq!(
        no_ver_reports[0].status,
        InstallStatus::Installed {
            path: no_ver_path,
            version: None,
        }
    );
}
