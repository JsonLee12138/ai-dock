# `ai-dock`

> **Unified Rust AI runtime dock for client applications** — converging **ADK** (in-process HTTP & agent runtime), **ACP** (Agent Client Protocol over JSON-RPC 2.0 stdio), and **Headless Coding CLIs** behind a single async/blocking interface with **isolated task dispatch**, **local tool detection**, **atomic MCP & Skills provisioning**, and **custom API gateway presets**.

[![Crates.io](https://img.shields.io/crates/v/ai-dock.svg)](https://crates.io/crates/ai-dock)
[![docs.rs](https://docs.rs/ai-dock/badge.svg)](https://docs.rs/ai-dock)
[![CI](https://github.com/JsonLee12138/ai-dock/actions/workflows/ci.yml/badge.svg)](https://github.com/JsonLee12138/ai-dock/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Rust 1.100.1+](https://img.shields.io/badge/rust-1.100.1%2B-orange.svg)

**English** | [简体中文](https://github.com/JsonLee12138/ai-dock/blob/main/README.zh-CN.md)

---

## 1. Purpose & Non-Goals

`ai-dock` is a client-side Rust SDK for desktop apps, TUIs, and CLIs that integrate AI capabilities. Whether an end user selects a **Cloud / Self-Hosted LLM API** (OpenAI, Anthropic, Google Gemini, OpenAI-compatible relays, Ollama), a **local coding CLI** (Claude Code, Codex CLI, Gemini CLI, Kimi, Qwen, OpenCode, etc.), or an **ACP protocol agent** (WorkBuddy, Trae, Antigravity, Codex ACP, Claude Agent ACP, etc.), your host application drives them all through one unified API.

### Explicit Boundaries (Non-Goals)

1. **Zero hard-coded business prompts**: Prompts and system instructions are always supplied by the caller in `TaskDispatch`. `ai-dock` ships no product copy or built-in system prompts.
2. **Zero private cloud lock-in**: Authentication flows, billing, quotas, and proprietary backends remain outside the crate; host apps register any number of built-in gateways cleanly via `ApiPreset` + composable hooks.
3. **No duplicate LLM transport stacks**: API protocols and embedded agent orchestration are built directly on **`adk-* 3.0.0`** (`adk-core`, `adk-model`, `adk-agent`, `adk-runner`, `adk-skill`, `adk-tool`), and ACP speaks **`agent-client-protocol 5.9.0`**.
4. **No forced persistence schema**: Credentials, SQLite databases, TOML/JSON app settings, and OS keychains stay owned by the host application and are passed at runtime as `ProviderProfile`.

---

## 2. Installation & Cargo Features

```toml
[dependencies]
# Default: enables all three first-class runtimes (adk + cli + acp)
ai-dock = "0.1"

# Minimal build: CLI runtime + blocking facade only (zero HTTP/TLS dependencies)
# ai-dock = { version = "0.1", default-features = false, features = ["cli", "blocking"] }

# Full desktop client setup: adds external ADK MCP toolsets + sync facade (e.g. for GPUI)
# ai-dock = { version = "0.1", features = ["adk-mcp", "blocking"] }
```

### Feature Matrix

| Feature | Default | Core Stack | Purpose |
| --- | :---: | --- | --- |
| `adk` | ✅ | `adk-core/model/agent/runner/session/skill/tool = "3.0.0"` | Embedded ADK agent runtime for OpenAI, Anthropic, Gemini & compatible endpoints, progressive `SKILL.md` skills, in-process Rust tools, and heterogeneous subagents |
| `adk-mcp` | ❌ | `adk-tool/mcp` + `http-transport` | Enables external stdio / Streamable HTTP Model Context Protocol (MCP) servers on ADK dispatches |
| `cli` | ✅ | Pure Rust `std` (zero async/HTTP deps) | 20+ built-in CLI specs, cross-platform installation probing, enhanced PATH lookup, Windows npm `.cmd` shim unwrapping (`CREATE_NO_WINDOW`), and ephemeral MCP injection |
| `acp` | ✅ | `agent-client-protocol = "5.9.0"` + `tokio` | 19+ built-in ACP agents, configurable `OneShot` / `Persistent` sessions, `PermissionPolicy` gating, and native `mcpServers` injection |
| `blocking` | ❌ | `tokio` (`OnceLock` shared runtime) | Provides `BlockingAiDock` synchronous facade with nested `block_on` deadlock protection for GPUI and non-Tokio hosts |

> **Pure-Rust TLS & Tri-Platform Parity**: Pure-Rust `rustls` by default (no `openssl-sys` or C `-sys` dependencies required) with symmetrical **macOS / Linux / Windows** support.

---

## 3. 5-Minute Quick Start (`AiRegistry` + `AiDock`)

Build an `AiRegistry` on startup with built-in CLI, ACP, and API protocol presets plus your app's own gateways or custom tool definitions, then construct a reusable `AiDock`:

```rust
use ai_dock::{AiDock, AiRegistry, ApiPreset, ApiProtocol};

#[tokio::main]
async fn main() -> Result<(), ai_dock::AiError> {
    let registry = AiRegistry::with_builtins()
        // Optional: include common provider templates (DeepSeek, Moonshot, Qwen, Zhipu, OpenRouter, Ollama, etc.)
        .with_common_api_presets()
        // Register app-specific or enterprise API gateways (register as many as needed)
        .register_api_preset(
            ApiPreset::new("corp-gateway", "Enterprise AI Gateway", ApiProtocol::OpenAi)
                .with_base_url("https://llm.corp.internal/v1")
                .with_default_header("X-App-Client", "my-desktop-app"),
        )
        // Optionally extend with custom CLI / ACP tool definitions
        // .register_cli_spec(my_cli_spec)
        // .register_acp_spec(my_acp_spec)
        .build();

    let dock = AiDock::new(registry)?;

    // Detect locally installed CLI tools and ACP agents
    let cli_tools = dock.detect_cli_tools(Default::default()).await;
    let acp_agents = dock.detect_acp_agents(Default::default()).await;
    println!("cli={} acp={}", cli_tools.len(), acp_agents.len());

    Ok(())
}
```

---

## 4. Custom Built-in & Multi-Profile API Gateways

`ai-dock` separates static endpoint definitions (`ApiPreset`) from runtime user selections (`ProviderProfile::AdkApi`), allowing multiple built-in gateways and user-configured custom endpoints side by side.

### Lightweight Config Preset

```rust
use ai_dock::{ApiPreset, ApiProtocol};

let deepseek = ApiPreset::new("corp-deepseek", "Internal DeepSeek", ApiProtocol::OpenAi)
    .with_base_url("https://deepseek.corp.internal/v1")
    .with_default_model("deepseek-chat")
    .with_env_api_key("CORP_DEEPSEEK_KEY")
    .with_default_header("X-Tenant", "engineering");

let claude_proxy = ApiPreset::new("corp-claude", "Internal Claude Proxy", ApiProtocol::Anthropic)
    .with_base_url("https://anthropic-gw.corp.internal")
    .with_allow_insecure_http(false);
```

### Cloud / Enterprise Gateway Hooks (`ApiAuth` + `ApiRequestHook` + `ApiProbeHooks`)

When an app-hosted gateway requires **dynamic JWT + 401 refresh replay**, **quota pre-checks**, **custom headers**, **non-billable probe endpoints**, or **custom SSE stage events**, inject composable hooks on `ApiPreset` (or supply `with_custom_llm_factory(Arc<dyn CustomLlmFactory>)` for bespoke `adk_core::Llm` implementations):

```rust
use std::sync::Arc;
use ai_dock::{
    AiDock, AiError, AiEvent, AiRegistry, AiStage, ApiAuth, ApiCallContext,
    ApiPreset, ApiProbeHooks, ApiProtocol, ApiRequestContext, ApiRequestHook,
    AuthContext, DiscoveredModel, ModelSpeedResult, TaskResult,
};
use http::{HeaderMap, HeaderValue};

// Implement ApiAuth, ApiRequestHook, and ApiProbeHooks, then attach to ApiPreset:
let my_cloud_preset = ApiPreset::new("my-cloud", "My App Cloud AI", ApiProtocol::OpenAi)
    .with_base_url("https://api.my-app.example/v1")
    .with_locked_endpoint(true)
    .with_requires_api_key(false)
    .with_auth(my_auth)
    .with_request_hook(my_request_hook)
    .with_probe_hooks(my_probe_hooks);
```

### Multiple Runtime Custom Profiles (`ProviderProfile::AdkApi`)

```rust
use ai_dock::{ApiProtocol, ProviderProfile};

let my_openai = ProviderProfile::AdkApi {
    preset_id: "openai".into(),
    protocol_override: None,
    base_url_override: None,
    api_key: Some("sk-...".into()),
    model: Some("gpt-5.2".into()),
    extra_headers: vec![],
};

let my_custom_relay = ProviderProfile::AdkApi {
    preset_id: "custom".into(),
    protocol_override: Some(ApiProtocol::Anthropic),
    base_url_override: Some("https://relay.example.com".into()),
    api_key: Some("sk-relay-...".into()),
    model: Some("claude-sonnet-4-6".into()),
    extra_headers: vec![("X-Custom-Source".into(), "desktop".into())],
};
```

---

## 5. Built-in CLI & ACP Agent Support

### 5.1 Headless CLI Specs (`20+` built-ins + `custom`)

- **Global**: `claude` (Claude Code), `codex` (OpenAI Codex CLI), `gemini` (Gemini CLI), `agy` (Antigravity CLI), `opencode` (OpenCode), `pi` (Pi Coding Agent), `copilot` (GitHub Copilot CLI), `cursor` (`agent` / `cursor-agent`), `kiro` (`kiro-cli`), `goose` (Goose), `amp` (Sourcegraph Amp), `droid` (Factory Droid), `auggie` (Augment Auggie), `aider` (Aider)
- **China ecosystem**: `kimi` (Moonshot Kimi Code CLI), `qwen` (Alibaba Qwen Code), `codebuddy` (Tencent CodeBuddy / WorkBuddy), `qoder` (Alibaba Qoder CLI), `trae` (ByteDance Trae CLI), `iflow` (iFlow CLI)
- **Extensible**: `custom` profile + `AiRegistryBuilder::register_cli_spec(...)`

### 5.2 ACP Agents (`19+` built-ins over JSON-RPC 2.0 stdio + `custom`)

- **Native ACP**: `agy`, `gemini`, `workbuddy` / `codebuddy`, `trae`, `kimi`, `qwen`, `qoder`, `iflow`, `opencode`, `copilot`, `cursor`, `kiro`, `goose`, `cline`, `auggie`, `vibe`
- **Adapter-backed ACP**: `codex` (`codex-acp` / `npx @agentclientprotocol/codex-acp`), `claude` (`claude-agent-acp` / `npx @agentclientprotocol/claude-agent-acp`), `pi` (`pi-acp`)
- **Extensible**: `custom` profile + `AiRegistryBuilder::register_acp_spec(...)`

---

## 6. Local Installation Detection

Automatically probes an enhanced cross-platform `PATH` (macOS Homebrew, Linux `~/.local/bin`, `~/.cargo/bin`, Linuxbrew, Windows `%APPDATA%\npm` + `.exe`/`.cmd`/`.bat`, unwrapping npm `.cmd`/`.bat` shims directly to `node.exe`, and applying `CREATE_NO_WINDOW` on Windows):

```rust
use ai_dock::{DetectOptions, InstallStatus};

let opts = DetectOptions {
    check_version: true,
    concurrency: 6,
    ..Default::default()
};

for report in dock.detect_cli_tools(opts.clone()).await {
    match &report.status {
        InstallStatus::Installed { path, version } => {
            println!("[CLI OK] {} @ {} ({:?})", report.display_name, path.display(), version);
        }
        InstallStatus::NotFound | InstallStatus::NeedsAdapter { .. } => {}
    }
}

for report in dock.detect_acp_agents(opts).await {
    match &report.status {
        InstallStatus::Installed { path, version } => {
            println!("[ACP OK] {} @ {} ({:?})", report.display_name, path.display(), version);
        }
        InstallStatus::NeedsAdapter { cli_path, adapter_hint } => {
            println!("[ACP Needs Adapter] {} ({}): {}", report.display_name, cli_path.display(), adapter_hint);
        }
        InstallStatus::NotFound => {}
    }
}
```

---

## 7. Atomic MCP & Skills Provisioning (`EnvProvisioner`)

Avoid cold-start flags or manually editing user configs: `EnvProvisioner` performs idempotent, hash-verified provisioning into target tool configs under a strict `app_namespace` (for example `"my-app__my-tools"`), never overwriting user-owned MCP entries or unrelated skills:

- Supports JSON `mcpServers`, Codex TOML `[mcp_servers.*]`, OpenCode JSON, and [`agentskills.io`](https://agentskills.io) `SKILL.md` directories (`~/.agents/skills/` and tool-specific directories).
- Supports `check_provision`, `provision`, and clean namespaced `unprovision`.

```rust
use ai_dock::{
    McpServerSpec, ProvisionBundle, ProvisionStatus, ProvisionTarget, SkillSpec,
};

let bundle = ProvisionBundle::new("my-app")
    .with_mcp_server(McpServerSpec::stdio(
        "my-app-tools",
        "/usr/local/bin/my-app-mcp",
        ["--read-only"],
    ))
    .with_skill(SkillSpec::from_dir("./assets/skills/code-audit")?);

let target = ProvisionTarget::acp("workbuddy"); // or ProvisionTarget::cli("claude")

match dock.check_provision(&target, &bundle).await? {
    ProvisionStatus::Ready => println!("Already provisioned"),
    ProvisionStatus::Outdated | ProvisionStatus::Missing => {
        let receipt = dock.provision(&target, &bundle).await?;
        println!("Provisioned: {:?}", receipt.modified_paths);
    }
}

dock.unprovision(&target, "my-app").await?;
```

---

## 8. Isolated Task Dispatch (`TaskDispatch`)

Every run is modeled as an **isolated task dispatch** (`IsolationPolicy::Isolated` by default) so each task only sees its explicit instructions, MCP servers, skills, and subagents:

```rust
use std::time::Duration;
use ai_dock::{
    AiEvent, CancelToken, CapabilityPolicy, IsolationPolicy, McpServerSpec,
    PermissionPolicy, ProviderProfile, SessionMode, SkillSpec, SubagentSpec,
    SubagentTarget, TaskDispatch, TaskInput,
};

let cancel = CancelToken::new();

let task = TaskDispatch::new(
    "code-audit",
    "You are a read-only architecture auditor. Return structured JSON findings.",
)
.with_input(TaskInput::text("Audit module boundaries under ./crates/core."))
.with_isolation(IsolationPolicy::Isolated)
.with_mcp_server(McpServerSpec::stdio("my-app-tools", "/usr/local/bin/my-app-mcp", ["--read-only"]))
.with_skill(SkillSpec::from_dir("./skills/safety-rules")?)
.with_subagent(
    SubagentSpec::new(
        "git-auditor",
        "Check uncommitted git risks",
        "Inspect git status and return JSON.",
    )
    .with_target(SubagentTarget::Inherit)
    .with_isolation(IsolationPolicy::Isolated),
)
.with_permissions(PermissionPolicy::DenyAll)
.with_session_mode(SessionMode::OneShot)
.with_capability_policy(CapabilityPolicy::BestEffort)
.with_timeout(Duration::from_secs(180))
.with_cancel(cancel.clone())
.with_on_event(|ev| match ev {
    AiEvent::Stage(stage) => println!("[stage] {stage:?}"),
    AiEvent::ThinkingDelta(d) | AiEvent::TextDelta(d) => print!("{d}"),
    AiEvent::ToolCall { name, status } => println!("[tool] {name}: {status:?}"),
});

let profile = ProviderProfile::Acp {
    spec_id: "workbuddy".into(),
    command_override: None,
    args_override: None,
    model: None,
    session_mode_override: Some(SessionMode::Persistent {
        session_key: "main-panel".into(),
        idle_timeout: Some(Duration::from_secs(600)),
    }),
    permission_policy_override: None,
};

let result = dock.dispatch(&profile, task).await?;
println!("model={} tool_calls={}\n{}", result.model, result.tool_calls_made, result.text);
```

---

## 9. Connectivity Checks, Model Discovery & Concurrent Benchmarking

```rust
let conn = dock.test_connection(&profile).await?;
println!("status: {}", conn.summary);

let discovery = dock.discover_models(&profile).await?;
let model_ids: Vec<String> = discovery.models.iter().map(|m| m.id.clone()).collect();

let speed_results = dock
    .benchmark_models(&profile, &model_ids, 4, Some(&cancel), |res| {
        println!("{} -> ok={} ({} ms): {}", res.model, res.ok, res.elapsed_ms, res.detail);
    })
    .await;
```

---

## 10. Synchronous Facade for Desktop / Non-Tokio Hosts (`BlockingAiDock`)

Enable `features = ["blocking"]` to drive `ai-dock` cleanly from synchronous UI threads or worker pools (such as GPUI) without manually managing a Tokio runtime:

```rust
use ai_dock::{AiRegistry, BlockingAiDock};

let dock = BlockingAiDock::new(AiRegistry::with_builtins().build())?;
let cli_tools = dock.detect_cli_tools(Default::default());
let result = dock.dispatch(&profile, task)?;
```

---

## 11. Runtime Capability Matrix

| Capability | ① **ADK Runtime** (`adk-* 3.0.0`) | ② **ACP Runtime** (`agent-client-protocol 5.9.0`) | ③ **Headless CLI Runtime** |
| --- | --- | --- | --- |
| **Prompt & Instructions** | Native `LlmAgent` instruction + content | Native `session/prompt` | Flag template or `stdin` |
| **MCP (stdio / HTTP)** | Native `adk-tool::McpToolset` (`adk-mcp`) | Native `session/new.mcpServers` + `EnvProvisioner` | Ephemeral `--mcp-config` (where supported) or `EnvProvisioner` |
| **In-Process Rust Tools** | Native zero-overhead `FunctionTool` | Rejected (`Strict`) or warned/skipped (`BestEffort`) | Rejected (`Strict`) or warned/skipped (`BestEffort`) |
| **Skills (`SKILL.md`)** | Native `adk-skill` progressive disclosure | Native skill blocks / context + `EnvProvisioner` | Context injection + `EnvProvisioner` |
| **Subagents** | Native `AgentTool` (supports cross-runtime delegation) | Controlled via pre-provisioned MCP/Skills | Controlled via pre-provisioned MCP/Skills |
| **Isolation** | Strict per-task agent scope | Fresh `session/new` + controlled `cwd` | CLI isolation flags (`--bare` / `--ephemeral` / `--no-session`) |
| **Permissions** | Tool allowlists & hooks | Protocol `session/request_permission` interception | Read-only / sandbox flags per CLI |
| **Sessions** | `OneShot` / `Persistent` | `OneShot` / `Persistent` pooled subprocesses | `OneShot` |
| **Local Detection & Provision** | N/A | Binary + adapter probing & MCP/Skills sync | Binary/version probing & MCP/Skills sync |

---

## License

Licensed under the [MIT License](LICENSE).
