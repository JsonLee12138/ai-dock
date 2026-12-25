//! README §7: Namespace-isolated, hash-incremental MCP & Skills provisioning.

use std::fs;

use ai_dock::{
    AiDock, AiError, AiRegistry, McpServerSpec, ProvisionBundle,
    ProvisionStatus, ProvisionTarget, SkillSpec,
};
use tempfile::TempDir;

fn write_sample_skill_dir(root: &std::path::Path, name: &str) {
    fs::create_dir_all(root.join("references")).expect("mkdir references");
    fs::create_dir_all(root.join("scripts")).expect("mkdir scripts");
    let skill_md = format!(
        "---\nname: {name}\ndescription: Audit architecture boundaries\n\
         allowed-tools: read_file, list_dir\n---\n\n\
         # Code Audit\n\nFollow read-only inspection rules.\n"
    );
    fs::write(root.join("SKILL.md"), skill_md).expect("write SKILL.md");
    fs::write(
        root.join("references").join("guide.md"),
        "Reference guide body\n",
    )
    .expect("write guide.md");
    fs::write(root.join("scripts").join("check.sh"), "echo ok\n")
        .expect("write check.sh");
}

#[tokio::test]
async fn standard_json_targets_preserve_user_entries_and_reconcile_updates() {
    let home = TempDir::new().expect("temp home");
    let skill_src = TempDir::new().expect("skill src");
    write_sample_skill_dir(skill_src.path(), "code-audit");

    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    // Pre-seed user configuration in `~/.claude.json` and another namespace.
    let claude_json_path = home.path().join(".claude.json");
    fs::write(
        &claude_json_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "theme": "dark",
            "mcpServers": {
                "user-custom": {
                    "command": "/usr/bin/user-mcp",
                    "args": ["--safe"]
                },
                "other-app__keep-me": {
                    "command": "/usr/bin/other-mcp",
                    "args": []
                }
            }
        }))
        .unwrap(),
    )
    .expect("seed .claude.json");

    let bundle_v1 = ProvisionBundle::new("my-app")
        .with_mcp_server(
            McpServerSpec::stdio(
                "my-app-tools",
                "/usr/local/bin/my-app-mcp",
                ["--read-only"],
            )
            .with_env("DEMO_MODE", "ro"),
        )
        .with_mcp_server(
            McpServerSpec::http("my-app-remote", "https://mcp.example.com/sse")
                .with_header("X-Client", "my-app"),
        )
        .with_skill(
            SkillSpec::from_dir(skill_src.path()).expect("SkillSpec::from_dir"),
        );

    let target = ProvisionTarget::cli("claude").with_home_override(home.path());

    assert_eq!(
        dock.check_provision(&target, &bundle_v1).await.unwrap(),
        ProvisionStatus::Missing
    );

    let r1 = dock.provision(&target, &bundle_v1).await.unwrap();
    assert!(!r1.skipped_unchanged);
    assert_ne!(r1.modified_paths.len(), 0);

    assert_eq!(
        dock.check_provision(&target, &bundle_v1).await.unwrap(),
        ProvisionStatus::Ready
    );

    // Verify user entries and extra fields are preserved alongside namespaced keys.
    let claude_val: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&claude_json_path).expect("read .claude.json"),
    )
    .expect("parse .claude.json");
    assert_eq!(claude_val["theme"], "dark");
    assert!(claude_val["mcpServers"]["user-custom"].is_object());
    assert!(claude_val["mcpServers"]["other-app__keep-me"].is_object());
    assert_eq!(
        claude_val["mcpServers"]["my-app__my-app-tools"]["command"],
        "/usr/local/bin/my-app-mcp"
    );
    assert!(claude_val["mcpServers"]["my-app__my-app-remote"].is_object());

    // Verify skill directory and bundled resource materialized cleanly.
    let installed_skill = home
        .path()
        .join(".claude")
        .join("skills")
        .join("my-app-code-audit");
    assert!(installed_skill.join("SKILL.md").is_file());
    assert!(
        installed_skill
            .join("references")
            .join("guide.md")
            .is_file()
    );

    // Idempotent second call skips disk writes.
    let r2 = dock.provision(&target, &bundle_v1).await.unwrap();
    assert!(r2.skipped_unchanged);
    assert_eq!(r2.modified_paths.len(), 0);
    assert_eq!(r2.removed_paths.len(), 0);

    // External deletion of a managed skill file marks status Outdated.
    fs::remove_file(installed_skill.join("SKILL.md"))
        .expect("remove managed SKILL.md");
    assert_eq!(
        dock.check_provision(&target, &bundle_v1).await.unwrap(),
        ProvisionStatus::Outdated
    );

    // Update bundle: remove `my-app-remote` and replace skill with inline skill.
    let bundle_v2 = ProvisionBundle::new("my-app")
        .with_mcp_server(McpServerSpec::stdio(
            "my-app-tools",
            "/usr/local/bin/my-app-mcp",
            ["--read-only"],
        ))
        .with_skill(SkillSpec::inline(
            "inline-rule",
            "Inline safety check",
            "# Safety\nNever mutate files.",
        ));

    assert_eq!(
        dock.check_provision(&target, &bundle_v2).await.unwrap(),
        ProvisionStatus::Outdated
    );

    let r3 = dock.provision(&target, &bundle_v2).await.unwrap();
    assert!(!r3.skipped_unchanged);
    assert!(
        !installed_skill.exists(),
        "stale skill directory should be removed on update"
    );
    assert!(
        home.path()
            .join(".claude")
            .join("skills")
            .join("my-app-inline-rule")
            .join("SKILL.md")
            .is_file()
    );
    let claude_after_v2: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&claude_json_path).unwrap())
            .unwrap();
    assert!(
        claude_after_v2["mcpServers"]
            .get("my-app__my-app-remote")
            .is_none()
    );
    assert!(claude_after_v2["mcpServers"]["user-custom"].is_object());
    assert_eq!(
        dock.check_provision(&target, &bundle_v2).await.unwrap(),
        ProvisionStatus::Ready
    );

    // Unprovision removes only `my-app` artifacts.
    let unprov = dock.unprovision(&target, "my-app").await.unwrap();
    assert_ne!(unprov.removed_paths.len(), 0);
    assert_eq!(
        dock.check_provision(&target, &bundle_v2).await.unwrap(),
        ProvisionStatus::Missing
    );
    let claude_after_unprov: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&claude_json_path).unwrap())
            .unwrap();
    assert!(claude_after_unprov["mcpServers"]["user-custom"].is_object());
    assert!(
        claude_after_unprov["mcpServers"]["other-app__keep-me"].is_object()
    );
    assert!(
        claude_after_unprov["mcpServers"]
            .get("my-app__my-app-tools")
            .is_none()
    );

    // Verify other JSON/TOML targets (`gemini`, `codebuddy`, `workbuddy`, `trae`, `kimi`).
    for (target, expected_file) in [
        (
            ProvisionTarget::cli("gemini").with_home_override(home.path()),
            home.path().join(".gemini").join("settings.json"),
        ),
        (
            ProvisionTarget::cli("codebuddy").with_home_override(home.path()),
            home.path().join(".codebuddy").join(".mcp.json"),
        ),
        (
            ProvisionTarget::acp("workbuddy").with_home_override(home.path()),
            home.path().join(".workbuddy").join("mcp.json"),
        ),
        (
            ProvisionTarget::cli("trae").with_home_override(home.path()),
            home.path().join(".trae").join("traecli.toml"),
        ),
        (
            ProvisionTarget::cli("kimi").with_home_override(home.path()),
            home.path().join(".kimi-code").join("mcp.json"),
        ),
        (
            ProvisionTarget::cli("qodercli").with_home_override(home.path()),
            home.path().join(".qoder").join("settings.json"),
        ),
        (
            ProvisionTarget::cli("kiro").with_home_override(home.path()),
            home.path().join(".kiro").join("settings").join("mcp.json"),
        ),
    ] {
        dock.provision(&target, &bundle_v2).await.unwrap();
        assert!(
            expected_file.is_file(),
            "missing provisioned file: {}",
            expected_file.display()
        );
        dock.unprovision(&target, "my-app").await.unwrap();
    }
}

