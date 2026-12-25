//! QA acceptance tests for `.test-cases/provision-and-tool-specs.md`.
//!
//! Covers visible approved cases `[TC-001]` through `[TC-024]`.
//! `[HOLDOUT]` cases (`TC-025`–`TC-027`) are intentionally excluded.

use std::fs;
use std::path::{Path, PathBuf};

use ai_dock::{
    AiDock, AiError, AiRegistry, CliOutputFormat, CliPromptMode,
    IsolationPolicy, McpServerSpec, ProviderProfile, ProvisionBundle,
    ProvisionStatus, ProvisionTarget, SkillSpec, TaskDispatch, TaskInput,
};
use serde_json::Value;
use tempfile::TempDir;

fn new_dock() -> AiDock {
    AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new")
}

fn sample_bundle(ns: &str) -> ProvisionBundle {
    ProvisionBundle::new(ns)
        .with_mcp_server(
            McpServerSpec::stdio("tools", "/usr/local/bin/demo-mcp", ["--ro"])
                .with_env("MODE", "ro"),
        )
        .with_mcp_server(
            McpServerSpec::http("remote", "https://mcp.example.com/mcp")
                .with_header("Authorization", "Bearer tok-123"),
        )
        .with_skill(SkillSpec::inline("audit", "Audit workflow", "# Audit\n"))
}

fn read_json(path: &Path) -> Value {
    let raw = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| {
        panic!("invalid JSON in {}: {e}\n{raw}", path.display())
    })
}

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

/// `[TC-001]` `CodeBuddy` writes strictly to `~/.codebuddy/.mcp.json` and `~/.codebuddy/skills/`.
#[tokio::test]
async fn tc_001_codebuddy_writes_dot_mcp_json_and_skills() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let target =
        ProvisionTarget::cli("codebuddy").with_home_override(home.path());
    let bundle = sample_bundle("my-app");

    dock.provision(&target, &bundle).await.unwrap();

    let mcp_path = home.path().join(".codebuddy").join(".mcp.json");
    assert!(mcp_path.is_file(), "expected {}", mcp_path.display());
    assert!(
        !home
            .path()
            .join(".codebuddy")
            .join("settings.json")
            .exists(),
        "must not create ~/.codebuddy/settings.json"
    );

    let cfg = read_json(&mcp_path);
    assert_eq!(
        cfg["mcpServers"]["my-app__tools"]["command"],
        "/usr/local/bin/demo-mcp"
    );
    assert_eq!(cfg["mcpServers"]["my-app__tools"]["args"][0], "--ro");
    assert_eq!(cfg["mcpServers"]["my-app__tools"]["env"]["MODE"], "ro");
    assert_eq!(cfg["mcpServers"]["my-app__remote"]["type"], "http");
    assert_eq!(
        cfg["mcpServers"]["my-app__remote"]["url"],
        "https://mcp.example.com/mcp"
    );
    assert_eq!(
        cfg["mcpServers"]["my-app__remote"]["headers"]["Authorization"],
        "Bearer tok-123"
    );

    assert!(
        home.path()
            .join(".codebuddy/skills/my-app-audit/SKILL.md")
            .is_file()
    );
}

/// `[TC-002]` `CodeBuddy` ignores legacy `~/.codebuddy/settings.json` and `~/.codebuddy.json`.
#[tokio::test]
async fn tc_002_codebuddy_ignores_legacy_files_and_leaves_them_untouched() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();

    let legacy_settings = home.path().join(".codebuddy").join("settings.json");
    let legacy_root = home.path().join(".codebuddy.json");
    fs::create_dir_all(legacy_settings.parent().unwrap()).unwrap();
    let settings_bytes =
        br#"{"theme":"dark","mcpServers":{"legacy":{"command":"old"}}}"#;
    let root_bytes = br#"{"mcpServers":{"old_root":{"command":"old-root"}}}"#;
    fs::write(&legacy_settings, settings_bytes).unwrap();
    fs::write(&legacy_root, root_bytes).unwrap();

    let target =
        ProvisionTarget::cli("codebuddy").with_home_override(home.path());
    dock.provision(&target, &sample_bundle("ns")).await.unwrap();

    let mcp_path = home.path().join(".codebuddy").join(".mcp.json");
    assert!(mcp_path.is_file());
    let cfg = read_json(&mcp_path);
    assert!(cfg["mcpServers"]["ns__tools"].is_object());
    assert_eq!(fs::read(&legacy_settings).unwrap(), settings_bytes);
    assert_eq!(fs::read(&legacy_root).unwrap(), root_bytes);

    dock.unprovision(&target, "ns").await.unwrap();
    let after = read_json(&mcp_path);
    assert!(after["mcpServers"].get("ns__tools").is_none());
    assert_eq!(fs::read(&legacy_settings).unwrap(), settings_bytes);
    assert_eq!(fs::read(&legacy_root).unwrap(), root_bytes);
}

