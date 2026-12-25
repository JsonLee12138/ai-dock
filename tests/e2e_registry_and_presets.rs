//! README §3, §4.A, §4.C, §5: Registry, built-in CLI/ACP matrices, custom
//! API presets, and secret-redacting `ProviderProfile` checks.

use ai_dock::{
    AcpLaunchKind, AcpSpec, AiDock, AiRegistry, ApiPreset, ApiProtocol,
    CliOutputFormat, CliPromptMode, CliSpec, McpServerSpec, ProviderProfile,
    RuntimeKind, TaskDispatch,
};

#[test]
fn builtins_and_common_presets_cover_all_documented_specs() {
    let registry = AiRegistry::with_builtins()
        .with_common_api_presets()
        .register_api_preset(
            ApiPreset::new(
                "corp-gateway",
                "Enterprise AI Gateway",
                ApiProtocol::OpenAi,
            )
            .with_base_url("https://llm.corp.internal/v1")
            .with_default_header("X-App-Client", "my-desktop-app"),
        )
        .register_api_preset(
            ApiPreset::new(
                "corp-deepseek",
                "Corp DeepSeek",
                ApiProtocol::OpenAi,
            )
            .with_base_url("https://deepseek.corp.internal/v1")
            .with_default_model("deepseek-chat")
            .with_env_api_key("CORP_DEEPSEEK_KEY")
            .with_default_header("X-Tenant", "engineering"),
        )
        .register_api_preset(
            ApiPreset::new(
                "corp-claude",
                "Corp Claude Proxy",
                ApiProtocol::Anthropic,
            )
            .with_base_url("https://anthropic-gw.corp.internal")
            .with_allow_insecure_http(false),
        )
        .register_cli_spec(
            CliSpec::new("my-custom-cli", "My Custom CLI", "my-custom-cli")
                .with_alias("mcc")
                .with_prompt_mode(CliPromptMode::Flag("-p".into()))
                .with_output_format(CliOutputFormat::PlainText),
        )
        .register_acp_spec(
            AcpSpec::new("my-custom-acp", "My Custom ACP", "my-custom-acp")
                .with_alias("mca")
                .with_default_args(["--acp"])
                .with_launch_kind(AcpLaunchKind::UserSpec),
        )
        .build();

    // Official + common + custom API presets
    for expected_preset in [
        "openai",
        "anthropic",
        "gemini",
        "custom",
        "deepseek",
        "moonshot",
        "qwen",
        "zhipu",
        "minimax",
        "bytedance",
        "baidu",
        "openrouter",
        "ollama",
        "xai",
        "groq",
        "corp-gateway",
        "corp-deepseek",
        "corp-claude",
    ] {
        assert!(
            registry.api_preset(expected_preset).is_some(),
            "missing API preset: {expected_preset}"
        );
    }

    let corp_gw = registry.api_preset("corp-gateway").unwrap();
    assert_eq!(corp_gw.meta().protocol, ApiProtocol::OpenAi);
    assert_eq!(
        corp_gw.meta().base_url.as_deref(),
        Some("https://llm.corp.internal/v1")
    );
    assert!(
        corp_gw
            .meta()
            .default_headers
            .contains(&("X-App-Client".into(), "my-desktop-app".into()))
    );

    let corp_claude = registry.api_preset("corp-claude").unwrap();
    assert_eq!(corp_claude.meta().protocol, ApiProtocol::Anthropic);
    assert!(!corp_claude.meta().allow_insecure_http);

    let ollama = registry.api_preset("ollama").unwrap();
    assert!(!ollama.meta().requires_api_key);

    // Built-in domestic (6) + overseas (16) + custom (1) + registered custom
    let cli_ids = [
        ("kimi", true),
        ("qwen", true),
        ("codebuddy", true),
        ("qoder", true),
        ("trae", true),
        ("iflow", true),
        ("claude", false),
        ("codex", false),
        ("gemini", false),
        ("agy", false),
        ("opencode", false),
        ("pi", false),
        ("copilot", false),
        ("cursor", false),
        ("cline", false),
        ("kiro", false),
        ("goose", false),
        ("amp", false),
        ("droid", false),
        ("auggie", false),
        ("aider", false),
        ("vibe", false),
        ("custom", false),
    ];
    for (id, domestic) in cli_ids {
        let spec = registry
            .cli_spec(id)
            .unwrap_or_else(|| panic!("missing CLI spec: {id}"));
        assert_eq!(spec.id, id);
        assert_eq!(spec.is_domestic, domestic, "CLI domestic flag for {id}");
    }
    assert!(registry.cli_specs().len() >= 24);

    // CLI alias resolution
    assert_eq!(registry.cli_spec("workbuddy").unwrap().id, "codebuddy");
    assert_eq!(registry.cli_spec("qodercli").unwrap().id, "qoder");
    assert_eq!(registry.cli_spec("traecli").unwrap().id, "trae");
    assert_eq!(registry.cli_spec("mcc").unwrap().id, "my-custom-cli");

    // Built-in domestic (6) + overseas (15) + custom (1) + registered custom
    let acp_ids = [
        ("codebuddy", true),
        ("trae", true),
        ("kimi", true),
        ("qwen", true),
        ("qoder", true),
        ("iflow", true),
        ("agy", false),
        ("gemini", false),
        ("codex", false),
        ("claude", false),
        ("opencode", false),
        ("copilot", false),
        ("cursor", false),
        ("kiro", false),
        ("goose", false),
        ("cline", false),
        ("auggie", false),
        ("pi", false),
        ("vibe", false),
        ("droid", false),
        ("amp", false),
        ("custom", false),
    ];
    for (id, domestic) in acp_ids {
        let spec = registry
            .acp_spec(id)
            .unwrap_or_else(|| panic!("missing ACP spec: {id}"));
        assert_eq!(spec.id, id);
        assert_eq!(spec.is_domestic, domestic, "ACP domestic flag for {id}");
    }
    assert!(registry.acp_specs().len() >= 23);

    // ACP alias resolution & adapter classifications
    assert_eq!(registry.acp_spec("workbuddy").unwrap().id, "codebuddy");
    assert_eq!(registry.acp_spec("traecli").unwrap().id, "trae");
    assert_eq!(registry.acp_spec("qodercli").unwrap().id, "qoder");
    assert_eq!(registry.acp_spec("mca").unwrap().id, "my-custom-acp");

    assert!(matches!(
        registry.acp_spec("claude").unwrap().launch_kind,
        AcpLaunchKind::OfficialAdapter { .. }
    ));
    assert!(matches!(
        registry.acp_spec("codex").unwrap().launch_kind,
        AcpLaunchKind::OfficialAdapter { .. }
    ));
    assert!(matches!(
        registry.acp_spec("pi").unwrap().launch_kind,
        AcpLaunchKind::CommunityAdapter { .. }
    ));
    assert!(matches!(
        registry.acp_spec("kimi").unwrap().launch_kind,
        AcpLaunchKind::Native
    ));

    let dock = AiDock::new(registry).expect("AiDock::new");
    assert!(dock.registry().api_preset("corp-gateway").is_some());
}

