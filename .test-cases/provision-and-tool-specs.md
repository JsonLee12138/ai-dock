# EnvProvisioner & Built-in CLI/ACP Specs 全量修正（含 Issue #1）

- **Feature**: `EnvProvisioner & Built-in CLI/ACP Specs 全量修正（含 Issue #1）`
- **Status**: `Verified`
- **Related Issue**: https://github.com/JsonLee12138/ai-dock/issues/1
- **Verification Baseline**: `2026-12-25` 官方最新文档 / GitHub `HEAD` / 在线 JSON Schema / 官方 ACP Registry 实测
- **版本策略**: **不兼容任何老版本**，全部严格对齐最新官方规范（不再维护旧路径/旧 schema 回退链）。

---

## 一、前置业务决策与边界（已确认）

- **D1 (`codebuddy` vs `workbuddy` 拆分)**：
  - `ProvisionTarget::cli("codebuddy")` / `ProvisionTarget::acp("codebuddy")` → CodeBuddy Code，严格写入 **`~/.codebuddy/.mcp.json`** 与 `~/.codebuddy/skills/`（不再回退 `~/.codebuddy/mcp.json`、`~/.codebuddy.json` 或 `~/.codebuddy/settings.json`）。
  - `ProvisionTarget::app("workbuddy")`（新增 API，用于无独立 CLI 二进制的桌面端工具）以及兼容已有调用 `ProvisionTarget::acp("workbuddy")` / `ProvisionTarget::cli("workbuddy")` → WorkBuddy，严格写入 **`~/.workbuddy/mcp.json`** 与 **`~/.workbuddy/skills/`**，不再归一化合并到 `codebuddy`。
  - `builtin_acp_specs` 中 `"codebuddy"` 与 `"workbuddy"` 别名均可查到，但 `EnvProvisioner` 按调用方传入的 target ID 区分 `workbuddy` 与 `codebuddy` 目录。
- **D2 (`kimi` 最新目录)**：严格写入新版 Kimi Code CLI 的 **`~/.kimi-code/mcp.json`** 与 **`~/.kimi-code/skills/`**，不回退旧版 `~/.kimi/`。
- **D3 (`opencode` V2 Schema + JSONC)**：严格写入 OpenCode V2 的 **`mcp.servers.<name>`**（不写已废弃的 V1 `mcp.<name>`，不写 V2 Schema 禁止的 `"enabled": true`）；若 `~/.config/opencode/opencode.jsonc` 已存在且 `opencode.json` 不存在则读写 `.jsonc`，否则读写 `opencode.json`。
- **D4 (`SKILL.md` frontmatter 规范)**：目录名若 `skill.name` 已带 `{app_namespace}-` 前缀则不再重复拼接；`SKILL.md` 内 `name:` 与目录名保持一致（满足 `agentskills.io` 及 Augment 严格校验）；`description:` 做安全 YAML 转义/引号包裹。
- **D5 (JSONC 读取支持)**：对 JSON 类配置读取前先做字符串安全的 JSONC 注释与尾逗号剥离（保护字符串中的 `https://` 等），避免用户原配置含注释时报错。
- **D6 (`goose` YAML 适配器)**：零新增 C/不稳定依赖，采用纯 Rust 保留注释的 `extensions:` YAML 适配器；macOS/Linux 写 `~/.config/goose/config.yaml`，Windows 写 `%APPDATA%\Block\goose\config\config.yaml`；Skills 写官方推荐标准 `~/.agents/skills/`。
- **D7 (`iflow` EOL 与 `aider` 边界)**：`iflow` 保留兼容但于 `ProvisionReceipt.warnings` 提示已于 2026-04-17 停服建议迁移 `qoder`；`aider` 对 MCP 与 Skills 均发 warning 且不创建无效的 `~/.aider/skills/` 目录。

---

## 二、业务测试用例表（共 27 条）

> **非 Happy Path 覆盖率**：`12 / 27 = 44.4%`（`>= 40%` 门禁满足），包含 `3` 条 `[HOLDOUT]` 高风险边界/安全隔离用例（`TC-025`–`TC-027`）。