/// `[TC-003]` `WorkBuddy` uses `~/.workbuddy/mcp.json` and `~/.workbuddy/skills/` isolated from `.codebuddy`.
#[tokio::test]
async fn tc_003_workbuddy_uses_isolated_dot_workbuddy_paths() {
    let dock = new_dock();
    let bundle = sample_bundle("tuulik");

    for target_builder in [
        ProvisionTarget::app("workbuddy"),
        ProvisionTarget::acp("workbuddy"),
    ] {
        let home = TempDir::new().unwrap();
        let target = target_builder.with_home_override(home.path());
        dock.provision(&target, &bundle).await.unwrap();

        let mcp_path = home.path().join(".workbuddy").join("mcp.json");
        assert!(mcp_path.is_file(), "expected {}", mcp_path.display());
        let cfg = read_json(&mcp_path);
        assert_eq!(
            cfg["mcpServers"]["tuulik__tools"]["command"],
            "/usr/local/bin/demo-mcp"
        );
        assert!(
            home.path()
                .join(".workbuddy/skills/tuulik-audit/SKILL.md")
                .is_file()
        );
        assert!(
            !home.path().join(".codebuddy").exists(),
            "workbuddy must not create or touch ~/.codebuddy/"
        );
    }
}

/// `[TC-004]` `CodeBuddy` & `WorkBuddy` full check -> provision -> idempotent -> unprovision lifecycle.
#[tokio::test]
async fn tc_004_codebuddy_and_workbuddy_state_machine_lifecycle() {
    let dock = new_dock();
    let bundle = sample_bundle("app");

    for (label, target_base, mcp_rel, skill_rel) in [
        (
            "codebuddy",
            ProvisionTarget::cli("codebuddy"),
            ".codebuddy/.mcp.json",
            ".codebuddy/skills/app-audit/SKILL.md",
        ),
        (
            "workbuddy",
            ProvisionTarget::app("workbuddy"),
            ".workbuddy/mcp.json",
            ".workbuddy/skills/app-audit/SKILL.md",
        ),
    ] {
        let home = TempDir::new().unwrap();
        let mcp_path = home.path().join(mcp_rel);
        fs::create_dir_all(mcp_path.parent().unwrap()).unwrap();
        fs::write(
            &mcp_path,
            r#"{"mcpServers":{"user-owned":{"command":"/bin/user","args":[]}}}"#,
        )
        .unwrap();

        let target = target_base.with_home_override(home.path());
        assert_eq!(
            dock.check_provision(&target, &bundle).await.unwrap(),
            ProvisionStatus::Missing,
            "{label} initial status"
        );

        let r1 = dock.provision(&target, &bundle).await.unwrap();
        assert!(!r1.skipped_unchanged, "{label} first provision writes");
        assert!(home.path().join(skill_rel).is_file());
        assert_eq!(
            dock.check_provision(&target, &bundle).await.unwrap(),
            ProvisionStatus::Ready,
            "{label} ready after provision"
        );

        let r2 = dock.provision(&target, &bundle).await.unwrap();
        assert!(
            r2.skipped_unchanged,
            "{label} second provision is idempotent"
        );
        assert_eq!(r2.modified_paths, Vec::<PathBuf>::new());

        let unprov = dock.unprovision(&target, "app").await.unwrap();
        assert_ne!(unprov.removed_paths, Vec::<PathBuf>::new());
        assert!(!home.path().join(skill_rel).exists());
        assert_eq!(
            dock.check_provision(&target, &bundle).await.unwrap(),
            ProvisionStatus::Missing,
            "{label} missing after unprovision"
        );

        let after = read_json(&mcp_path);
        assert!(after["mcpServers"]["user-owned"].is_object());
        assert!(after["mcpServers"].get("app__tools").is_none());
        assert!(after["mcpServers"].get("app__remote").is_none());
    }
}

/// `[TC-005]` `agy` (Antigravity) writes to `~/.gemini/config/mcp_config.json` and `~/.gemini/config/skills/`.
#[tokio::test]
async fn tc_005_agy_writes_to_gemini_config_dir() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let target = ProvisionTarget::cli("agy").with_home_override(home.path());
    dock.provision(&target, &sample_bundle("ns")).await.unwrap();

    let mcp_path = home.path().join(".gemini/config/mcp_config.json");
    assert!(mcp_path.is_file(), "expected {}", mcp_path.display());
    assert!(!home.path().join(".gemini/antigravity").exists());

    let cfg = read_json(&mcp_path);
    assert_eq!(
        cfg["mcpServers"]["ns__remote"]["url"],
        "https://mcp.example.com/mcp"
    );
    assert_eq!(
        cfg["mcpServers"]["ns__remote"]["headers"]["Authorization"],
        "Bearer tok-123"
    );
    assert!(
        home.path()
            .join(".gemini/config/skills/ns-audit/SKILL.md")
            .is_file()
    );
}