#[test]
fn empty_registry_and_replacement_override_work() {
    let reg = AiRegistry::empty()
        .register_api_preset(ApiPreset::new(
            "alpha",
            "Alpha v1",
            ApiProtocol::OpenAi,
        ))
        .register_api_preset(
            ApiPreset::new("alpha", "Alpha v2", ApiProtocol::Anthropic)
                .with_base_url("https://alpha.example.com"),
        )
        .build();

    assert_eq!(reg.api_presets().len(), 1);
    assert_eq!(reg.cli_specs().len(), 0);
    assert_eq!(reg.acp_specs().len(), 0);
    let alpha = reg.api_preset("alpha").unwrap();
    assert_eq!(alpha.meta().display_name, "Alpha v2");
    assert_eq!(alpha.meta().protocol, ApiProtocol::Anthropic);
}

#[test]
fn multiple_runtime_profiles_and_secret_redaction_in_debug() {
    let secret_one = "sk-secret-openai-9999";
    let secret_two = "sk-relay-secret-8888";
    let bearer_header = "Bearer super-secret-jwt-7777";

    let my_openai = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: None,
        api_key: Some(secret_one.into()),
        model: Some("gpt-5.2".into()),
        extra_headers: vec![],
    };

    let my_custom_relay = ProviderProfile::AdkApi {
        preset_id: "custom".into(),
        protocol_override: Some(ApiProtocol::Anthropic),
        base_url_override: Some("https://relay.example.com".into()),
        api_key: Some(secret_two.into()),
        model: Some("claude-sonnet-4-6".into()),
        extra_headers: vec![
            ("X-Custom-Source".into(), "desktop".into()),
            ("Authorization".into(), bearer_header.into()),
            ("x-api-key".into(), "secret-x-api-key".into()),
        ],
    };

    assert_eq!(my_openai.runtime_kind(), RuntimeKind::AdkApi);
    assert_eq!(my_custom_relay.runtime_kind(), RuntimeKind::AdkApi);

    let dbg_one = format!("{my_openai:?}");
    let dbg_two = format!("{my_custom_relay:?}");

    assert!(!dbg_one.contains(secret_one), "api_key leaked: {dbg_one}");
    assert!(!dbg_two.contains(secret_two), "api_key leaked: {dbg_two}");
    assert!(
        !dbg_two.contains("super-secret-jwt-7777"),
        "Authorization header leaked: {dbg_two}"
    );
    assert!(
        !dbg_two.contains("secret-x-api-key"),
        "x-api-key header leaked: {dbg_two}"
    );
    assert!(dbg_two.contains("desktop"));

    assert_eq!(ApiProtocol::OpenAi.id(), "openai");
    assert_eq!(
        ApiProtocol::from_id("Anthropic"),
        Some(ApiProtocol::Anthropic)
    );
    assert_eq!(ApiProtocol::from_id("google"), Some(ApiProtocol::Gemini));
    assert!(
        ApiProtocol::Gemini
            .default_base_url()
            .starts_with("https://")
    );
}

