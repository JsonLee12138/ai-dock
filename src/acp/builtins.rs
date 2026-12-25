//! Built-in domestic and overseas ACP agent specifications.

use crate::registry::{AcpLaunchKind, AcpSpec};

/// Returns all 22 built-in [`AcpSpec`] definitions (6 domestic, 15 overseas,
/// and 1 generic `custom` placeholder).
pub(crate) fn builtin_acp_specs() -> Vec<AcpSpec> {
    vec![
        // Domestic (6)
        AcpSpec::new("codebuddy", "CodeBuddy Code", "codebuddy")
            .with_alias("workbuddy")
            .with_default_args(["--acp"])
            .with_fallback_args(["acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_domestic(true)
            .with_install_hint("npm i -g @tencent-ai/codebuddy-code"),
        AcpSpec::new("trae", "Trae CLI", "traecli")
            .with_alias("traecli")
            .with_default_args(["acp", "serve"])
            .with_fallback_args(["--acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_domestic(true)
            .with_install_hint(
                "sh -c \"$(curl -fsSL https://trae.cn/trae-cli/install.sh)\"",
            ),
        AcpSpec::new("kimi", "Kimi Code CLI", "kimi")
            .with_default_args(["acp"])
            .with_fallback_args(["--acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_domestic(true)
            .with_install_hint("npm i -g @moonshot-ai/kimi-code"),
        AcpSpec::new("qwen", "Qwen Code", "qwen")
            .with_default_args(["--acp"])
            .with_fallback_args(["--experimental-acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_domestic(true)
            .with_install_hint("npm i -g @qwen-code/qwen-code"),
        AcpSpec::new("qoder", "Qoder CLI", "qoder")
            .with_alias("qodercli")
            .with_executable("qodercli")
            .with_default_args(["--acp"])
            .with_fallback_args(["acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_domestic(true)
            .with_install_hint("npm i -g @qoder-ai/qodercli"),
        AcpSpec::new("iflow", "iFlow CLI", "iflow")
            .with_default_args(["--experimental-acp"])
            .with_fallback_args(["--acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_domestic(true)
            .with_install_hint(
                "Deprecated (EOL 2026-04-17): migrate to npm i -g @qoder-ai/qodercli",
            ),
        // Overseas (15)
        AcpSpec::new("agy", "Antigravity CLI", "agy")
            .with_executable("antigravity")
            .with_default_args(["acp", "--process-per-session"])
            .with_fallback_args(["acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("Install Antigravity CLI (agy)"),
        AcpSpec::new("gemini", "Gemini CLI", "gemini")
            .with_default_args(["--acp"])
            .with_fallback_args(["--experimental-acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("npm i -g @google/gemini-cli"),
        AcpSpec::new("codex", "OpenAI Codex ACP", "codex-acp")
            .with_launch_kind(AcpLaunchKind::OfficialAdapter {
                base_clis: vec!["codex".into()],
                fallback_npx: Some(
                    "npx -y @agentclientprotocol/codex-acp".into(),
                ),
            })
            .with_install_hint("npm i -g @agentclientprotocol/codex-acp"),
        AcpSpec::new("claude", "Claude Code ACP", "claude-agent-acp")
            .with_launch_kind(AcpLaunchKind::OfficialAdapter {
                base_clis: vec!["claude".into()],
                fallback_npx: Some(
                    "npx -y @agentclientprotocol/claude-agent-acp".into(),
                ),
            })
            .with_install_hint(
                "npm i -g @agentclientprotocol/claude-agent-acp",
            ),
        AcpSpec::new("opencode", "OpenCode", "opencode")
            .with_default_args(["acp"])
            .with_fallback_args(["--acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("npm i -g opencode-ai"),
        AcpSpec::new("copilot", "GitHub Copilot CLI", "copilot")
            .with_default_args(["--acp"])
            .with_fallback_args(["--acp", "--stdio"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("npm i -g @github/copilot"),
        AcpSpec::new("cursor", "Cursor Agent", "cursor-agent")
            .with_executable("agent")
            .with_default_args(["acp"])
            .with_fallback_args(["--acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("curl https://cursor.com/install -fsS | bash"),
        AcpSpec::new("kiro", "AWS Kiro CLI", "kiro-cli")
            .with_default_args(["acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("Install AWS Kiro CLI (kiro-cli)"),
        AcpSpec::new("goose", "Goose", "goose")
            .with_default_args(["acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("Install Goose CLI (goose)"),
        AcpSpec::new("cline", "Cline CLI", "cline")
            .with_default_args(["--acp"])
            .with_fallback_args(["acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("npm i -g cline"),
        AcpSpec::new("auggie", "Augment Auggie", "auggie")
            .with_default_args(["--acp"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("npm i -g @augmentcode/auggie"),
        AcpSpec::new("pi", "Pi Coding Agent ACP", "pi-acp")
            .with_launch_kind(AcpLaunchKind::CommunityAdapter {
                base_clis: vec!["pi".into()],
                fallback_npx: Some("npx -y pi-acp".into()),
            })
            .with_install_hint("npm i -g pi-acp"),
        AcpSpec::new("vibe", "Mistral Vibe", "vibe-acp")
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("Install Mistral Vibe ACP (vibe-acp)"),
        AcpSpec::new("droid", "Factory Droid", "droid")
            .with_default_args(["exec", "--output-format", "acp-daemon"])
            .with_launch_kind(AcpLaunchKind::Native)
            .with_install_hint("Install Factory Droid CLI"),
        AcpSpec::new("amp", "Amp ACP", "amp-acp")
            .with_launch_kind(AcpLaunchKind::CommunityAdapter {
                base_clis: vec!["amp".into()],
                fallback_npx: None,
            })
            .with_install_hint("Install amp-acp adapter"),
        // Generic custom placeholder
        custom_acp_spec(),
    ]
}

fn custom_acp_spec() -> AcpSpec {
    let mut spec = AcpSpec::new("custom", "Custom ACP Agent", "");
    spec.executables.clear();
    spec
}