/// `[TC-006]` `cline` writes to `~/.cline/data/settings/cline_mcp_settings.json` with `type: "streamableHttp"`.
#[tokio::test]
async fn tc_006_cline_path_and_streamable_http_type() {
    let dock = new_dock();
    for target_base in
        [ProvisionTarget::acp("cline"), ProvisionTarget::cli("cline")]
    {
        let home = TempDir::new().unwrap();
        let target = target_base.with_home_override(home.path());
        dock.provision(&target, &sample_bundle("ns")).await.unwrap();

        let mcp_path = home
            .path()
            .join(".cline/data/settings/cline_mcp_settings.json");
        assert!(mcp_path.is_file(), "expected {}", mcp_path.display());
        assert!(!home.path().join(".cline/mcp_settings.json").exists());

        let cfg = read_json(&mcp_path);
        assert_eq!(cfg["mcpServers"]["ns__remote"]["type"], "streamableHttp");
        assert_eq!(
            cfg["mcpServers"]["ns__remote"]["url"],
            "https://mcp.example.com/mcp"
        );
        assert!(
            home.path()
                .join(".cline/skills/ns-audit/SKILL.md")
                .is_file()
        );
    }
}

/// `[TC-007]` `gemini` and `qwen` use `httpUrl` (no `url` or `type`) for Streamable HTTP.
#[tokio::test]
async fn tc_007_gemini_and_qwen_use_http_url_field() {
    let dock = new_dock();
    for (spec_id, rel_path) in [
        ("gemini", ".gemini/settings.json"),
        ("qwen", ".qwen/settings.json"),
    ] {
        let home = TempDir::new().unwrap();
        let target =
            ProvisionTarget::cli(spec_id).with_home_override(home.path());
        dock.provision(&target, &sample_bundle("ns")).await.unwrap();

        let cfg = read_json(&home.path().join(rel_path));
        let remote = &cfg["mcpServers"]["ns__remote"];
        assert_eq!(
            remote["httpUrl"], "https://mcp.example.com/mcp",
            "{spec_id}"
        );
        assert_eq!(
            remote["headers"]["Authorization"], "Bearer tok-123",
            "{spec_id}"
        );
        assert!(
            remote.get("url").is_none(),
            "{spec_id} must not write `url`"
        );
        assert!(
            remote.get("type").is_none(),
            "{spec_id} must not write `type`"
        );
        assert_eq!(
            cfg["mcpServers"]["ns__tools"]["command"],
            "/usr/local/bin/demo-mcp"
        );
    }
}

/// `[TC-008]` `copilot` writes `type: "local"` / `"http"` and required `tools: ["*"]`.
#[tokio::test]
async fn tc_008_copilot_writes_type_and_tools_wildcard() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let target =
        ProvisionTarget::cli("copilot").with_home_override(home.path());
    dock.provision(&target, &sample_bundle("ns")).await.unwrap();

    let cfg = read_json(&home.path().join(".copilot/mcp-config.json"));
    let stdio = &cfg["mcpServers"]["ns__tools"];
    assert_eq!(stdio["type"], "local");
    assert_eq!(stdio["tools"], serde_json::json!(["*"]));
    assert_eq!(stdio["command"], "/usr/local/bin/demo-mcp");

    let remote = &cfg["mcpServers"]["ns__remote"];
    assert_eq!(remote["type"], "http");
    assert_eq!(remote["tools"], serde_json::json!(["*"]));
    assert_eq!(remote["url"], "https://mcp.example.com/mcp");
}

/// `[TC-009]` `opencode` V2 writes `mcp.servers.<name>` without `enabled` and prefers existing `.jsonc`.
#[tokio::test]
async fn tc_009_opencode_v2_schema_and_jsonc_preference() {
    let dock = new_dock();

    // Scenario A: empty directory creates opencode.json using V2 mcp.servers
    let home_a = TempDir::new().unwrap();
    let target_a =
        ProvisionTarget::cli("opencode").with_home_override(home_a.path());
    dock.provision(&target_a, &sample_bundle("ns"))
        .await
        .unwrap();

    let cfg_a =
        read_json(&home_a.path().join(".config/opencode/opencode.json"));
    let local_a = &cfg_a["mcp"]["servers"]["ns__tools"];
    assert_eq!(local_a["type"], "local");
    assert_eq!(
        local_a["command"],
        serde_json::json!(["/usr/local/bin/demo-mcp", "--ro"])
    );
    assert_eq!(local_a["environment"]["MODE"], "ro");
    assert!(local_a.get("enabled").is_none(), "V2 forbids `enabled`");
    let remote_a = &cfg_a["mcp"]["servers"]["ns__remote"];
    assert_eq!(remote_a["type"], "remote");
    assert_eq!(remote_a["url"], "https://mcp.example.com/mcp");
    assert!(remote_a.get("enabled").is_none(), "V2 forbids `enabled`");

    // Scenario B: existing opencode.jsonc with comments is read and updated
    let home_b = TempDir::new().unwrap();
    let jsonc_path = home_b.path().join(".config/opencode/opencode.jsonc");
    fs::create_dir_all(jsonc_path.parent().unwrap()).unwrap();
    fs::write(
        &jsonc_path,
        "{\n  // user comment\n  \"$schema\": \"https://opencode.ai/config.json\",\n  \"mcp\": {\n    \"servers\": {\n      \"user_srv\": { \"type\": \"remote\", \"url\": \"https://user.example/mcp\", },\n    },\n  },\n}\n",
    )
    .unwrap();
    let target_b =
        ProvisionTarget::cli("opencode").with_home_override(home_b.path());
    dock.provision(&target_b, &sample_bundle("ns"))
        .await
        .unwrap();

    assert!(
        !home_b
            .path()
            .join(".config/opencode/opencode.json")
            .exists()
    );
    let cfg_b = read_json(&jsonc_path);
    assert_eq!(cfg_b["$schema"], "https://opencode.ai/config.json");
    assert_eq!(
        cfg_b["mcp"]["servers"]["user_srv"]["url"],
        "https://user.example/mcp"
    );
    assert_eq!(cfg_b["mcp"]["servers"]["ns__tools"]["type"], "local");
    assert!(
        cfg_b["mcp"]["servers"]["ns__tools"]
            .get("enabled")
            .is_none()
    );
}

