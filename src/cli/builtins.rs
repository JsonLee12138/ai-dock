//! Built-in domestic and overseas headless CLI tool specifications.

use crate::registry::{
    CliModelListKind, CliOutputFormat, CliPromptMode, CliSpec,
};

/// Returns all 23 built-in [`CliSpec`] definitions (6 domestic, 16 overseas,
/// and 1 generic `custom` placeholder).
pub(crate) fn builtin_cli_specs() -> Vec<CliSpec> {
    vec![
        // Domestic (6)
        CliSpec::new("kimi", "Kimi Code CLI", "kimi")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_model_flag("--model")
            .with_domestic(true)
            .with_install_hint("npm i -g @moonshot-ai/kimi-code"),
        CliSpec::new("qwen", "Qwen Code", "qwen")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_model_flag("-m")
            .with_json_args(["--output-format", "json"])
            .with_output_format(CliOutputFormat::JsonField(vec![
                "response".into(),
                "result".into(),
                "content".into(),
                "text".into(),
            ]))
            .with_domestic(true)
            .with_install_hint("npm i -g @qwen-code/qwen-code"),
        CliSpec::new("codebuddy", "CodeBuddy / WorkBuddy", "codebuddy")
            .with_alias("workbuddy")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_model_flag("--model")
            .with_domestic(true)
            .with_install_hint("npm i -g @tencent-ai/codebuddy-code"),
        CliSpec::new("qoder", "Qoder CLI", "qoder")
            .with_alias("qodercli")
            .with_executable("qodercli")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_model_flag("--model")
            .with_domestic(true)
            .with_install_hint("npm i -g @qoder-ai/qodercli"),
        CliSpec::new("trae", "Trae CLI", "traecli")
            .with_alias("traecli")
            .with_prompt_mode(CliPromptMode::SubcommandPositional(
                "exec".into(),
            ))
            .with_model_flag("--model")
            .with_domestic(true)
            .with_install_hint(
                "sh -c \"$(curl -fsSL https://trae.cn/trae-cli/install.sh)\"",
            ),
        CliSpec::new("iflow", "iFlow CLI", "iflow")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_model_flag("--model")
            .with_domestic(true)
            .with_install_hint(
                "Deprecated (EOL 2026-04-17): migrate to npm i -g @qoder-ai/qodercli",
            ),
        // Overseas (16)
        CliSpec::new("claude", "Claude Code", "claude")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_isolation_args(["--no-session-persistence"])
            .with_read_only_args(["--permission-mode", "plan"])
            .with_model_flag("--model")
            .with_json_args(["--output-format", "json"])
            .with_output_format(CliOutputFormat::JsonField(vec![
                "result".into(),
                "response".into(),
                "content".into(),
                "text".into(),
            ]))
            .with_mcp_flag("--mcp-config")
            .with_install_hint("npm i -g @anthropic-ai/claude-code"),
        CliSpec::new("codex", "Codex CLI", "codex")
            .with_prompt_mode(CliPromptMode::SubcommandPositional(
                "exec".into(),
            ))
            .with_isolation_args(["--skip-git-repo-check", "--ephemeral"])
            .with_read_only_args(["--sandbox", "read-only"])
            .with_model_flag("--model")
            .with_model_list(CliModelListKind::CodexModelsCache)
            .with_install_hint("npm i -g @openai/codex"),
        CliSpec::new("gemini", "Gemini CLI", "gemini")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_model_flag("-m")
            .with_json_args(["--output-format", "json"])
            .with_output_format(CliOutputFormat::JsonField(vec![
                "response".into(),
                "result".into(),
                "content".into(),
                "text".into(),
            ]))
            .with_install_hint("npm i -g @google/gemini-cli"),
        CliSpec::new("agy", "Antigravity CLI", "agy")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_isolation_args(["--disable-slash-commands"])
            .with_read_only_args(["--mode", "plan"])
            .with_model_flag("--model")
            .with_json_args(["--output-format", "json"])
            .with_output_format(CliOutputFormat::JsonField(vec![
                "result".into(),
                "response".into(),
                "content".into(),
                "text".into(),
            ]))
            .with_model_list(CliModelListKind::Subcommand {
                args: vec!["models".into()],
            })
            .with_install_hint("Install Antigravity CLI (agy)"),
        CliSpec::new("opencode", "OpenCode", "opencode")
            .with_prompt_mode(CliPromptMode::SubcommandPositional("run".into()))
            .with_model_flag("-m")
            .with_json_args(["--format", "json"])
            .with_output_format(CliOutputFormat::StreamJson)
            .with_model_list(CliModelListKind::Subcommand {
                args: vec!["models".into()],
            })
            .with_install_hint("npm i -g opencode-ai"),
        CliSpec::new("pi", "Pi Coding Agent", "pi")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_isolation_args(["--no-session"])
            .with_model_flag("--model")
            .with_model_list(CliModelListKind::SubcommandWithFallback {
                primary_args: vec!["--list-models".into(), "--offline".into()],
                fallback_args: vec!["--list-models".into()],
            })
            .with_install_hint("npm i -g @mariozechner/pi-coding-agent"),
        CliSpec::new("copilot", "GitHub Copilot CLI", "copilot")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_model_flag("--model")
            .with_install_hint("npm i -g @github/copilot"),
        CliSpec::new("cursor", "Cursor Agent CLI", "cursor-agent")
            .with_executable("agent")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_model_flag("--model")
            .with_json_args(["--output-format", "json"])
            .with_output_format(CliOutputFormat::JsonField(vec![
                "result".into(),
                "response".into(),
                "content".into(),
                "text".into(),
            ]))
            .with_install_hint("curl https://cursor.com/install -fsS | bash"),
        CliSpec::new("cline", "Cline CLI", "cline")
            .with_prompt_mode(CliPromptMode::Positional)
            .with_model_flag("--model")
            .with_install_hint("npm i -g cline"),
        CliSpec::new("vibe", "Mistral Vibe", "vibe")
            .with_prompt_mode(CliPromptMode::Flag("-p".into()))
            .with_model_flag("--model")
            .with_install_hint(
                "curl -LsSf https://mistral.ai/vibe/install.sh | bash",
            ),
        CliSpec::new("kiro", "Kiro CLI", "kiro-cli")
            .with_prompt_mode(CliPromptMode::SubcommandPositional(
                "chat".into(),
            ))
            .with_isolation_args(["--no-interactive"])
            .with_model_flag("--model")
            .with_install_hint("Install AWS Kiro CLI (kiro-cli)"),
        CliSpec::new("goose", "Goose", "goose")
            .with_prompt_mode(CliPromptMode::SubcommandPositional("run".into()))
            .with_isolation_args(["--no-session"])
            // Placed between `run` and `<prompt>` by `build_cli_args` (`run -t "<prompt>"`).
            .with_extra_args(["-t"])
            .with_install_hint("Install Goose CLI (goose)"),
        CliSpec::new("amp", "Amp CLI", "amp")
            .with_prompt_mode(CliPromptMode::Flag("-x".into()))
            .with_mcp_flag("--mcp-config")
            .with_install_hint("npm i -g @ampcode/cli"),
        CliSpec::new("droid", "Factory Droid", "droid")
            .with_prompt_mode(CliPromptMode::SubcommandPositional(
                "exec".into(),
            ))
            .with_model_flag("--model")
            .with_install_hint("Install Factory Droid CLI"),
        CliSpec::new("auggie", "Augment Auggie", "auggie")
            .with_prompt_mode(CliPromptMode::Flag("--print".into()))
            .with_model_flag("--model")
            .with_mcp_flag("--mcp-config")
            .with_install_hint("npm i -g @augmentcode/auggie"),
        CliSpec::new("aider", "Aider", "aider")
            .with_prompt_mode(CliPromptMode::Flag("--message".into()))
            .with_isolation_args(["--yes-always", "--no-git"])
            .with_model_flag("--model")
            .with_install_hint("pip install aider-chat"),
        // Generic custom placeholder
        custom_cli_spec(),
    ]
}

fn custom_cli_spec() -> CliSpec {
    let mut spec = CliSpec::new("custom", "Custom CLI", "");
    spec.executables.clear();
    spec.model_flag = Some("--model".into());
    spec
}
