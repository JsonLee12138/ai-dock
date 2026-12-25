//! `[HOLDOUT]` verification tests for `.test-cases/provision-and-tool-specs.md`.
//!
//! Covers `[TC-026]` and `[TC-027]` (`[TC-025]` lives as a pure unit test in
//! `src/provision.rs`).

use std::fs;
use std::path::{Path, PathBuf};

use ai_dock::{
    AiDock, AiRegistry, McpServerSpec, ProvisionBundle, ProvisionStatus,
    ProvisionTarget,
};
use tempfile::TempDir;

fn goose_config_path(home: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        home.join("AppData")
            .join("Roaming")
            .join("Block")
            .join("goose")
            .join("config")
            .join("config.yaml")
    }
    #[cfg(not(windows))]
    {
        home.join(".config").join("goose").join("config.yaml")
    }
}

/// `[TC-026]` `[HOLDOUT]` Cross-namespace prefix isolation (`app` vs `app__sub`)
/// for both `vibe` (`[[mcp_servers]]` TOML) and `goose` (`extensions:` YAML),
/// with and without manifest present.
#[tokio::test]
async fn tc_026_vibe_and_goose_cross_namespace_prefix_isolation() {
    let dock = AiDock::new(AiRegistry::with_builtins().build()).unwrap();

    for (label, target_base, manifest_prefix, seed_rel, seed_body) in [
        (
            "vibe",
            ProvisionTarget::acp("vibe"),
            "acp-vibe",
            PathBuf::from(".vibe/config.toml"),
            "[[mcp_servers]]\nname = \"user_keep\"\ntransport = \"stdio\"\ncommand = \"/bin/u\"\n",
        ),
        (
            "goose",
            ProvisionTarget::cli("goose"),
            "cli-goose",
            goose_config_path(Path::new("")),
            "extensions:\n  user_keep:\n    name: user_keep\n    type: stdio\n    enabled: true\n    cmd: \"/bin/u\"\n    args: []\n",
        ),
    ] {
        let home = TempDir::new().unwrap();
        let cfg_path = home.path().join(&seed_rel);
        fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        fs::write(&cfg_path, seed_body).unwrap();

        let target = target_base.with_home_override(home.path());
        let b_app = ProvisionBundle::new("app").with_mcp_server(
            McpServerSpec::stdio("s1", "/usr/bin/s1", Vec::<String>::new()),
        );
        let b_sub = ProvisionBundle::new("app__sub").with_mcp_server(
            McpServerSpec::stdio("s2", "/usr/bin/s2", Vec::<String>::new()),
        );

        dock.provision(&target, &b_app).await.unwrap();
        dock.provision(&target, &b_sub).await.unwrap();

        // 1. Unprovision with manifest present
        dock.unprovision(&target, "app").await.unwrap();
        assert_eq!(
            dock.check_provision(&target, &b_sub).await.unwrap(),
            ProvisionStatus::Ready,
            "{label}: app__sub must stay Ready after manifest unprovision of app"
        );
        let raw_mid = fs::read_to_string(&cfg_path).unwrap();
        assert!(
            raw_mid.contains("user_keep"),
            "{label}: user_keep preserved"
        );
        assert!(!raw_mid.contains("app__s1"), "{label}: app__s1 removed");

        // 2. Unprovision in fallback mode (when `app` manifest is deleted)
        dock.provision(&target, &b_app).await.unwrap();
        let app_manifest = home
            .path()
            .join(".ai-dock/manifests")
            .join(format!("{manifest_prefix}-app.json"));
        fs::remove_file(&app_manifest).unwrap();
        dock.unprovision(&target, "app").await.unwrap();
        assert_eq!(
            dock.check_provision(&target, &b_sub).await.unwrap(),
            ProvisionStatus::Ready,
            "{label}: app__sub must stay Ready after fallback unprovision of app"
        );
        let raw_after = fs::read_to_string(&cfg_path).unwrap();
        assert!(
            raw_after.contains("user_keep"),
            "{label}: user_keep preserved after fallback"
        );
        assert!(
            !raw_after.contains("app__s1"),
            "{label}: app__s1 removed after fallback"
        );
    }
}

/// `[TC-027]` `[HOLDOUT]` Goose YAML special characters in args/env/headers do
/// not inject extra top-level or extension YAML keys, and cleanly round-trip.
#[tokio::test]
async fn tc_027_goose_yaml_special_chars_prevent_injection() {
    let home = TempDir::new().unwrap();
    let dock = AiDock::new(AiRegistry::with_builtins().build()).unwrap();
    let target = ProvisionTarget::cli("goose").with_home_override(home.path());

    let bundle = ProvisionBundle::new("sec")
        .with_mcp_server(
            McpServerSpec::stdio(
                "cli",
                "/bin/tool",
                ["arg: #1", "line1\nevil_key: injected", "quote\"val"],
            )
            .with_env("TRICKY", "a: b # c\nevil_env: 1"),
        )
        .with_mcp_server(
            McpServerSpec::http("api", "https://mcp.example.com/mcp?a=1&b=2#x")
                .with_header("X-Evil", "v: 1\ninjected_top: true"),
        );

    dock.provision(&target, &bundle).await.unwrap();
    assert_eq!(
        dock.check_provision(&target, &bundle).await.unwrap(),
        ProvisionStatus::Ready
    );

    let cfg_path = goose_config_path(home.path());
    let yaml = fs::read_to_string(&cfg_path).unwrap();
    // No unescaped injected top-level keys
    for line in yaml.lines() {
        assert!(
            !line.starts_with("evil_key:")
                && !line.starts_with("evil_env:")
                && !line.starts_with("injected_top:"),
            "YAML injection detected in line: {line}"
        );
    }
    assert!(yaml.contains(r#""line1\nevil_key: injected""#));
    assert!(yaml.contains(r#""a: b # c\nevil_env: 1""#));
    assert!(yaml.contains(r#""v: 1\ninjected_top: true""#));

    dock.unprovision(&target, "sec").await.unwrap();
    assert_eq!(
        dock.check_provision(&target, &bundle).await.unwrap(),
        ProvisionStatus::Missing
    );
    let after = fs::read_to_string(&cfg_path).unwrap();
    assert!(!after.contains("sec__cli:"));
    assert!(!after.contains("sec__api:"));
}