/// `[TC-010]` `opencode` V2 reconcile & unprovision preserve `$schema`, `mcp.timeout`, and user servers.
#[tokio::test]
async fn tc_010_opencode_v2_reconcile_and_unprovision() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let oc_path = home.path().join(".config/opencode/opencode.json");
    fs::create_dir_all(oc_path.parent().unwrap()).unwrap();
    fs::write(
        &oc_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "$schema": "https://opencode.ai/config.json",
            "mcp": {
                "timeout": { "startup": 10000 },
                "servers": {
                    "user_oc": { "type": "remote", "url": "https://keep.example/mcp" }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let target =
        ProvisionTarget::cli("opencode").with_home_override(home.path());
    let v1 = ProvisionBundle::new("app").with_mcp_server(McpServerSpec::stdio(
        "old_srv",
        "/bin/old",
        Vec::<String>::new(),
    ));
    dock.provision(&target, &v1).await.unwrap();

    let v2 = ProvisionBundle::new("app").with_mcp_server(McpServerSpec::stdio(
        "new_srv",
        "/bin/new",
        Vec::<String>::new(),
    ));
    dock.provision(&target, &v2).await.unwrap();

    let mid = read_json(&oc_path);
    assert!(mid["mcp"]["servers"].get("app__old_srv").is_none());
    assert!(mid["mcp"]["servers"]["app__new_srv"].is_object());
    assert!(mid["mcp"]["servers"]["user_oc"].is_object());
    assert_eq!(mid["mcp"]["timeout"]["startup"], 10000);
    assert_eq!(mid["$schema"], "https://opencode.ai/config.json");

    dock.unprovision(&target, "app").await.unwrap();
    let after = read_json(&oc_path);
    assert!(after["mcp"]["servers"].get("app__new_srv").is_none());
    assert!(after["mcp"]["servers"]["user_oc"].is_object());
    assert_eq!(after["mcp"]["timeout"]["startup"], 10000);
    assert_eq!(after["$schema"], "https://opencode.ai/config.json");
}

/// `[TC-011]` `kimi` writes strictly to `~/.kimi-code/` without falling back to legacy `~/.kimi/`.
#[tokio::test]
async fn tc_011_kimi_writes_strictly_to_kimi_code_dir() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();

    let legacy_kimi = home.path().join(".kimi/mcp.json");
    fs::create_dir_all(legacy_kimi.parent().unwrap()).unwrap();
    let legacy_bytes = br#"{"mcpServers":{"legacy":{"command":"old-kimi"}}}"#;
    fs::write(&legacy_kimi, legacy_bytes).unwrap();

    let target = ProvisionTarget::cli("kimi").with_home_override(home.path());
    dock.provision(&target, &sample_bundle("ns")).await.unwrap();

    let new_mcp = home.path().join(".kimi-code/mcp.json");
    assert!(new_mcp.is_file(), "expected {}", new_mcp.display());
    let cfg = read_json(&new_mcp);
    assert_eq!(
        cfg["mcpServers"]["ns__remote"]["url"],
        "https://mcp.example.com/mcp"
    );
    assert!(cfg["mcpServers"]["ns__remote"].get("type").is_none());
    assert!(
        home.path()
            .join(".kimi-code/skills/ns-audit/SKILL.md")
            .is_file()
    );
    assert_eq!(fs::read(&legacy_kimi).unwrap(), legacy_bytes);
}

/// `[TC-012]` `trae` / `traecli` writes TOML `~/.trae/traecli.toml` preserving comments and user entries.
#[tokio::test]
async fn tc_012_trae_writes_traecli_toml_and_preserves_comments() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let toml_path = home.path().join(".trae/traecli.toml");
    fs::create_dir_all(toml_path.parent().unwrap()).unwrap();
    fs::write(
        &toml_path,
        "# keep trae comment\nmodel = \"doubao\"\n\n[mcp_servers.user_trae]\ncommand = \"/bin/u\"\n",
    )
    .unwrap();

    let target =
        ProvisionTarget::cli("traecli").with_home_override(home.path());
    dock.provision(&target, &sample_bundle("ns")).await.unwrap();

    assert!(!home.path().join(".trae/settings.json").exists());
    let raw = fs::read_to_string(&toml_path).unwrap();
    assert!(raw.contains("# keep trae comment"));
    let doc: toml_edit::DocumentMut = raw.parse().unwrap();
    assert_eq!(
        doc["mcp_servers"]["user_trae"]["command"].as_str(),
        Some("/bin/u")
    );
    assert_eq!(
        doc["mcp_servers"]["ns__tools"]["command"].as_str(),
        Some("/usr/local/bin/demo-mcp")
    );
    assert_eq!(
        doc["mcp_servers"]["ns__remote"]["url"].as_str(),
        Some("https://mcp.example.com/mcp")
    );
    assert!(home.path().join(".trae/skills/ns-audit/SKILL.md").is_file());

    dock.unprovision(&target, "ns").await.unwrap();
    let after: toml_edit::DocumentMut =
        fs::read_to_string(&toml_path).unwrap().parse().unwrap();
    assert!(after["mcp_servers"].get("user_trae").is_some());
    assert!(after["mcp_servers"].get("ns__tools").is_none());
}

