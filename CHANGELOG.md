# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0-beta.1] - 2026-12-15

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