#[test]
fn mcp_preset_and_task_dispatch_debug_redacts_secrets() {
    let http_auth = "Bearer mcp-http-secret-111";
    let http_x_api = "mcp-x-api-secret-222";
    let stdio_env_secret = "stdio-env-secret-333";
    let stdio_auth_secret = "Bearer stdio-auth-secret-444";
    let preset_auth = "Bearer preset-auth-secret-555";
    let preset_x_api = "preset-xapi-secret-666";

    let mcp_http = McpServerSpec::http("remote-mcp", "https://mcp.example.com")
        .with_header("Authorization", http_auth)
        .with_header("x-api-key", http_x_api)
        .with_header("X-Client", "desktop");
    let mcp_stdio = McpServerSpec::stdio("local-mcp", "mcp-bin", ["--ro"])
        .with_env("API_KEY", stdio_env_secret)
        .with_env("Authorization", stdio_auth_secret)
        .with_env("APP_MODE", "ro");

    let preset = ApiPreset::new("secret-gw", "Secret GW", ApiProtocol::OpenAi)
        .with_default_header("Authorization", preset_auth)
        .with_default_header("x-api-key", preset_x_api)
        .with_default_header("X-Tenant", "eng");

    let task = TaskDispatch::new("audit", "sys")
        .with_mcp_server(mcp_http.clone())
        .with_mcp_server(mcp_stdio.clone());

    let dbg_http = format!("{mcp_http:?}");
    let dbg_stdio = format!("{mcp_stdio:?}");
    let dbg_preset = format!("{preset:?}");
    let dbg_meta = format!("{:?}", preset.meta());
    let dbg_task = format!("{task:?}");

    for (label, text, secrets) in [
        (
            "McpServerSpec::StreamableHttp",
            &dbg_http,
            &[http_auth, http_x_api][..],
        ),
        (
            "McpServerSpec::Stdio",
            &dbg_stdio,
            &[stdio_env_secret, stdio_auth_secret][..],
        ),
        ("ApiPreset", &dbg_preset, &[preset_auth, preset_x_api][..]),
        ("PresetMeta", &dbg_meta, &[preset_auth, preset_x_api][..]),
        (
            "TaskDispatch",
            &dbg_task,
            &[http_auth, http_x_api, stdio_env_secret, stdio_auth_secret][..],
        ),
    ] {
        for secret in secrets {
            assert!(
                !text.contains(secret),
                "{label} Debug leaked secret {secret:?}: {text}"
            );
        }
    }
    assert!(dbg_http.contains("desktop"));
    assert!(dbg_meta.contains("eng"));
}