/// `[TC-013]` `pi` writes `~/.pi/agent/mcp.json` and `~/.pi/agent/skills/`.
#[tokio::test]
async fn tc_013_pi_writes_agent_subdir_mcp_and_skills() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let target = ProvisionTarget::cli("pi").with_home_override(home.path());
    dock.provision(&target, &sample_bundle("ns")).await.unwrap();

    let mcp_path = home.path().join(".pi/agent/mcp.json");
    assert!(mcp_path.is_file(), "expected {}", mcp_path.display());
    assert!(!home.path().join(".pi/skills").exists());

    let cfg = read_json(&mcp_path);
    assert_eq!(
        cfg["mcpServers"]["ns__tools"]["command"],
        "/usr/local/bin/demo-mcp"
    );
    assert_eq!(
        cfg["mcpServers"]["ns__remote"]["url"],
        "https://mcp.example.com/mcp"
    );
    assert!(
        cfg["mcpServers"]["ns__remote"].get("type").is_none(),
        "pi HTTP entry does not require type"
    );
    assert!(
        home.path()
            .join(".pi/agent/skills/ns-audit/SKILL.md")
            .is_file()
    );
}

/// `[TC-014]` `droid` writes `~/.factory/mcp.json` (with `type: "stdio"` / `"http"`) and `~/.factory/skills/`.
#[tokio::test]
async fn tc_014_droid_writes_factory_mcp_and_skills() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let target = ProvisionTarget::cli("droid").with_home_override(home.path());
    dock.provision(&target, &sample_bundle("ns")).await.unwrap();

    let cfg = read_json(&home.path().join(".factory/mcp.json"));
    assert_eq!(cfg["mcpServers"]["ns__tools"]["type"], "stdio");
    assert_eq!(
        cfg["mcpServers"]["ns__tools"]["command"],
        "/usr/local/bin/demo-mcp"
    );
    assert_eq!(cfg["mcpServers"]["ns__remote"]["type"], "http");
    assert_eq!(
        cfg["mcpServers"]["ns__remote"]["url"],
        "https://mcp.example.com/mcp"
    );
    assert!(
        home.path()
            .join(".factory/skills/ns-audit/SKILL.md")
            .is_file()
    );
}

/// `[TC-015]` `auggie` writes `~/.augment/settings.json` and `~/.augment/skills/`.
#[tokio::test]
async fn tc_015_auggie_writes_augment_settings_and_skills() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let target = ProvisionTarget::cli("auggie").with_home_override(home.path());
    dock.provision(&target, &sample_bundle("ns")).await.unwrap();

    let cfg = read_json(&home.path().join(".augment/settings.json"));
    assert_eq!(
        cfg["mcpServers"]["ns__tools"]["command"],
        "/usr/local/bin/demo-mcp"
    );
    assert_eq!(cfg["mcpServers"]["ns__remote"]["type"], "http");
    assert!(
        home.path()
            .join(".augment/skills/ns-audit/SKILL.md")
            .is_file()
    );
}

/// `[TC-016]` `amp` writes top-level `"amp.mcpServers"` in `~/.config/amp/settings.json` and `~/.config/agents/skills/`.
#[tokio::test]
async fn tc_016_amp_writes_amp_mcp_servers_and_config_agents_skills() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let settings_path = home.path().join(".config/amp/settings.json");
    fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    fs::write(&settings_path, r#"{"amp.theme":"dark"}"#).unwrap();

    let target = ProvisionTarget::cli("amp").with_home_override(home.path());
    dock.provision(&target, &sample_bundle("ns")).await.unwrap();

    let cfg = read_json(&settings_path);
    assert_eq!(cfg["amp.theme"], "dark");
    assert_eq!(
        cfg["amp.mcpServers"]["ns__tools"]["command"],
        "/usr/local/bin/demo-mcp"
    );
    assert_eq!(
        cfg["amp.mcpServers"]["ns__remote"]["url"],
        "https://mcp.example.com/mcp"
    );
    assert!(cfg["amp.mcpServers"]["ns__remote"].get("type").is_none());
    assert!(
        home.path()
            .join(".config/agents/skills/ns-audit/SKILL.md")
            .is_file()
    );
}