#[tokio::test]
async fn codex_toml_preserves_comments_and_user_tables() {
    let home = TempDir::new().expect("temp home");
    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&codex_dir).expect("mkdir .codex");
    let config_toml = codex_dir.join("config.toml");
    let original_toml = r#"# Top-level Codex user comment
model = "gpt-5.2"

# Keep user MCP server untouched
[mcp_servers.user_existing]
command = "/usr/local/bin/user-srv"
args = ["--stdio"]
"#;
    fs::write(&config_toml, original_toml).expect("seed config.toml");

    let bundle = ProvisionBundle::new("my-app")
        .with_mcp_server(McpServerSpec::stdio(
            "app-tools",
            "/opt/bin/app-mcp",
            ["--ro"],
        ))
        .with_skill(SkillSpec::inline("audit", "Audit skill", "Audit body"));

    let target = ProvisionTarget::cli("codex").with_home_override(home.path());
    dock.provision(&target, &bundle).await.unwrap();

    let updated = fs::read_to_string(&config_toml).expect("read config.toml");
    assert!(updated.contains("# Top-level Codex user comment"));
    assert!(updated.contains("# Keep user MCP server untouched"));
    let doc: toml_edit::DocumentMut =
        updated.parse().expect("valid TOML after provision");
    assert_eq!(doc["model"].as_str(), Some("gpt-5.2"));
    assert_eq!(
        doc["mcp_servers"]["user_existing"]["command"].as_str(),
        Some("/usr/local/bin/user-srv")
    );
    assert_eq!(
        doc["mcp_servers"]["my-app__app-tools"]["command"].as_str(),
        Some("/opt/bin/app-mcp")
    );
    assert!(
        home.path()
            .join(".codex")
            .join("skills")
            .join("my-app-audit")
            .join("SKILL.md")
            .is_file()
    );

    dock.unprovision(&target, "my-app").await.unwrap();
    let after_unprov =
        fs::read_to_string(&config_toml).expect("read after unprovision");
    assert!(after_unprov.contains("# Top-level Codex user comment"));
    assert!(after_unprov.contains("# Keep user MCP server untouched"));
    let doc_after: toml_edit::DocumentMut = after_unprov.parse().unwrap();
    assert!(doc_after["mcp_servers"].get("user_existing").is_some());
    assert!(doc_after["mcp_servers"].get("my-app__app-tools").is_none());
}

