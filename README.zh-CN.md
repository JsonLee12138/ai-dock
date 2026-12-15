# `ai-dock`

> 客户端应用接入 AI 的统一扩展坞（Rust / MIT）——将 **ADK（API 智能体）**、**CLI**、**ACP** 收敛为三大平级一等公民运行时，聚焦**隔离的子任务派遣（Isolated Task Dispatch）**、**本地工具探测**、**MCP & Skills 本地环境预装同步**，以及**应用层多内置自定义 API Preset**。

[![Crates.io](https://img.shields.io/crates/v/ai-dock.svg)](https://crates.io/crates/ai-dock)
[![docs.rs](https://docs.rs/ai-dock/badge.svg)](https://docs.rs/ai-dock)
[![CI](https://github.com/JsonLee12138/ai-dock/actions/workflows/ci.yml/badge.svg)](https://github.com/JsonLee12138/ai-dock/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[English](README.md) | **简体中文**

---

## 1. 定位与边界（Non-Goals）

`ai-dock` 是一个面向桌面端、CLI、TUI 等客户端应用的通用 AI 接入基建包。无论终端用户选择的是**云端 / 私有 API**、**本地 AI CLI 工具**，还是 **ACP 协议代理**，宿主应用都可以用同一套 API 完成探测、环境预装、测速、与隔离任务派遣。

### 明确不做的事（边界约定）

1. **不内置任何业务提示词**：Prompt 与指令完全由调用方在 `TaskDispatch` 中传入，`ai-dock` 自身零业务文案或系统提示词。
2. **不内置任何私有 Cloud 业务**：例如计费、账号登录、试用额度、或某款产品的云端托管逻辑都不进入本包；应用层通过 `ApiPreset` 自行注册多个自定义内置网关。
3. **不重复引入 `genai`**：API 协议与本地智能体内核统一基于最新 **`adk-* = "3.0.0"`**（已内置 OpenAI / Anthropic / Gemini / OpenAI-Compatible），ACP 协议基于最新 **`agent-client-protocol = "5.9.0"`**。
4. **不接管业务持久化**：SQLite 表结构、TOML/JSON 配置文件、系统钥匙串凭据均由宿主应用自主管理，运行期组装为 `ProviderProfile` 传入即可。

---

## 2. Cargo 安装与 Feature 裁剪

```toml
[dependencies]
# 默认开启全套三大运行时：adk + cli + acp
ai-dock = "0.1"

# 按需裁剪示例：只要 CLI + 同步门面（零网络/HTTP 依赖）
# ai-dock = { version = "0.1", default-features = false, features = ["cli", "blocking"] }

# 完整客户端（含 ADK 外部 MCP 客户端与同步门面，供 GPUI 等同步宿主使用）
# ai-dock = { version = "0.1", features = ["adk-mcp", "blocking"] }
```

### Feature 一览

| Feature | 默认开启 | 核心依赖底座 | 说明 |
| --- | :---: | --- | --- |
| `adk` | ✅ | `adk-core/model/agent/runner/session/skill/tool = "3.0.0"` | ADK 运行时：OpenAI / Anthropic / Gemini / 兼容端点，原生 Skills 渐进式披露、进程内工具与 Subagent |
| `adk-mcp` | ❌ | `adk-tool/mcp` + `http-transport` | 开启 ADK 侧外部 stdio / Streamable HTTP MCP Server 挂载能力 |
| `cli` | ✅ | 纯 Rust `std`（零 async / HTTP 依赖） | 20+ 国内外 CLI 声明式注册表、本地安装探测、跨平台进程治理（PATH 富化、Windows npm shim 解包、`CREATE_NO_WINDOW`） |
| `acp` | ✅ | `agent-client-protocol = "5.9.0"` + `tokio` | 19+ 国内外 ACP 代理注册表、`OneShot` / `Persistent` 可配会话、`PermissionPolicy` 拦截与原生 `mcpServers` 注入 |
| `blocking` | ❌ | `tokio` (`OnceLock` 共享运行时) | 提供 `BlockingAiDock` 同步门面，方便 GPUI 等同步/非 Tokio 宿主直接调用 |

> **跨平台与纯 Rust 约束**：全栈默认采用纯 Rust TLS（`rustls`），不引入 `openssl-sys` 等 C `-sys` 依赖，在 **macOS / Linux / Windows** 上保持一等公民行为一致。

---

## 3. 5 分钟上手：`AiRegistry` + `AiDock`

应用启动时构建一份 `AiRegistry`，装入内置 CLI / ACP / 通用 API 模板，并按需注册应用自己的内置网关或专有工具，随后创建无状态（仅持有会话池与 HTTP 客户端）的 `AiDock`：

```rust
use ai_dock::{AiDock, AiRegistry, ApiPreset, ApiProtocol};

#[tokio::main]
async fn main() -> Result<(), ai_dock::AiError> {
    let registry = AiRegistry::with_builtins()
        // 可选：附加常见免填 Base URL 的国内外大模型厂商预设（DeepSeek / Moonshot / Qwen / 智谱 / OpenRouter / Ollama 等）
        .with_common_api_presets()
        // 注册应用内置 API Preset（可注册任意多个）
        .register_api_preset(
            ApiPreset::new("corp-gateway", "企业内部 AI 网关", ApiProtocol::OpenAi)
                .with_base_url("https://llm.corp.internal/v1")
                .with_default_header("X-App-Client", "my-desktop-app"),
        )
        // 也可扩充自定义 CLI / ACP
        // .register_cli_spec(my_cli_spec)
        // .register_acp_spec(my_acp_spec)
        .build();

    let dock = AiDock::new(registry)?;

    // 列举本机可用的 CLI / ACP 工具
    let cli_tools = dock.detect_cli_tools(Default::default()).await;
    let acp_agents = dock.detect_acp_agents(Default::default()).await;
    println!("cli={} acp={}", cli_tools.len(), acp_agents.len());

    Ok(())
}
```

---

## 4. 应用层内置多个 Custom API Preset

`ai-dock` 把“官方协议、厂商模板、应用内置云端网关、用户手填 Custom”统一抽象为 `ApiPreset`（模板） + `ProviderProfile::AdkApi`（运行期配置实例），不再用硬编码枚举区分它们。

### 场景 A：轻量自定义 Preset（纯配置）

适合企业内部代理、免填 URL 的第三方厂商、或局域网服务，底层直接走 `adk-model 3.0.0`：

```rust
use ai_dock::{ApiPreset, ApiProtocol};

let deepseek = ApiPreset::new("corp-deepseek", "公司 DeepSeek 专线", ApiProtocol::OpenAi)
    .with_base_url("https://deepseek.corp.internal/v1")
    .with_default_model("deepseek-chat")
    .with_env_api_key("CORP_DEEPSEEK_KEY")
    .with_default_header("X-Tenant", "engineering");

let claude_proxy = ApiPreset::new("corp-claude", "公司 Claude 代理", ApiProtocol::Anthropic)
    .with_base_url("https://anthropic-gw.corp.internal")
    .with_allow_insecure_http(false);
```

### 场景 B：自定义云端网关（动态鉴权 / 请求钩子 / SSE 阶段回调）

当应用自带的云端服务有**动态 JWT + 401 自动刷新**、**试用额度校验**、**自定义请求头 / 请求体裁剪**、**专用测速探针**（如 `POST /v1/models/probe` 避免扣费）或**自定义 SSE 阶段注释**（如 `: app-stage {"stage":"thinking"}`）时，无需自己重写整套 HTTP/SSE 传输层，只需组合注入 `ApiAuth` + `ApiRequestHook` + `ApiProbeHooks` 即可无缝接入；对于非 OpenAI 体系的异构协议，也可进一步使用可选的 `with_custom_llm_factory(Arc<dyn CustomLlmFactory>)` 逃生舱直接提供自定义 `adk_core::Llm`：

```rust
use std::sync::Arc;
use ai_dock::{
    AiDock, AiError, AiEvent, AiRegistry, AiStage, ApiAuth, ApiCallContext,
    ApiPreset, ApiProbeHooks, ApiProtocol, ApiRequestContext, ApiRequestHook,
    AuthContext, DiscoveredModel, ModelSpeedResult, TaskResult,
};
use http::{HeaderMap, HeaderValue};

struct MyCloudAuth {
    cloud_client: Arc<MyCloudClient>,
}

#[async_trait::async_trait]
impl ApiAuth for MyCloudAuth {
    async fn apply_auth(
        &self,
        headers: &mut HeaderMap,
        _ctx: &AuthContext<'_>,
    ) -> Result<(), AiError> {
        let jwt = self.cloud_client.ensure_valid_jwt().await?;
        headers.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {jwt}"))
                .map_err(|e| AiError::InvalidConfig(e.to_string()))?,
        );
        Ok(())
    }

    async fn on_unauthorized(&self, _status: u16, _body: &str) -> Result<bool, AiError> {
        // 收到 401 时刷新一次 JWT，返回 Ok(true) 由 ai-dock 自动单次重放请求
        self.cloud_client.refresh_jwt().await?;
        Ok(true)
    }
}

struct MyCloudRequestHook {
    cloud_client: Arc<MyCloudClient>,
}

#[async_trait::async_trait]
impl ApiRequestHook for MyCloudRequestHook {
    async fn before_request(&self, ctx: &mut ApiRequestContext<'_>) -> Result<(), AiError> {
        // 推理前可做额度预检、补充追踪头，或对请求体做预算裁剪
        self.cloud_client.ensure_quota().await?;
        ctx.headers.insert("X-App-Session", HeaderValue::from_str(&ctx.session_id).unwrap());
        Ok(())
    }

    fn on_sse_comment(&self, comment: &str, emit: &dyn Fn(AiEvent)) {
        if comment.contains("\"thinking\"") {
            emit(AiEvent::Stage(AiStage::Thinking));
        }
    }
}

struct MyCloudProbeHooks {
    cloud_client: Arc<MyCloudClient>,
}

#[async_trait::async_trait]
impl ApiProbeHooks for MyCloudProbeHooks {
    async fn discover_models(
        &self,
        _ctx: &ApiCallContext<'_>,
    ) -> Option<Result<Vec<DiscoveredModel>, AiError>> {
        // 覆盖模型拉取：走云端虚拟模型目录接口
        Some(self.cloud_client.fetch_virtual_models().await)
    }

    async fn probe_model(
        &self,
        _ctx: &ApiCallContext<'_>,
        model: &str,
    ) -> Option<Result<ModelSpeedResult, AiError>> {
        // 覆盖测速探针：走专用 probe 接口，避免消耗用户免费试用次数
        Some(self.cloud_client.probe_virtual_model(model).await)
    }

    async fn after_run(&self, outcome: &Result<TaskResult, AiError>) {
        // 推理结束后同步最新额度/402 状态到本地缓存
        self.cloud_client.sync_entitlement_cache(outcome).await;
    }
}

let my_cloud_preset = ApiPreset::new("my-cloud", "My App Cloud AI", ApiProtocol::OpenAi)
    .with_base_url("https://api.my-app.example/v1")
    .with_locked_endpoint(true) // UI 可据此隐藏 Base URL 与手动 Key 输入框
    .with_requires_api_key(false)
    .with_auth(Arc::new(MyCloudAuth { cloud_client: client.clone() }))
    .with_request_hook(Arc::new(MyCloudRequestHook { cloud_client: client.clone() }))
    .with_probe_hooks(Arc::new(MyCloudProbeHooks { cloud_client: client }));

let _dock = AiDock::new(
    AiRegistry::with_builtins()
        .register_api_preset(my_cloud_preset)
        .build(),
)?;
```

### 场景 C：用户运行期自建多个 Custom Profile

用户在界面上可以同时配置多套独立 API 档案（OpenAI / Anthropic / Gemini / 本地 Ollama / 任意中转站），运行期构造多个 `ProviderProfile::AdkApi` 即可：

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

## 5. 国内外内置 CLI & ACP 支持矩阵

### 5.1 内置 CLI（非交互 Headless 模式）

| 阵营 | `spec_id` | 工具 / 厂商 | 可执行文件候选 | 默认非交互调用方式 | 模型发现 / 参数 |
| --- | --- | --- | --- | --- | --- |
| 国内 | `kimi` | Kimi Code CLI（月之暗面） | `kimi` | `kimi -p "{prompt}"` | `--model <id>` |
| 国内 | `qwen` | Qwen Code（阿里通义） | `qwen` | `qwen -p "{prompt}" --output-format json` | `-m <id>` |
| 国内 | `codebuddy` | CodeBuddy / WorkBuddy（腾讯） | `codebuddy` | `codebuddy -p "{prompt}"` | `--model <id>` |
| 国内 | `qoder` | Qoder CLI（阿里） | `qoder`, `qodercli` | `qoder -p "{prompt}"` | `--model <id>` |
| 国内 | `trae` | Trae CLI（字节跳动） | `trae-cli`, `traecli` | `trae-cli run "{prompt}"` | `--model <id>` |
| 国内 | `iflow` | iFlow CLI（心流） | `iflow` | `iflow -p "{prompt}"` | `--model <id>` |
| 海外 | `claude` | Claude Code（Anthropic） | `claude` | `claude -p "{prompt}" --output-format json` | `--model <id>` |
| 海外 | `codex` | Codex CLI（OpenAI） | `codex` | `codex exec "{prompt}" --skip-git-repo-check --ephemeral` | `--model <id>` / `~/.codex/models_cache.json` |
| 海外 | `gemini` | Gemini CLI（Google） | `gemini` | `gemini -p "{prompt}" --output-format json` | `-m <id>` |
| 海外 | `agy` | Antigravity CLI（Google） | `agy` | `agy -p "{prompt}" --disable-slash-commands ...` | `--model <id>` / `agy models` |
| 海外 | `opencode` | OpenCode | `opencode` | `opencode run "{prompt}" --format json` | `-m <provider/model>` / `opencode models` |
| 海外 | `pi` | Pi Coding Agent | `pi` | `pi -p "{prompt}" --no-session` | `--model <provider/model>` / `pi --list-models` |
| 海外 | `copilot` | GitHub Copilot CLI | `copilot` | `copilot -p "{prompt}"` | `--model <id>` |
| 海外 | `cursor` | Cursor Agent CLI | `agent`, `cursor-agent` | `agent -p "{prompt}" --output-format json` | `--model <id>` |
| 海外 | `kiro` | Kiro CLI（AWS） | `kiro-cli` | `kiro-cli chat --no-interactive "{prompt}"` | `--model <id>` |
| 海外 | `goose` | Goose（Block / AAIF） | `goose` | `goose run -t "{prompt}" --no-session` | — |
| 海外 | `amp` | Amp CLI（Sourcegraph） | `amp` | `amp -x "{prompt}"` | — |
| 海外 | `droid` | Factory Droid | `droid` | `droid exec "{prompt}"` | `--model <id>` |
| 海外 | `auggie` | Augment Auggie | `auggie` | `auggie --print "{prompt}"` | `--model <id>` |
| 海外 | `aider` | Aider | `aider` | `aider --message "{prompt}" --yes-always --no-git` | `--model <id>` |
| 通用 | `custom` | 用户自定义 CLI | 用户提供 | 自定义参数模板 / stdin | 可配 |

### 5.2 内置 ACP（Agent Client Protocol, JSON-RPC 2.0 over stdio）

| 阵营 | `spec_id` | Agent | 接入方式 | 默认启动命令与参数 |
| --- | --- | --- | --- | --- |
| 国内 | `workbuddy` | 腾讯 WorkBuddy / CodeBuddy（别名 `codebuddy`） | Native | `codebuddy --acp` |
| 国内 | `trae` | 字节 Trae CLI | Native | `traecli acp serve`（候选 `trae-cli`） |
| 国内 | `kimi` | 月之暗面 Kimi Code CLI | Native | `kimi acp` |
| 国内 | `qwen` | 阿里 Qwen Code | Native | `qwen --acp`（兼容 `--experimental-acp`） |
| 国内 | `qoder` | 阿里 Qoder CLI | Native | `qoder --acp` / `qodercli --acp` |
| 国内 | `iflow` | 心流 iFlow CLI | Native | `iflow --experimental-acp` |
| 海外 | `agy` | Google Antigravity CLI | Native | `agy --acp` |
| 海外 | `gemini` | Google Gemini CLI | Native | `gemini --acp`（兼容 `--experimental-acp`） |
| 海外 | `codex` | OpenAI Codex | Official Adapter | `codex-acp`（回退 `npx -y @agentclientprotocol/codex-acp`） |
| 海外 | `claude` | Anthropic Claude Code | Official Adapter | `claude-agent-acp`（回退 `npx -y @agentclientprotocol/claude-agent-acp`） |
| 海外 | `opencode` | OpenCode | Native | `opencode acp` |
| 海外 | `copilot` | GitHub Copilot CLI | Native | `copilot --acp --stdio` |
| 海外 | `cursor` | Cursor Agent | Native | `agent acp`（候选 `cursor-agent`） |
| 海外 | `kiro` | AWS Kiro CLI | Native | `kiro-cli acp` |
| 海外 | `goose` | Goose | Native | `goose acp` |
| 海外 | `cline` | Cline CLI v2+ | Native | `cline --acp` |
| 海外 | `auggie` | Augment Auggie | Native | `auggie --acp` |
| 海外 | `pi` | Pi Coding Agent | Community Adapter | `pi-acp`（回退 `npx -y pi-acp`） |
| 海外 | `vibe` | Mistral Vibe | Native | `vibe-acp` |
| 通用 | `custom` | 自定义 ACP Agent | User Spec | 用户提供 `(command, args, env)` |

---

## 6. 本地安装检测（Local Detection）

自动扫描跨平台增强 PATH（macOS Homebrew、Linux `~/.local/bin` / `~/.cargo/bin` / Linuxbrew、Windows `%APPDATA%\npm` 与 `.exe`/`.cmd`/`.bat` 扩展名；Windows 子进程统一施加 `CREATE_NO_WINDOW` 防闪黑框；自动解包 npm `.cmd/.bat` shim 直调 `node.exe`）：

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
        InstallStatus::NotFound => {
            println!("[CLI 缺失] {} — 安装建议: {:?}", report.display_name, report.install_hint);
        }
        InstallStatus::NeedsAdapter { .. } => {}
    }
}

for report in dock.detect_acp_agents(opts).await {
    match &report.status {
        InstallStatus::Installed { path, version } => {
            println!("[ACP OK] {} @ {} ({:?})", report.display_name, path.display(), version);
        }
        InstallStatus::NeedsAdapter { cli_path, adapter_hint } => {
            // 例如已装 `claude` 或 `codex` 本体，但尚未本地安装对应的 `*-acp` adapter
            println!("[ACP 缺适配器] {} (CLI: {}), 建议: {}", report.display_name, cli_path.display(), adapter_hint);
        }
        InstallStatus::NotFound => {
            println!("[ACP 未安装] {}", report.display_name);
        }
    }
}
```

---

## 7. 本地环境预装与同步（`EnvProvisioner`）

为了避免 CLI / ACP 每次冷启动临时挂载、也为了在 CLI / ACP 原生不支持 Subagent 时提前把宿主所需的 **MCP Server 与 Skills** 预装进目标工具本地环境中，`ai-dock` 提供幂等的命名空间同步器：

- **命名空间强隔离**：所有写入的配置键名与技能目录都带 `app_namespace`（例如 `"my-app"`）及内容 Hash manifest，**绝不覆盖或删除用户原有配置**。
- **增量原子写入**：Hash 一致时 0ms 跳过；支持 JSON `mcpServers`、Codex TOML `[mcp_servers.*]`、OpenCode JSON，以及 `agentskills.io` 标准 `SKILL.md` 目录（`~/.agents/skills/` 及各工具专属目录）。
- **ACP Adapter 预检**：检查如 `claude-agent-acp` / `codex-acp` / `pi-acp` 是否已在本地就绪，并支持干净卸载 `unprovision`。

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

let target = ProvisionTarget::acp("workbuddy"); // 或 ProvisionTarget::cli("claude") / ProvisionTarget::shared_agents()

match dock.check_provision(&target, &bundle).await? {
    ProvisionStatus::Ready => println!("环境已同步，无需冷安装"),
    ProvisionStatus::Outdated | ProvisionStatus::Missing => {
        let receipt = dock.provision(&target, &bundle).await?;
        println!("已同步配置到: {:?}", receipt.modified_paths);
    }
}

// 用户关闭集成或卸载时，只清理 `"my-app"` 命名空间下的条目
dock.unprovision(&target, "my-app").await?;
```

---

## 8. 核心用法：隔离的子任务派遣（`TaskDispatch`）

业务上每一次调用都建模为一次**知识独立、作用域收敛的子任务派遣**：默认开启 `IsolationPolicy::Isolated`，确保当前任务只看到本次明确传入的 `instruction`、专属 `mcp_servers`、专属 `skills` 与专属 `subagents`，不被用户环境里其他无关 Skills 或全局规则干扰。

```rust
use std::sync::Arc;
use std::time::Duration;
use ai_dock::{
    AiEvent, CancelToken, CapabilityPolicy, IsolationPolicy, McpServerSpec,
    PermissionPolicy, ProviderProfile, SessionMode, SkillSpec, SubagentSpec,
    SubagentTarget, TaskDispatch, TaskInput,
};

let cancel = CancelToken::new();

// 1. 构建完全业务无关的隔离任务描述（Prompt 由宿主自己写）
let task = TaskDispatch::new(
    "code-audit",
    "你是代码与架构诊断专家。仅基于只读工具与给定上下文输出结构化诊断结果 JSON。",
)
.with_input(TaskInput::text("请审计 ./crates/core 目录下的模块依赖边界。"))
.with_isolation(IsolationPolicy::Isolated) // 隔离无关全局规则与历史会话
.with_mcp_server(McpServerSpec::stdio("my-app-tools", "/usr/local/bin/my-app-mcp", ["--read-only"]))
.with_in_process_tool(my_rust_fast_index_tool()) // ADK 模式下零进程开销直接调用
.with_skill(SkillSpec::from_dir("./skills/safety-rules")?)
.with_subagent(
    // 子任务同样保持独立知识上下文，甚至可以异构跨运行时委派！
    SubagentSpec::new(
        "git-auditor",
        "检查候选目录的 Git 未提交/未推送风险",
        "你只检查指定目录的 Git 清洁度并返回 JSON。",
    )
    .with_target(SubagentTarget::Inherit) // 或 SubagentTarget::Profile(Box::new(another_profile))
    .with_isolation(IsolationPolicy::Isolated),
)
.with_permissions(PermissionPolicy::DenyAll) // ACP/CLI 严格只读护栏
.with_session_mode(SessionMode::OneShot) // 如需多轮连续交互，可改为 SessionMode::Persistent
.with_capability_policy(CapabilityPolicy::BestEffort) // 或 Strict（遇到运行时不支持的能力直接报错）
.with_timeout(Duration::from_secs(180))
.with_cancel(cancel.clone())
.with_on_event(|ev| match ev {
    AiEvent::Stage(stage) => println!("[阶段] {stage:?}"),
    AiEvent::ThinkingDelta(d) => print!("{d}"),
    AiEvent::TextDelta(d) => print!("{d}"),
    AiEvent::ToolCall { name, status } => println!("[工具] {name}: {status:?}"),
});

// 2. 切换 AdkApi / Cli / Acp 只需换 profile，派遣代码一行不变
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
println!("模型: {} | 耗时工具调用: {}", result.model, result.tool_calls_made);
for warn in &result.warnings {
    eprintln!("[能力降级提示] {warn}");
}
println!("输出:\n{}", result.text);
```

---

## 9. 连通性测试、模型发现与并发测速

三大运行时在可能范围内提供一致的运维探测能力：

```rust
// 1. 连通性测试
let conn = dock.test_connection(&profile).await?;
println!("状态: {}", conn.summary);

// 2. 模型发现
let discovery = dock.discover_models(&profile).await?;
let model_ids: Vec<String> = discovery.models.iter().map(|m| m.id.clone()).collect();

// 3. 并发测速（支持随时通过 CancelToken 中断）
let speed_results = dock
    .benchmark_models(&profile, &model_ids, 4, Some(&cancel), |res| {
        println!("{} -> ok={} ({} ms): {}", res.model, res.ok, res.elapsed_ms, res.detail);
    })
    .await;
```

---

## 10. 同步调用门面（GPUI / 非 Tokio 宿主：`BlockingAiDock`）

桌面 UI 框架（如 GPUI）若运行在自管异步/后台线程池中，无需手动搭建 Tokio Runtime，直接启用 `blocking` feature 使用 `BlockingAiDock`（内部复用 `OnceLock` 多线程 Tokio Runtime，并自动防嵌套 `block_on` 死锁）：

```rust
use ai_dock::{AiRegistry, BlockingAiDock};

let dock = BlockingAiDock::new(AiRegistry::with_builtins().build())?;

// 可直接在后台工作线程同步调用
let cli_tools = dock.detect_cli_tools(Default::default());
let result = dock.dispatch(&profile, task)?;
```

---

## 11. 三运行时能力支持矩阵

下表如实反映 `ADK` / `ACP` / `CLI` 三个一等公民运行时的能力映射边界，并由 `CapabilityPolicy` 统一控制降级或严格报错行为：

| 能力项 | ① **ADK Runtime** (`adk-* 3.0.0`) | ② **ACP Runtime** (`agent-client-protocol 5.9.0`) | ③ **CLI Runtime** (跨平台无头进程) |
| --- | --- | --- | --- |
| **Prompt（系统指令 + 消息）** | 原生 `LlmAgent` `instruction` + `Content` | 原生 `session/prompt` | 渲染进参数模板或 `stdin`（含 Windows 长度压缩） |
| **MCP（stdio / HTTP）** | 原生 `adk-tool::McpToolset`（需开启 `adk-mcp`） | 原生 `session/new.mcpServers` 注入 + 支持预装 | 支持原生旗标的 CLI（`claude`/`codex`/`agy`/`opencode`）临时注入，或走 `EnvProvisioner` 预装 |
| **MCP（进程内 Rust 工具）** | 原生 `FunctionTool` 零进程开销 | 不支持直接跨进程（`Strict` 报错 / `BestEffort` 告警跳过，推荐改用 stdio MCP） | 同左 |
| **Skills（`SKILL.md`）** | 原生 `adk-skill 3.0.0` 渐进式披露 | 原生 ACP Skill 块 + 上下文降级 + `EnvProvisioner` 预装 | 上下文渐进/内联注入 + `EnvProvisioner` 预装 |
| **Subagents（独立子任务）** | 原生 `AgentTool`（可异构委派给 ADK / ACP / CLI） | 外部进程自控循环，原生不支持宿主声明 Subagent（靠预装 MCP/Skills + 策略控制） | 同 ACP |
| **知识隔离（防全局污染）** | 完全隔离（仅加载本任务 Prompt / MCP / Skills） | 每次新建独立 `session/new` 与受控 `cwd` | 叠加各 CLI 隔离旗标（`--bare` / `--ephemeral` / `--no-session` 等） |
| **Permissions 沙箱** | 调用方自定义工具白名单与钩子 | 协议级拦截 `session/request_permission` | 映射各 CLI 原生只读/沙箱参数 |
| **SessionMode（OneShot / Persistent）** | 均支持（内存/会话键复用） | 配置切换：`OneShot`（用完退出）或 `Persistent`（进程池 + 空闲回收） | `OneShot`（支持 `--resume` 的 CLI 可按配置透传） |
| **本地安装检测** | 不适用（纯远程/本地 HTTP） | 原生探测二进制 + Adapter 状态检查 | 原生探测二进制 + 版本检查 |
| **EnvProvisioner 预装** | 不需要（进程内直挂） | 支持（MCP + Skills + Adapter 预检） | 支持（MCP + Skills） |