/// `[TC-017]` `goose` writes YAML `extensions:` in `config.yaml` and skills in `~/.agents/skills/`.
#[tokio::test]
async fn tc_017_goose_writes_yaml_extensions_and_agents_skills() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let cfg_path = goose_config_path(home.path());
    fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    fs::write(
        &cfg_path,
        "# goose header comment\nGOOSE_MODE: auto\nextensions:\n  user_ext:\n    name: user_ext\n    type: stdio\n    enabled: true\n    cmd: /bin/user\n    args: []\n",
    )
    .unwrap();

    let target = ProvisionTarget::cli("goose").with_home_override(home.path());
    let receipt = dock.provision(&target, &sample_bundle("ns")).await.unwrap();
    assert!(
        receipt.warnings.is_empty(),
        "unexpected goose warnings: {:?}",
        receipt.warnings
    );

    let yaml = fs::read_to_string(&cfg_path).unwrap();
    assert!(yaml.contains("# goose header comment"));
    assert!(yaml.contains("GOOSE_MODE: auto"));
    assert!(yaml.contains("user_ext:"));
    assert!(yaml.contains("ns__tools:"));
    assert!(yaml.contains("type: stdio"));
    assert!(yaml.contains("cmd: \"/usr/local/bin/demo-mcp\""));
    assert!(yaml.contains("ns__remote:"));
    assert!(yaml.contains("type: streamable_http"));
    assert!(yaml.contains("uri: \"https://mcp.example.com/mcp\""));
    assert!(
        home.path()
            .join(".agents/skills/ns-audit/SKILL.md")
            .is_file()
    );
    assert_eq!(
        dock.check_provision(&target, &sample_bundle("ns"))
            .await
            .unwrap(),
        ProvisionStatus::Ready
    );

    dock.unprovision(&target, "ns").await.unwrap();
    let after = fs::read_to_string(&cfg_path).unwrap();
    assert!(after.contains("user_ext:"));
    assert!(!after.contains("ns__tools:"));
    assert!(!after.contains("ns__remote:"));
}

/// `[TC-018]` `vibe` manages `[[mcp_servers]]` array-of-tables in `~/.vibe/config.toml` and `~/.vibe/skills/`.
#[tokio::test]
async fn tc_018_vibe_manages_toml_array_of_tables() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let cfg_path = home.path().join(".vibe/config.toml");
    fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    fs::write(
        &cfg_path,
        "# vibe config\n[[mcp_servers]]\nname = \"user_srv\"\ntransport = \"stdio\"\ncommand = \"/bin/u\"\n",
    )
    .unwrap();

    let target = ProvisionTarget::acp("vibe").with_home_override(home.path());
    dock.provision(&target, &sample_bundle("ns")).await.unwrap();

    let raw = fs::read_to_string(&cfg_path).unwrap();
    assert!(raw.contains("# vibe config"));
    let doc: toml_edit::DocumentMut = raw.parse().unwrap();
    let servers = doc["mcp_servers"].as_array_of_tables().unwrap();
    assert_eq!(servers.len(), 3);
    assert!(
        servers
            .iter()
            .any(|t| t["name"].as_str() == Some("user_srv"))
    );
    let stdio = servers
        .iter()
        .find(|t| t["name"].as_str() == Some("ns__tools"))
        .unwrap();
    assert_eq!(stdio["transport"].as_str(), Some("stdio"));
    assert_eq!(stdio["command"].as_str(), Some("/usr/local/bin/demo-mcp"));
    let remote = servers
        .iter()
        .find(|t| t["name"].as_str() == Some("ns__remote"))
        .unwrap();
    assert_eq!(remote["transport"].as_str(), Some("streamable-http"));
    assert_eq!(remote["url"].as_str(), Some("https://mcp.example.com/mcp"));
    assert!(home.path().join(".vibe/skills/ns-audit/SKILL.md").is_file());

    // Update bundle removes ns__remote and keeps user_srv + ns__tools
    let updated = ProvisionBundle::new("ns").with_mcp_server(
        McpServerSpec::stdio("tools", "/usr/local/bin/demo-mcp-v2", ["--ro"]),
    );
    dock.provision(&target, &updated).await.unwrap();
    let mid: toml_edit::DocumentMut =
        fs::read_to_string(&cfg_path).unwrap().parse().unwrap();
    let mid_servers = mid["mcp_servers"].as_array_of_tables().unwrap();
    assert_eq!(mid_servers.len(), 2);
    assert!(
        mid_servers
            .iter()
            .any(|t| t["name"].as_str() == Some("ns__tools")
                && t["command"].as_str() == Some("/usr/local/bin/demo-mcp-v2"))
    );

    dock.unprovision(&target, "ns").await.unwrap();
    let after: toml_edit::DocumentMut =
        fs::read_to_string(&cfg_path).unwrap().parse().unwrap();
    let after_servers = after["mcp_servers"].as_array_of_tables().unwrap();
    assert_eq!(after_servers.len(), 1);
    assert_eq!(
        after_servers.get(0).unwrap()["name"].as_str(),
        Some("user_srv")
    );
}