| ID | Priority | Method | Scenario | Preconditions | Action & Input | Observable Expected Result | Target Layer | Status |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| TC-001 | P0 | `[EP]` | CodeBuddy 写入 `~/.codebuddy/.mcp.json` | 临时 `$HOME` 下不存在任何 `.codebuddy*` 文件 | 对 `ProvisionTarget::cli("codebuddy")` 执行 `provision`（含 1 stdio + 1 http MCP 与 1 skill） | 创建 `~/.codebuddy/.mcp.json`（含 `mcpServers` stdio + `type: "http"`），不创建 `~/.codebuddy/settings.json`；创建 `~/.codebuddy/skills/<ns>-<skill>/SKILL.md` | Boundary Integration | Verified |
| TC-002 | P0 | `[DT]` | CodeBuddy 不兼容旧配置文件，严格写 `~/.codebuddy/.mcp.json` | 预置旧版 `~/.codebuddy/settings.json` 与 `~/.codebuddy.json` | 对 `ProvisionTarget::cli("codebuddy")` 执行 `provision` 与 `unprovision` | 严格创建/更新 `~/.codebuddy/.mcp.json`，旧版 `~/.codebuddy/settings.json` 与 `~/.codebuddy.json` 字节完全不变 | Boundary Integration | Verified |
| TC-003 | P0 | `[EP]` | WorkBuddy 独立路径隔离（不污染 `.codebuddy`） | 临时 `$HOME` | 对 `ProvisionTarget::app("workbuddy")` 与 `ProvisionTarget::acp("workbuddy")` 执行 `provision` | 写入 `~/.workbuddy/mcp.json` 与 `~/.workbuddy/skills/<dir>/SKILL.md`；`~/.codebuddy/` 目录不被创建或修改 | Boundary Integration | Verified |
| TC-004 | P0 | `[ST]` | CodeBuddy & WorkBuddy 完整状态机生命周期 | 预置用户自定义 MCP key | `check_provision`(Missing) → `provision` → `check_provision`(Ready) → 二次 `provision`(`skipped_unchanged=true`) → `unprovision` → `check_provision`(Missing) | 状态转移准确，二次执行零写入，卸载后用户 key 完好且命名空间目录与 manifest 删除 | Boundary Integration | Verified |
| TC-005 | P0 | `[EP]` | `agy`（Antigravity）写入新路径 `~/.gemini/config/` | 临时 `$HOME` | 对 `ProvisionTarget::cli("agy")` 执行 `provision`（stdio + http + skill） | 写入 `~/.gemini/config/mcp_config.json`（HTTP 含 `url` 与 `headers`）和 `~/.gemini/config/skills/`；不写入旧路径 `~/.gemini/antigravity/` | Boundary Integration | Verified |
| TC-006 | P0 | `[EP]` | `cline` 正确路径与 `streamableHttp` 传输类型 | 临时 `$HOME` | 对 `ProvisionTarget::acp("cline")` / `cli("cline")` 执行 `provision`（stdio + http + skill） | 写入 `~/.cline/data/settings/cline_mcp_settings.json`（HTTP 为 `"type": "streamableHttp"` 而非 `"http"`），不创建 `~/.cline/mcp_settings.json`；skills 写入 `~/.cline/skills/` | Boundary Integration | Verified |
| TC-007 | P0 | `[EP]` | `gemini` 与 `qwen` Streamable HTTP 使用 `httpUrl` | 临时 `$HOME` | 分别对 `gemini` 和 `qwen` 执行 `provision`（stdio + http） | `~/.gemini/settings.json` 与 `~/.qwen/settings.json` 的 HTTP 条目使用 `"httpUrl"` 与 `"headers"`，**不包含** `"url"` 与 `"type"` | Boundary Integration | Verified |
| TC-008 | P0 | `[EP]` | `copilot` 写入 `type` 与必填 `tools: ["*"]` | 临时 `$HOME` | 对 `copilot` 执行 `provision`（stdio + http） | `~/.copilot/mcp-config.json` 中 stdio 含 `"type": "local"` 与 `"tools": ["*"]`，http 含 `"type": "http"` 与 `"tools": ["*"]` | Boundary Integration | Verified |
| TC-009 | P0 | `[EP]` | `opencode` V2 写入 `mcp.servers.<name>` 且兼容 `opencode.jsonc` | 场景 A：空目录；场景 B：预置含注释的 `~/.config/opencode/opencode.jsonc` | 对 `opencode` 执行 `provision`（stdio + http） | 写入 `mcp.servers.<key>`，**不含** `"enabled"` 字段（符合 V2 Schema），`type` 为 `"local"`/`"remote"`，`command` 为数组，`environment` 为 env map；场景 B 写入 `.jsonc` | Boundary Integration | Verified |
| TC-010 | P0 | `[ST]` | `opencode` V2 `mcp.servers` 对账更新与卸载保留用户项 | 预置含 `$schema`、`mcp.timeout` 与 `mcp.servers.user_oc` 的 `opencode.json` | 执行 `provision(v1)` → `provision(v2)`（删旧增新）→ `unprovision("app")` | 仅增删 `mcp.servers` 下命名空间条目，完整保留 `$schema`、`mcp.timeout` 与 `mcp.servers.user_oc` | Boundary Integration | Verified |
| TC-011 | P0 | `[DT]` | `kimi` 严格写入 `~/.kimi-code/`，不回退旧版 `~/.kimi/` | 预置旧版 `~/.kimi/mcp.json`（不含 `~/.kimi-code/`） | 对 `kimi` 执行 `provision`（stdio + http + skill） | 严格写入 `~/.kimi-code/mcp.json`（HTTP 仅 `url`/`headers` 无 `type`）与 `~/.kimi-code/skills/`，旧版 `~/.kimi/mcp.json` 字节完全不变 | Boundary Integration | Verified |
| TC-012 | P0 | `[EP]` | `trae` 写入 TOML `~/.trae/traecli.toml` 保留注释 | 预置带注释和用户 server 的 `~/.trae/traecli.toml` | 对 `trae` / `traecli` 执行 `provision` 与 `unprovision` | 更新 `~/.trae/traecli.toml` 的 `[mcp_servers.<key>]`（保留原有注释与用户条目），不创建 `~/.trae/settings.json`；skills 写入 `~/.trae/skills/` | Boundary Integration | Verified |
| TC-013 | P1 | `[EP]` | `pi` 原生内置 MCP 与 `~/.pi/agent/skills` | 临时 `$HOME` | 对 `pi` 执行 `provision`（stdio + http + skill） | 写入 `~/.pi/agent/mcp.json`（`mcpServers`，stdio `command`/`args`/`env`，HTTP `url`/`headers`）与 `~/.pi/agent/skills/`；不写 `~/.pi/skills/` | Boundary Integration | Verified |
| TC-014 | P1 | `[EP]` | `droid` 写入 `~/.factory/mcp.json` 与 `~/.factory/skills` | 临时 `$HOME` | 对 `droid` 执行 `provision`（stdio + http + skill） | 写入 `~/.factory/mcp.json`（`mcpServers`，stdio `"type": "stdio"`，HTTP `"type": "http"`）与 `~/.factory/skills/` | Boundary Integration | Verified |
| TC-015 | P1 | `[EP]` | `auggie` 写入 `~/.augment/settings.json` 与 `~/.augment/skills` | 临时 `$HOME` | 对 `auggie` 执行 `provision`（stdio + http + skill） | 写入 `~/.augment/settings.json`（`mcpServers`）与 `~/.augment/skills/` | Boundary Integration | Verified |
| TC-016 | P1 | `[EP]` | `amp` 写入 `~/.config/amp/settings.json` 的 `"amp.mcpServers"` | 预置含其他配置项的 `~/.config/amp/settings.json` | 对 `amp` 执行 `provision`（stdio + http + skill） | 写入顶层键 `"amp.mcpServers"`（HTTP 用 `url`/`headers` 无 `type`），保留同级键；skills 写入 `~/.config/agents/skills/` | Boundary Integration | Verified |
| TC-017 | P1 | `[EP]` | `goose` 写入 YAML `config.yaml` 的 `extensions:` 与 `~/.agents/skills/` | 预置含注释与已有 `extensions:` 的 `~/.config/goose/config.yaml`（Windows 下 `%APPDATA%\Block\goose\config\config.yaml`） | 对 `goose` 执行 `provision`（stdio + http + skill）与 `unprovision` | 写入 `extensions:` 块（stdio 用 `type: stdio`/`cmd`/`args`/`envs`/`enabled: true`；http 用 `type: streamable_http`/`uri`/`headers`/`enabled: true`），保留原有配置/注释；skills 写入 `~/.agents/skills/`；卸载干净移除 | Boundary Integration | Verified |
| TC-018 | P1 | `[EP]` | `vibe` 写入 TOML `~/.vibe/config.toml` 的 `[[mcp_servers]]` | 预置含用户 `[[mcp_servers]]` 条目的 `~/.vibe/config.toml` | 对 `vibe` 执行 `provision`（增、改、删）与 `unprovision` | 按 `name` 幂等增删改 `[[mcp_servers]]` 数组表（`transport = "stdio" | "streamable-http"`），保留用户条目；skills 写入 `~/.vibe/skills/` | Boundary Integration | Verified |
| TC-019 | P1 | `[NEG]` | `aider` 跳过无效写入发 warning & `iflow` 发 EOL 弃用 warning | 临时 `$HOME` | 分别对 `aider` 和 `iflow` 执行含 MCP + skill 的 `provision` | `aider` 返回 warnings 且不创建 `~/.aider/skills/`；`iflow` 仍正常写入 `~/.iflow/settings.json` 与 `~/.iflow/skills/` 并在 `receipt.warnings` 返回停服迁移 `qoder` 提示 | Boundary Integration | Verified |
| TC-020 | P0 | `[BVA]` | `SKILL.md` 的 `name` 与目录名一致且防重复前缀 | 临时 `$HOME` | 提供 `app_namespace = "tuulik"`，分别传入 `skill.name = "mail"` 与 `skill.name = "tuulik-mail"` | 两者目录名均为 `tuulik-mail`（不产生 `tuulik-tuulik-mail`），且 `SKILL.md` frontmatter 中 `name: tuulik-mail` 与目录名完全一致 | Boundary Integration | Verified |
| TC-021 | P0 | `[NEG]` | `SKILL.md` frontmatter 特殊字符 YAML 安全转义 | `skill.description` 含 `: `、`#`、双引号、换行 | 执行 `provision` 并用 `SkillSpec::from_dir` 反向加载生成的目录 | 生成的 `SKILL.md` frontmatter 为合法 YAML 且 `description` 经 `SkillSpec::from_dir` 往返解析保持原意无截断/报错 | Boundary Integration | Verified |
| TC-022 | P0 | `[NEG]` | JSONC 配置文件解析兼容（注释、尾逗号、字符串内 `https://`） | 预置含 `//` 注释、`/* */` 块注释、尾逗号及 `"url": "https://example.com/mcp"` 的 `~/.codebuddy/.mcp.json` 与 `~/.workbuddy/mcp.json` | 执行 `provision` | 正常解析并合并写入，保留原用户含 `https://` 的条目，不报 `invalid JSON` | Boundary Integration | Verified |
| TC-023 | P1 | `[NEG]` | 损坏配置文件安全失败且不破坏原文件 | 预置非法 JSONC、非法 TOML（`traecli.toml`/`vibe/config.toml`）、非法 YAML（`goose/config.yaml`） | 执行 `provision` | 返回 `Err(AiError::Provision(_))` 且磁盘原文件内容保持字节不变 | Boundary Integration | Verified |
| TC-024 | P1 | `[EP]` | Built-in CLI / ACP Specs 与最新官方文档对齐 | `AiRegistry::with_builtins().build()` | 校验注册表字段及 `claude` 隔离模式参数拼装 | `trae` CLI 首选 `traecli` + `exec` + `trae.cn` 安装脚本；`cursor` `cursor-agent` 优先于 `agent`；`amp`/`auggie` 含 `--mcp-config` 且 `amp` 提示 `@ampcode/cli`；`agy` CLI 含 `--output-format json` 与 `--mode plan`，ACP 含备选 `antigravity`；新增 `cline`/`vibe` CLI spec 与 `droid`/`amp` ACP spec；`claude` 隔离+临时 MCP 时附带 `--strict-mcp-config` | Boundary Integration | Verified |
| TC-025 | P0 | `[NEG][HOLDOUT]` | JSONC 剥离边界（字符串内 `//`、`/*`、`\"//` 与嵌套尾逗号） | 含复杂转义字符串与混合注释的 JSONC 文本 | 解析并序列化后比对所有键值 | 字符串值原样保留，所有注释与尾逗号安全剥离，无误删或越界 | Pure Unit | Verified |
| TC-026 | P0 | `[NEG][HOLDOUT]` | `vibe` 与 `goose` 跨命名空间前缀隔离（`app` vs `app__sub`） | 同时 provision `app` 与 `app__sub`，测试带 manifest 与删 manifest 两种卸载 | `unprovision("app")` | 仅删除 `app` 条目，`app__sub` 与用户条目均保持 `Ready` | Boundary Integration | Verified |
| TC-027 | P1 | `[NEG][HOLDOUT]` | Goose YAML 特殊字符防注入 | MCP `args`/`env`/`headers` 含 `: `、`#`、引号、换行 | 执行 `provision` 后重新检查 `check_provision` 与文件结构 | 值被安全转义，不注入额外 YAML key，`check_provision` 返回 `Ready` 且 `unprovision` 干净恢复 | Boundary Integration | Verified |