#[tokio::test]
async fn opencode_shared_agents_and_project_agents_lifecycle() {
    let home = TempDir::new().expect("temp home");
    let project = TempDir::new().expect("temp project");
    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    let opencode_cfg = home
        .path()
        .join(".config")
        .join("opencode")
        .join("opencode.json");
    fs::create_dir_all(opencode_cfg.parent().unwrap()).unwrap();
    fs::write(
        &opencode_cfg,
        serde_json::to_string_pretty(&serde_json::json!({
            "mcp": {
                "servers": {
                    "user-oc": {
                        "type": "local",
                        "command": ["user-oc-bin"]
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let bundle = ProvisionBundle::new("my-app")
        .with_mcp_server(McpServerSpec::stdio(
            "oc-tools",
            "/usr/local/bin/oc-mcp",
            ["--ro"],
        ))
        .with_skill(SkillSpec::inline("oc-skill", "Desc", "Body"));

    let oc_target =
        ProvisionTarget::cli("opencode").with_home_override(home.path());
    dock.provision(&oc_target, &bundle).await.unwrap();

    let oc_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&opencode_cfg).unwrap())
            .unwrap();
    assert!(oc_json["mcp"]["servers"]["user-oc"].is_object());
    assert_eq!(
        oc_json["mcp"]["servers"]["my-app__oc-tools"]["type"],
        "local"
    );
    assert!(
        oc_json["mcp"]["servers"]["my-app__oc-tools"]
            .get("enabled")
            .is_none()
    );

    dock.unprovision(&oc_target, "my-app").await.unwrap();
    let oc_after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&opencode_cfg).unwrap())
            .unwrap();
    assert!(oc_after["mcp"]["servers"]["user-oc"].is_object());
    assert!(oc_after["mcp"]["servers"].get("my-app__oc-tools").is_none());

    // shared_agents: writes skills and emits warning when mcp_servers non-empty.
    let shared_target =
        ProvisionTarget::shared_agents().with_home_override(home.path());
    let shared_receipt = dock.provision(&shared_target, &bundle).await.unwrap();
    assert_ne!(shared_receipt.warnings.len(), 0);
    assert!(
        home.path()
            .join(".agents")
            .join("skills")
            .join("my-app-oc-skill")
            .join("SKILL.md")
            .is_file()
    );
    dock.unprovision(&shared_target, "my-app").await.unwrap();

    // project_agents: writes `<root>/.agents/skills/` and `<root>/.mcp.json`.
    let project_target = ProvisionTarget::project_agents(project.path())
        .with_home_override(home.path());
    dock.provision(&project_target, &bundle).await.unwrap();
    assert!(
        project
            .path()
            .join(".agents")
            .join("skills")
            .join("my-app-oc-skill")
            .join("SKILL.md")
            .is_file()
    );
    assert!(project.path().join(".mcp.json").is_file());
    dock.unprovision(&project_target, "my-app").await.unwrap();
}

#[tokio::test]
async fn rejects_invalid_identifiers_and_unknown_specs() {
    let home = TempDir::new().expect("temp home");
    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    let target = ProvisionTarget::cli("claude").with_home_override(home.path());

    for bad_ns in [
        "",
        "   ",
        " lead",
        "../escape",
        "bad/ns",
        "bad\\ns",
        "bad\0ns",
    ] {
        let bundle = ProvisionBundle::new(bad_ns);
        let err = dock.provision(&target, &bundle).await.unwrap_err();
        assert!(
            matches!(err, AiError::InvalidConfig(_)),
            "expected InvalidConfig for {bad_ns:?}, got {err:?}"
        );
        let unprov_err = dock.unprovision(&target, bad_ns).await.unwrap_err();
        assert!(
            matches!(unprov_err, AiError::InvalidConfig(_)),
            "expected InvalidConfig on unprovision for {bad_ns:?}, got {unprov_err:?}"
        );
    }

    let bad_skill_bundle = ProvisionBundle::new("good-app")
        .with_skill(SkillSpec::inline("../bad-skill", "desc", "body"));
    let err = dock
        .provision(&target, &bad_skill_bundle)
        .await
        .unwrap_err();
    assert!(matches!(err, AiError::InvalidConfig(_)));

    let bad_skill_dir = TempDir::new().expect("bad skill dir");
    fs::write(
        bad_skill_dir.path().join("SKILL.md"),
        "---\nname: ../escape\ndescription: Bad\n---\nBody\n",
    )
    .expect("write bad SKILL.md");
    assert!(matches!(
        SkillSpec::from_dir(bad_skill_dir.path()),
        Err(AiError::InvalidConfig(_))
    ));

    let bad_mcp_bundle = ProvisionBundle::new("good-app").with_mcp_server(
        McpServerSpec::stdio("bad/server", "cmd", Vec::<String>::new()),
    );
    let err = dock.provision(&target, &bad_mcp_bundle).await.unwrap_err();
    assert!(matches!(err, AiError::InvalidConfig(_)));

    let bad_dots_mcp = ProvisionBundle::new("good-app").with_mcp_server(
        McpServerSpec::stdio("bad..name", "cmd", Vec::<String>::new()),
    );
    assert!(matches!(
        dock.check_provision(&target, &bad_dots_mcp).await,
        Err(AiError::InvalidConfig(_))
    ));

    let unknown_target = ProvisionTarget::cli("definitely-unknown-cli")
        .with_home_override(home.path());
    let valid_bundle = ProvisionBundle::new("good-app");
    let err = dock
        .check_provision(&unknown_target, &valid_bundle)
        .await
        .unwrap_err();
    assert!(matches!(err, AiError::UnknownSpec(_)));
}

#[tokio::test]
async fn shrink_to_empty_corrupt_configs_and_prefix_namespace_isolation() {
    let home = TempDir::new().expect("temp home");
    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    let claude_target =
        ProvisionTarget::cli("claude").with_home_override(home.path());
    let codex_target =
        ProvisionTarget::cli("codex").with_home_override(home.path());

    // 1. Shrinking a provisioned bundle to empty cleans MCP keys & skill dirs
    let full = ProvisionBundle::new("shrink-app")
        .with_mcp_server(McpServerSpec::stdio(
            "srv",
            "/usr/bin/srv",
            Vec::<String>::new(),
        ))
        .with_skill(SkillSpec::inline("sk", "desc", "body"));
    dock.provision(&claude_target, &full).await.unwrap();
    dock.provision(&codex_target, &full).await.unwrap();

    let empty = ProvisionBundle::new("shrink-app");
    assert_eq!(
        dock.check_provision(&claude_target, &empty).await.unwrap(),
        ProvisionStatus::Outdated
    );
    let r_c = dock.provision(&claude_target, &empty).await.unwrap();
    let r_x = dock.provision(&codex_target, &empty).await.unwrap();
    assert!(!r_c.skipped_unchanged);
    assert!(!r_x.skipped_unchanged);
    assert_eq!(
        dock.check_provision(&claude_target, &empty).await.unwrap(),
        ProvisionStatus::Ready
    );
    assert_eq!(
        dock.check_provision(&codex_target, &empty).await.unwrap(),
        ProvisionStatus::Ready
    );
    assert!(!home.path().join(".claude/skills/shrink-app-sk").exists());
    let claude_cfg: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(home.path().join(".claude.json")).unwrap(),
    )
    .unwrap();
    assert!(claude_cfg["mcpServers"].get("shrink-app__srv").is_none());

    // 2. Skill resource traversal attempts are rejected
    for bad_res in ["../x", "/etc/passwd", "\\win\\x", "SKILL.md", "a\0b"] {
        let mut sk = SkillSpec::inline("ok-skill", "desc", "body");
        sk.resources.push((bad_res.into(), "data".into()));
        let bad_bundle = ProvisionBundle::new("ns").with_skill(sk);
        let err = dock
            .provision(&claude_target, &bad_bundle)
            .await
            .unwrap_err();
        assert!(
            matches!(err, AiError::InvalidConfig(_)),
            "expected InvalidConfig for {bad_res:?}, got {err:?}"
        );
    }

    // 3. Corrupt JSON / TOML configs fail safely with AiError::Provision
    let corrupt_home = TempDir::new().expect("corrupt home");
    fs::create_dir_all(corrupt_home.path().join(".codex")).unwrap();
    fs::write(
        corrupt_home.path().join(".codex/config.toml"),
        "broken = [toml",
    )
    .unwrap();
    fs::write(corrupt_home.path().join(".claude.json"), "{broken json")
        .unwrap();
    let corrupt_codex =
        ProvisionTarget::cli("codex").with_home_override(corrupt_home.path());
    let corrupt_claude =
        ProvisionTarget::cli("claude").with_home_override(corrupt_home.path());
    assert!(matches!(
        dock.provision(&corrupt_codex, &full).await,
        Err(AiError::Provision(_))
    ));
    assert!(matches!(
        dock.provision(&corrupt_claude, &full).await,
        Err(AiError::Provision(_))
    ));

    // 4. Cross-namespace prefix collision: unprovisioning `app` must NEVER
    //    delete `app__sub` artifacts if `app__sub` is a valid namespace.
    let iso_home = TempDir::new().expect("iso home");
    let iso_target =
        ProvisionTarget::cli("claude").with_home_override(iso_home.path());
    let b_app = ProvisionBundle::new("app").with_mcp_server(
        McpServerSpec::stdio("s1", "/usr/bin/s1", Vec::<String>::new()),
    );
    let b_sub = ProvisionBundle::new("app__sub").with_mcp_server(
        McpServerSpec::stdio("s2", "/usr/bin/s2", Vec::<String>::new()),
    );
    dock.provision(&iso_target, &b_app).await.unwrap();
    if dock.provision(&iso_target, &b_sub).await.is_ok() {
        dock.unprovision(&iso_target, "app").await.unwrap();
        assert_eq!(
            dock.check_provision(&iso_target, &b_sub).await.unwrap(),
            ProvisionStatus::Ready,
            "unprovisioning `app` must not delete sibling `app__sub` entries"
        );

        // Fallback mode (when `app`'s manifest is missing) must also preserve `app__sub`.
        dock.provision(&iso_target, &b_app).await.unwrap();
        let app_manifest = iso_home
            .path()
            .join(".ai-dock/manifests/cli-claude-app.json");
        fs::remove_file(&app_manifest).expect("remove app manifest");
        dock.unprovision(&iso_target, "app").await.unwrap();
        assert_eq!(
            dock.check_provision(&iso_target, &b_sub).await.unwrap(),
            ProvisionStatus::Ready,
            "fallback unprovision of `app` must not delete sibling `app__sub`"
        );
    }
}
