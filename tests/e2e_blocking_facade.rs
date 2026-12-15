//! README §10: `BlockingAiDock` synchronous facade from plain OS threads and
//! from inside an active Tokio runtime without nested-block_on deadlocks.

#[cfg(feature = "cli")]
mod common;

use ai_dock::{
    AiRegistry, BlockingAiDock, DetectOptions, InstallStatus, McpServerSpec,
    ProbeOptions, ProvisionBundle, ProvisionStatus, ProvisionTarget, SkillSpec,
};
use tempfile::TempDir;

#[test]
fn blocking_facade_works_from_plain_os_thread() {
    let home = TempDir::new().expect("temp home");
    let dock = BlockingAiDock::new(AiRegistry::with_builtins().build())
        .expect("BlockingAiDock::new");

    let handle = std::thread::spawn(move || {
        assert!(dock.registry().cli_spec("claude").is_some());

        let reports = dock.detect_cli_tools(DetectOptions {
            check_version: false,
            concurrency: 2,
            ..Default::default()
        });
        assert!(reports.len() >= 21);

        let acp = dock.detect_acp_agents(DetectOptions {
            check_version: false,
            concurrency: 2,
            ..Default::default()
        });
        assert!(acp.len() >= 20);

        let bundle = ProvisionBundle::new("blocking-app")
            .with_mcp_server(McpServerSpec::stdio(
                "blk-mcp",
                "/usr/bin/blk",
                ["--ro"],
            ))
            .with_skill(SkillSpec::inline("blk-skill", "Desc", "Body"));
        let target =
            ProvisionTarget::cli("claude").with_home_override(home.path());

        assert_eq!(
            dock.check_provision(&target, &bundle).unwrap(),
            ProvisionStatus::Missing
        );
        let receipt = dock.provision(&target, &bundle).unwrap();
        assert!(!receipt.skipped_unchanged);
        assert_eq!(
            dock.check_provision(&target, &bundle).unwrap(),
            ProvisionStatus::Ready
        );
        dock.unprovision(&target, "blocking-app").unwrap();
    });

    handle.join().expect("OS thread panicked");
}

#[tokio::test]
async fn blocking_facade_works_inside_active_tokio_runtime_without_deadlock() {
    assert!(
        tokio::runtime::Handle::try_current().is_ok(),
        "must execute inside active Tokio runtime"
    );

    let home = TempDir::new().expect("temp home");
    let bin_dir = TempDir::new().expect("bin dir");

    #[cfg(feature = "cli")]
    let stub = common::write_mock_executable(
        bin_dir.path(),
        "ai-dock-blk-cli",
        "if [ \"$1\" = \"--version\" ]; then echo 'blk 1.0.0'; else echo 'blocking ok'; fi",
        "if \"%~1\"==\"--version\" (echo blk 1.0.0) else (echo blocking ok)",
    );

    let dock = BlockingAiDock::new(
        AiRegistry::with_builtins()
            .register_cli_spec(ai_dock::CliSpec::new(
                "blk-test",
                "Blocking Test",
                "ai-dock-blk-cli",
            ))
            .build(),
    )
    .expect("BlockingAiDock::new");

    let reports = dock.detect_cli_tools(DetectOptions {
        check_version: true,
        concurrency: 2,
        extra_paths: vec![bin_dir.path().to_path_buf()],
        ..Default::default()
    });
    let found = reports
        .iter()
        .find(|r| r.spec_id == "blk-test")
        .expect("blk-test report");
    #[cfg(feature = "cli")]
    assert!(matches!(found.status, InstallStatus::Installed { .. }));
    #[cfg(not(feature = "cli"))]
    let _ = (&found.status, InstallStatus::NotFound);

    let target =
        ProvisionTarget::shared_agents().with_home_override(home.path());
    let bundle = ProvisionBundle::new("blk-nested")
        .with_skill(SkillSpec::inline("s", "d", "b"));
    dock.provision(&target, &bundle).unwrap();
    assert_eq!(
        dock.check_provision(&target, &bundle).unwrap(),
        ProvisionStatus::Ready
    );
    dock.unprovision(&target, "blk-nested").unwrap();

    #[cfg(feature = "cli")]
    {
        let profile = ai_dock::ProviderProfile::Cli {
            spec_id: "blk-test".into(),
            command_override: Some(stub.to_string_lossy().into_owned()),
            args_override: None,
            model: None,
            working_dir: None,
            extra_args: vec![],
            env: vec![],
        };

        let res = dock
            .dispatch(
                &profile,
                ai_dock::TaskDispatch::new("blk-task", "sys")
                    .with_input(ai_dock::TaskInput::text("hello")),
            )
            .expect("blocking dispatch inside tokio runtime");
        assert_eq!(res.text, "blocking ok");

        let speeds = dock.benchmark_models(
            &profile,
            &["m1".into(), "m2".into()],
            2,
            None,
            |_| {},
        );
        assert_eq!(speeds.len(), 2);
        assert!(speeds.iter().all(|s| s.ok));

        let conn = dock
            .test_connection_with_options(&profile, ProbeOptions::default())
            .expect("blocking test_connection_with_options");
        assert!(conn.ok);
        let disc = dock
            .discover_models_with_options(&profile, ProbeOptions::default())
            .expect("blocking discover_models_with_options");
        assert!(disc.note.is_some());
    }
}

#[test]
fn blocking_facade_works_inside_current_thread_tokio_runtime() {
    let dock = BlockingAiDock::new(AiRegistry::with_builtins().build())
        .expect("BlockingAiDock::new");

    #[cfg(feature = "cli")]
    let bin_dir = TempDir::new().expect("bin dir");
    #[cfg(feature = "cli")]
    let stub = common::write_mock_executable(
        bin_dir.path(),
        "ai-dock-ct-cli",
        "echo 'ct blocking ok'",
        "echo ct blocking ok",
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current_thread runtime");

    rt.block_on(async {
        assert!(tokio::runtime::Handle::try_current().is_ok());

        #[cfg(feature = "cli")]
        {
            let profile = ai_dock::ProviderProfile::Cli {
                spec_id: "custom".into(),
                command_override: Some(stub.to_string_lossy().into_owned()),
                args_override: None,
                model: None,
                working_dir: None,
                extra_args: vec![],
                env: vec![],
            };

            let res = dock
                .dispatch(
                    &profile,
                    ai_dock::TaskDispatch::new("ct-task", "sys")
                        .with_input(ai_dock::TaskInput::text("hi")),
                )
                .expect("blocking dispatch inside current_thread runtime");
            assert_eq!(res.text, "ct blocking ok");

            let speeds = dock.benchmark_models(
                &profile,
                &["m1".into(), "m2".into()],
                2,
                None,
                |_| {},
            );
            assert_eq!(speeds.len(), 2);
            assert!(speeds.iter().all(|s| s.ok));
        }

        let _ = &dock;
    });
}