/// `[TC-019]` `aider` skips MCP/skills with warnings; `iflow` still writes and emits EOL migration warning.
#[tokio::test]
async fn tc_019_aider_skips_with_warnings_and_iflow_warns_eol() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let bundle = sample_bundle("ns");

    let aider_target =
        ProvisionTarget::cli("aider").with_home_override(home.path());
    let aider_receipt = dock.provision(&aider_target, &bundle).await.unwrap();
    assert!(
        aider_receipt.warnings.len() >= 2,
        "expected MCP + skills warnings for aider, got {:?}",
        aider_receipt.warnings
    );
    assert!(!home.path().join(".aider/skills").exists());

    let iflow_target =
        ProvisionTarget::cli("iflow").with_home_override(home.path());
    let iflow_receipt = dock.provision(&iflow_target, &bundle).await.unwrap();
    assert!(home.path().join(".iflow/settings.json").is_file());
    assert!(
        home.path()
            .join(".iflow/skills/ns-audit/SKILL.md")
            .is_file()
    );
    assert!(
        iflow_receipt
            .warnings
            .iter()
            .any(|w| w.contains("qoder") && w.contains("2026-04-17")),
        "expected EOL migration warning for iflow, got {:?}",
        iflow_receipt.warnings
    );
}

/// `[TC-020]` `SKILL.md` frontmatter `name` matches directory name and avoids double namespace prefix.
#[tokio::test]
async fn tc_020_skill_name_matches_dir_and_avoids_double_prefix() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let target = ProvisionTarget::cli("claude").with_home_override(home.path());

    for input_name in ["mail", "tuulik-mail"] {
        let bundle = ProvisionBundle::new("tuulik")
            .with_skill(SkillSpec::inline(input_name, "Mail skill", "Body"));
        dock.provision(&target, &bundle).await.unwrap();

        let expected_dir = home.path().join(".claude/skills/tuulik-mail");
        assert!(
            expected_dir.join("SKILL.md").is_file(),
            "input `{input_name}` should materialize at tuulik-mail"
        );
        assert!(
            !home
                .path()
                .join(".claude/skills/tuulik-tuulik-mail")
                .exists(),
            "must not produce double prefix tuulik-tuulik-mail"
        );
        let loaded = SkillSpec::from_dir(&expected_dir).unwrap();
        assert_eq!(loaded.name, "tuulik-mail");
    }
}

/// `[TC-021]` `SKILL.md` frontmatter safely YAML-escapes special characters and round-trips via `SkillSpec::from_dir`.
#[tokio::test]
async fn tc_021_skill_frontmatter_yaml_escapes_special_chars() {
    let home = TempDir::new().unwrap();
    let dock = new_dock();
    let target = ProvisionTarget::cli("claude").with_home_override(home.path());

    let tricky_desc = "Mail helper: handle #tags, \"quotes\", and\nsecond line";
    let bundle = ProvisionBundle::new("tuulik").with_skill(SkillSpec::inline(
        "esc",
        tricky_desc,
        "Body content",
    ));
    dock.provision(&target, &bundle).await.unwrap();

    let dir = home.path().join(".claude/skills/tuulik-esc");
    let loaded = SkillSpec::from_dir(&dir).unwrap();
    assert_eq!(loaded.name, "tuulik-esc");
    assert_eq!(loaded.description, tricky_desc);
}

/// `[TC-022]` JSONC configs with line comments, block comments, trailing commas, and `https://` strings parse cleanly.
#[tokio::test]
async fn tc_022_jsonc_configs_with_comments_and_trailing_commas() {
    let dock = new_dock();
    let jsonc = r#"{
  // line comment before mcpServers
  "mcpServers": {
    "existing": {
      /* block comment */
      "url": "https://example.com/mcp", // inline comment
    },
  },
}
"#;

    for (target_base, rel_path) in [
        (ProvisionTarget::cli("codebuddy"), ".codebuddy/.mcp.json"),
        (ProvisionTarget::app("workbuddy"), ".workbuddy/mcp.json"),
    ] {
        let home = TempDir::new().unwrap();
        let mcp_path = home.path().join(rel_path);
        fs::create_dir_all(mcp_path.parent().unwrap()).unwrap();
        fs::write(&mcp_path, jsonc).unwrap();

        let target = target_base.with_home_override(home.path());
        dock.provision(&target, &sample_bundle("ns")).await.unwrap();

        let cfg = read_json(&mcp_path);
        assert_eq!(
            cfg["mcpServers"]["existing"]["url"],
            "https://example.com/mcp"
        );
        assert_eq!(
            cfg["mcpServers"]["ns__tools"]["command"],
            "/usr/local/bin/demo-mcp"
        );
    }
}

