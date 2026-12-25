# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.1] - 2026-12-25

### Added

- `ProvisionTarget::app` for desktop-only agent apps such as WorkBuddy (`~/.workbuddy/mcp.json`, `~/.workbuddy/skills/`).
- Pure-Rust JSONC comment and trailing-comma stripper (`strip_jsonc`), Vibe TOML array-of-tables (`[[mcp_servers]]`) adapter, and comment-preserving Goose YAML (`extensions:`) adapter.
- Built-in CLI specs for `cline` and `vibe`, built-in ACP specs for `droid` and `amp`, and `--strict-mcp-config` for isolated Claude CLI invocations with ephemeral MCP configs.
- Pinned `rust-toolchain.toml` (`1.100.1`), `clippy.toml`, `lefthook.yml`, and strict anti-slop / `#[expect]`-only Clippy lint gates.

### Changed

- Split `codebuddy` (`~/.codebuddy/.mcp.json`, `~/.codebuddy/skills/`, canonical ACP ID `"codebuddy"` keeping `"workbuddy"` alias) from `workbuddy` (`~/.workbuddy/mcp.json`, `~/.workbuddy/skills/`) with zero legacy fallback paths (Fixes #1).
- Updated built-in provisioning paths, MCP schemas, and CLI/ACP specs to latest official docs: `kimi` (`~/.kimi-code/`), `opencode` V2 (`mcp.servers.<name>`, no `enabled`, `.jsonc` support), `trae` (`~/.trae/traecli.toml`, `exec`), `agy` (`~/.gemini/config/`, `acp --process-per-session`), `cline` (`~/.cline/data/settings/cline_mcp_settings.json`, `streamableHttp`), `gemini`/`qwen` (`httpUrl`), `copilot` (`type` + `tools: ["*"]`), `pi` (`~/.pi/agent/`), `droid` (`~/.factory/`), `auggie` (`~/.augment/`), `amp` (`amp.mcpServers`, `~/.config/agents/skills/`, `@ampcode/cli`), `goose` (`config.yaml`, `~/.agents/skills/`), `vibe` (`~/.vibe/`), `iflow` (EOL warning), and `aider` (warning without creating invalid `~/.aider/skills/`).
- Aligned `SKILL.md` frontmatter `name:` with directory name (preventing double `{namespace}-` prefix) and added YAML scalar escaping/unescaping for `description:`.
- Raised MSRV (`rust-version`) to `1.100.1`, removed unused `zeroize` dependency, tightened internal visibility, eliminated all `#[allow(...)]` attributes and production `.expect()`/indexing shortcuts, and consolidated redundant inline unit tests into boundary E2E suites.

## [0.2.0] - 2026-12-16

### Added

- **Token Usage & Latency Metrics**: Added `TokenUsage` (`prompt_tokens`, `completion_tokens`, `total_tokens`, `cache_read_tokens`, `cache_creation_tokens`, `thinking_tokens`), `TaskResult::usage`, and `TaskResult::latency_ms`. Enabled OpenAI `stream_options.include_usage` and coalesced trailing SSE usage frames across `HookedOpenAiLlm` and `OpenAICompatible`, accumulating usage across multi-turn ADK tool calls.
- **GUI Cross-Platform `PATH` Discovery & Env Forwarding**: Expanded macOS, Linux, and Windows `candidate_bin_dirs`, added sentinel-wrapped Unix login-shell `$PATH` `OnceLock` fallback, `~/` path expansion, automatic sibling `.parent()` `PATH` injection for spawned CLI/ACP/ADK-MCP subprocesses, and `profile.env` / `working_dir` propagation into `CliRuntime::test_connection` and `discover_models`.
- **ACP Interactive Authentication**: Added `AcpAuthMethod`, `AcpAuthStatus`, `AiDock::probe_acp_auth`, and `AiDock::authenticate_acp` (plus `BlockingAiDock` mirrors) supporting `initialize` `authMethods` discovery, `session/new` `-32000` (`AUTH_REQUIRED`) detection, and `authenticate` RPC verification.
- **Probe Options & Output Limits**: Added `ProbeOptions` (`timeout`, `cancel`) with `AiDock::test_connection_with_options` and `discover_models_with_options` (plus `BlockingAiDock` mirrors), and enforced a 4 MiB default per-pipe output cap (`DEFAULT_MAX_OUTPUT_BYTES`) in `SystemCommandRunner`.
- **Generation Cap & Ollama Compatibility**: Added `TaskDispatch::max_output_tokens` (`with_max_output_tokens`), raised `DEFAULT_ANTHROPIC_MAX_TOKENS` from `4096` to `8192`, auto-normalized bare `ollama` URLs to `/v1`, and added `/api/tags` discovery fallback on HTTP 404.
- **CLI Hardening & `pi --offline`**: Added `CliModelListKind::SubcommandWithFallback` (`pi` tries `--list-models --offline` before `--list-models`), control-character validation on CLI/ACP inputs, NUL sanitization on prompts, multi-line ANSI/OSC/`\r` cleanup in `PlainText` parsing, `stderr` fallback when `stdout` is empty on zero exit, and fallback executable checks when `custom` CLI rejects `--version`.

### Changed (Breaking from `0.1.0`)

- `TaskResult` adds `usage: Option<TokenUsage>` and `latency_ms: u64`.
- `TaskDispatch` adds `max_output_tokens: Option<u32>`.
- `CliModelListKind` adds `SubcommandWithFallback { primary_args, fallback_args }`.
- `probe_model` with an empty model string `""` now probes the tool's default model instead of backfilling `profile.model`.
- `CliSpec::version_args` explicitly set to empty (`vec![]`) now skips `--version` execution instead of defaulting to `["--version"]`.

## [0.1.0] - 2026-12-15

### Added

- Unified `AiRegistry` and `AiDock` facade converging three first-class runtimes:
  - **ADK Runtime** (`adk-* 3.0.0`): OpenAI, Anthropic, Gemini, and OpenAI-compatible HTTP endpoints with progressive-disclosure `SKILL.md` skills, in-process tools, subagent delegation, and optional external MCP clients (`adk-mcp`).
  - **ACP Runtime** (`agent-client-protocol 5.9.0`): JSON-RPC 2.0 over stdio for 19+ built-in agents (WorkBuddy/CodeBuddy, Trae, Kimi, Qwen, Qoder, iFlow, Antigravity `agy`, Gemini, Codex, Claude Code, OpenCode, Copilot, Cursor, Kiro, Goose, Cline, Auggie, Pi, Vibe, plus `custom`) with `OneShot` / `Persistent` sessions and `PermissionPolicy` gating.
  - **Headless CLI Runtime**: Cross-platform process governance for 20+ built-in CLIs with enhanced PATH discovery, Windows npm `.cmd`/`.bat` shim unwrapping (`CREATE_NO_WINDOW`), and ephemeral MCP config cleanup.
- Multi-preset custom API gateway support (`ApiPreset`, `ApiAuth`, `ApiRequestHook`, `ApiProbeHooks`, and `CustomLlmFactory`).
- Local CLI and ACP installation detection (`LocalDetector`, `InstallStatus::{Installed, NeedsAdapter, NotFound}`).
- Idempotent, hash-verified namespaced MCP & Skills pre-provisioning (`EnvProvisioner`) supporting JSON `mcpServers`, Codex TOML, OpenCode JSON, and `agentskills.io` skill directories.
- Isolated task dispatch (`TaskDispatch`, `IsolationPolicy::Isolated`), capability degradation policies (`CapabilityPolicy::{BestEffort, Strict}`), cancellation (`CancelToken`), connectivity checks, model discovery, and concurrent benchmarking.
- Optional synchronous facade (`BlockingAiDock`, `blocking` feature) backed by a shared multi-threaded Tokio runtime for GPUI and non-Tokio hosts.
