# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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