/// `[TC-023]` Corrupt JSONC, TOML, and YAML configs fail with `AiError::Provision` without altering files.
#[tokio::test]
async fn tc_023_corrupt_configs_fail_safely_without_mutating_disk() {
    let dock = new_dock();
    let bundle = sample_bundle("ns");

    let h_json = TempDir::new().unwrap();
    let p_json = h_json.path().join(".codebuddy/.mcp.json");
    let h_trae = TempDir::new().unwrap();
    let p_trae = h_trae.path().join(".trae/traecli.toml");
    let h_vibe = TempDir::new().unwrap();
    let p_vibe = h_vibe.path().join(".vibe/config.toml");
    let h_goose = TempDir::new().unwrap();
    let p_goose = goose_config_path(h_goose.path());

    let entries = vec![
        (
            ProvisionTarget::cli("codebuddy").with_home_override(h_json.path()),
            p_json,
            "{ /* unclosed comment",
        ),
        (
            ProvisionTarget::cli("trae").with_home_override(h_trae.path()),
            p_trae,
            "broken = [toml",
        ),
        (
            ProvisionTarget::acp("vibe").with_home_override(h_vibe.path()),
            p_vibe,
            "mcp_servers = \"not-an-array\"",
        ),
        (
            ProvisionTarget::cli("goose").with_home_override(h_goose.path()),
            p_goose,
            "extensions: \"not-a-mapping\"\n",
        ),
    ];

    for (target, path, bad_content) in &entries {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bad_content).unwrap();
        let err = dock.provision(target, &bundle).await.unwrap_err();
        assert!(
            matches!(err, AiError::Provision(_)),
            "expected AiError::Provision for {}, got {err:?}",
            path.display()
        );
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            *bad_content,
            "corrupt file {} must remain unchanged",
            path.display()
        );
    }
}

/// `[TC-024]` Built-in CLI / ACP specs match latest official docs and `claude` passes `--strict-mcp-config`.
#[tokio::test]
async fn tc_024_builtin_cli_acp_specs_and_claude_strict_mcp_config() {
    let reg = AiRegistry::with_builtins().build();

    let trae_cli = reg.cli_spec("trae").unwrap();
    assert_eq!(trae_cli.executables[0], "traecli");
    assert_eq!(
        trae_cli.prompt_mode,
        CliPromptMode::SubcommandPositional("exec".into())
    );
    assert!(
        trae_cli
            .install_hint
            .as_deref()
            .unwrap_or("")
            .contains("trae.cn/trae-cli/install.sh")
    );

    let cursor_cli = reg.cli_spec("cursor").unwrap();
    assert_eq!(cursor_cli.executables[0], "cursor-agent");
    assert!(cursor_cli.executables.contains(&"agent".into()));

    let amp_cli = reg.cli_spec("amp").unwrap();
    assert_eq!(amp_cli.mcp_flag.as_deref(), Some("--mcp-config"));
    assert!(
        amp_cli
            .install_hint
            .as_deref()
            .unwrap_or("")
            .contains("@ampcode/cli")
    );

    let auggie_cli = reg.cli_spec("auggie").unwrap();
    assert_eq!(auggie_cli.mcp_flag.as_deref(), Some("--mcp-config"));

    let agy_cli = reg.cli_spec("agy").unwrap();
    assert_eq!(agy_cli.json_args, vec!["--output-format", "json"]);
    assert!(matches!(
        agy_cli.output_format,
        CliOutputFormat::JsonField(_)
    ));
    assert_eq!(agy_cli.read_only_args, vec!["--mode", "plan"]);

    let agy_acp = reg.acp_spec("agy").unwrap();
    assert!(agy_acp.executables.contains(&"antigravity".into()));

    assert!(reg.cli_spec("cline").is_some());
    assert!(reg.cli_spec("vibe").is_some());
    assert!(reg.acp_spec("droid").is_some());
    assert!(reg.acp_spec("amp").is_some());

    // Verify claude isolated dispatch with temp MCP passes `--strict-mcp-config`
    let bin_dir = TempDir::new().unwrap();
    #[cfg(unix)]
    let fake_claude = {
        use std::os::unix::fs::PermissionsExt as _;
        let p = bin_dir.path().join("claude");
        fs::write(&p, "#!/bin/sh\nprintf '%s\\n' \"$*\"\n").unwrap();
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        p
    };
    #[cfg(windows)]
    let fake_claude = {
        let p = bin_dir.path().join("claude.cmd");
        fs::write(&p, "@echo off\r\necho %*\r\n").unwrap();
        p
    };

    let dock = AiDock::new(reg).unwrap();
    let profile = ProviderProfile::Cli {
        spec_id: "claude".into(),
        command_override: Some(fake_claude.to_string_lossy().into_owned()),
        args_override: None,
        model: None,
        working_dir: None,
        extra_args: vec![],
        env: vec![],
    };
    let task = TaskDispatch::new("iso-check", "sys")
        .with_input(TaskInput::text("hi"))
        .with_isolation(IsolationPolicy::Isolated)
        .with_mcp_server(McpServerSpec::stdio(
            "demo",
            "/bin/demo",
            Vec::<String>::new(),
        ));
    let res = dock.dispatch(&profile, task).await.unwrap();
    assert!(
        res.text.contains("--mcp-config"),
        "expected --mcp-config in args: {}",
        res.text
    );
    assert!(
        res.text.contains("--strict-mcp-config"),
        "expected --strict-mcp-config in isolated claude args: {}",
        res.text
    );
}
