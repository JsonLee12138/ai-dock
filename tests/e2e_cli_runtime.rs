//! README §5.1, §8, §9: Headless CLI runtime execution, flags, output parsing,
//! ephemeral MCP injection/cleanup, model discovery, and cancel/timeout.

mod common;

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ai_dock::{
    AiDock, AiError, AiEvent, AiRegistry, AiStage, CancelToken,
    CapabilityPolicy, CliOutputFormat, CliPromptMode, CliSpec, InProcessTool,
    IsolationPolicy, McpServerSpec, PermissionPolicy, ProviderProfile,
    SkillInjectionMode, SkillSpec, SubagentSpec, TaskDispatch, TaskInput,
    ToolDef, ToolExecutor,
};
use tempfile::TempDir;

struct DummyTool;

impl ToolExecutor for DummyTool {
    fn execute<'a>(
        &'a self,
        _args: serde_json::Value,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<serde_json::Value, String>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async { Ok(serde_json::json!({"ok": true})) })
    }
}

fn dummy_in_process_tool() -> InProcessTool {
    ToolDef::new(
        "fast_index",
        "Fast index",
        serde_json::json!({"type": "object"}),
    )
    .with_executor(Arc::new(DummyTool))
}

fn write_tracing_cli_stub(dir: &Path, name: &str) -> std::path::PathBuf {
    let unix_body = r#"
if [ -n "$AI_DOCK_TRACE_DIR" ]; then
  pwd > "$AI_DOCK_TRACE_DIR/cwd.txt"
  prev=""
  for a in "$@"; do
    printf '%s\n' "$a" >> "$AI_DOCK_TRACE_DIR/args.txt"
    if [ "$prev" = "--mcp-config" ] && [ -f "$a" ]; then
      cp "$a" "$AI_DOCK_TRACE_DIR/mcp_snapshot.json"
    fi
    prev="$a"
  done
fi

if [ "$1" = "--version" ]; then
  printf '%s\n' 'mock-cli 2.1.0'
  exit 0
fi

if [ "$1" = "models" ] || [ "$1" = "--list-models" ]; then
  printf '%s\n' 'model-alpha' 'model-beta'
  exit 0
fi

case "$AI_DOCK_OUTPUT_MODE" in
  json_result)
    printf '%s\n' '{"result":"json field answer"}'
    ;;
  stream_json)
    printf '%s\n' '{"type":"text","part":{"text":"hello "}}'
    printf '%s\n' '{"type":"text","part":{"text":"stream"}}'
    ;;
  *)
    printf '%s\n' '<think>internal reasoning</think>Plain text answer'
    ;;
esac
"#;

    let windows_body = r#"
if defined AI_DOCK_TRACE_DIR (
  cd > "%AI_DOCK_TRACE_DIR%\cwd.txt"
  call :log_args %*
)
if "%~1"=="--version" (
  echo mock-cli 2.1.0
  exit /b 0
)
if "%~1"=="models" (
  echo model-alpha
  echo model-beta
  exit /b 0
)
if "%~1"=="--list-models" (
  echo model-alpha
  echo model-beta
  exit /b 0
)
if "%AI_DOCK_OUTPUT_MODE%"=="json_result" (
  echo {"result":"json field answer"}
  exit /b 0
)
if "%AI_DOCK_OUTPUT_MODE%"=="stream_json" (
  echo {"type":"text","part":{"text":"hello "}}
  echo {"type":"text","part":{"text":"stream"}}
  exit /b 0
)
echo ^<think^>internal reasoning^</think^>Plain text answer
exit /b 0

:log_args
set "prev="
:loop
if "%~1"=="" goto :eof
echo %~1>> "%AI_DOCK_TRACE_DIR%\args.txt"
if "%prev%"=="--mcp-config" (
  if exist "%~1" copy /y "%~1" "%AI_DOCK_TRACE_DIR%\mcp_snapshot.json" >nul
)
set "prev=%~1"
shift
goto loop
"#;

    common::write_mock_executable(dir, name, unix_body, windows_body)
}

#[tokio::test]
async fn cli_dispatch_passes_isolation_readonly_cwd_and_cleans_temp_mcp() {
    let bin_dir = TempDir::new().expect("bin dir");
    let trace_dir = TempDir::new().expect("trace dir");
    let profile_cwd = TempDir::new().expect("profile cwd");
    let task_cwd = TempDir::new().expect("task cwd");

    let stub = write_tracing_cli_stub(bin_dir.path(), "mock-claude");
    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    let profile = ProviderProfile::Cli {
        spec_id: "claude".into(),
        command_override: Some(stub.to_string_lossy().into_owned()),
        args_override: None,
        model: Some("claude-sonnet-4-6".into()),
        working_dir: Some(profile_cwd.path().to_path_buf()),
        extra_args: vec!["--extra-flag".into()],
        env: vec![
            (
                "AI_DOCK_TRACE_DIR".into(),
                trace_dir.path().to_string_lossy().into_owned(),
            ),
            ("AI_DOCK_OUTPUT_MODE".into(), "json_result".into()),
        ],
    };

    // test_connection returns version from `--version`
    let conn = dock
        .test_connection(&profile)
        .await
        .expect("test_connection");
    assert!(conn.ok);
    assert_eq!(conn.version.as_deref(), Some("mock-cli 2.1.0"));

    // Clear trace file before dispatch
    let _ = fs::remove_file(trace_dir.path().join("args.txt"));

    let events: Arc<Mutex<Vec<AiEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_sink = Arc::clone(&events);

    let task = TaskDispatch::new("audit", "Follow read-only rules.")
        .with_input(TaskInput::text("Audit the tree."))
        .with_isolation(IsolationPolicy::Isolated)
        .with_permissions(PermissionPolicy::DenyAll)
        .with_working_dir(task_cwd.path())
        .with_mcp_server(McpServerSpec::stdio(
            "demo-ro",
            "/usr/bin/demo-mcp",
            ["--ro"],
        ))
        .with_skill(SkillSpec::inline("safe", "Safety", "Never write files."))
        .with_skill_mode(SkillInjectionMode::Inline)
        .with_on_event(move |ev| {
            events_sink.lock().unwrap().push(ev);
        });

    let result = dock.dispatch(&profile, task).await.expect("dispatch");
    assert_eq!(result.text, "json field answer");

    // Verify stages & text delta emitted
    let seen = events.lock().unwrap().clone();
    assert!(seen.contains(&AiEvent::Stage(AiStage::Connecting)));
    assert!(seen.contains(&AiEvent::Stage(AiStage::Completed)));
    assert!(
        seen.iter()
            .any(|e| matches!(e, AiEvent::TextDelta(t) if !t.is_empty()))
    );

    // Verify args passed to claude (model, isolation, read-only, mcp-config)
    let args_text = fs::read_to_string(trace_dir.path().join("args.txt"))
        .expect("args.txt");
    assert!(args_text.contains("--model"));
    assert!(args_text.contains("claude-sonnet-4-6"));
    assert!(args_text.contains("--extra-flag"));
    assert!(args_text.contains("--mcp-config"));
    assert!(
        args_text.contains("--bare")
            || args_text.contains("--no-session-persistence"),
        "expected claude isolation flags in args: {args_text}"
    );

    // Verify TaskDispatch::working_dir overrode ProviderProfile::Cli::working_dir
    let recorded_cwd =
        fs::read_to_string(trace_dir.path().join("cwd.txt")).expect("cwd.txt");
    let expected_canon = fs::canonicalize(task_cwd.path())
        .unwrap_or_else(|_| task_cwd.path().to_path_buf());
    let recorded_canon = fs::canonicalize(recorded_cwd.trim())
        .unwrap_or_else(|_| Path::new(recorded_cwd.trim()).to_path_buf());
    assert_eq!(recorded_canon, expected_canon);

    // Verify ephemeral MCP JSON was written cleanly and removed after drop!
    let mcp_snapshot =
        fs::read_to_string(trace_dir.path().join("mcp_snapshot.json"))
            .expect("mcp_snapshot.json");
    let mcp_val: serde_json::Value =
        serde_json::from_str(&mcp_snapshot).expect("valid MCP JSON");
    assert_eq!(
        mcp_val["mcpServers"]["demo-ro"]["command"],
        "/usr/bin/demo-mcp"
    );

    // Extract the temp `--mcp-config` path from args.txt and confirm deletion.
    let lines: Vec<&str> = args_text.lines().collect();
    let mcp_path_str = lines
        .windows(2)
        .find(|w| w[0].trim() == "--mcp-config")
        .map(|w| w[1].trim())
        .expect("mcp-config value");
    assert!(
        !Path::new(mcp_path_str).exists(),
        "ephemeral MCP config should be deleted on drop: {mcp_path_str}"
    );
}

#[tokio::test]
async fn cli_parses_plain_stream_json_and_discovers_models() {
    let bin_dir = TempDir::new().expect("bin dir");
    let trace_dir = TempDir::new().expect("trace dir");
    let stub = write_tracing_cli_stub(bin_dir.path(), "mock-cli");

    let registry = AiRegistry::with_builtins()
        .register_cli_spec(
            CliSpec::new("custom-plain", "Custom Plain", "mock-cli")
                .with_prompt_mode(CliPromptMode::Flag("-p".into()))
                .with_output_format(CliOutputFormat::PlainText),
        )
        .build();
    let dock = AiDock::new(registry).expect("AiDock::new");

    // PlainText with <think> stripping
    let plain_profile = ProviderProfile::Cli {
        spec_id: "custom-plain".into(),
        command_override: Some(stub.to_string_lossy().into_owned()),
        args_override: None,
        model: None,
        working_dir: None,
        extra_args: vec![],
        env: vec![
            (
                "AI_DOCK_TRACE_DIR".into(),
                trace_dir.path().to_string_lossy().into_owned(),
            ),
            ("AI_DOCK_OUTPUT_MODE".into(), "plain".into()),
        ],
    };
    let plain_res = dock
        .dispatch(
            &plain_profile,
            TaskDispatch::new("plain", "sys").with_input(TaskInput::text("hi")),
        )
        .await
        .expect("plain dispatch");
    assert_eq!(plain_res.text, "Plain text answer");
    assert_eq!(plain_res.reasoning.as_deref(), Some("internal reasoning"));

    // StreamJson (`opencode`)
    let oc_profile = ProviderProfile::Cli {
        spec_id: "opencode".into(),
        command_override: Some(stub.to_string_lossy().into_owned()),
        args_override: None,
        model: Some("openai/gpt-5".into()),
        working_dir: None,
        extra_args: vec![],
        env: vec![("AI_DOCK_OUTPUT_MODE".into(), "stream_json".into())],
    };
    let oc_res = dock
        .dispatch(
            &oc_profile,
            TaskDispatch::new("oc", "sys").with_input(TaskInput::text("hi")),
        )
        .await
        .expect("opencode dispatch");
    assert_eq!(oc_res.text, "hello stream");

    // discover_models on `opencode` / `agy` / `pi`
    for spec_id in ["opencode", "agy", "pi"] {
        let p = ProviderProfile::Cli {
            spec_id: spec_id.into(),
            command_override: Some(stub.to_string_lossy().into_owned()),
            args_override: None,
            model: None,
            working_dir: None,
            extra_args: vec![],
            env: vec![],
        };
        let disc = dock.discover_models(&p).await.expect("discover_models");
        let ids: Vec<&str> =
            disc.models.iter().map(|m| m.id.as_str()).collect();
        assert!(
            ids.contains(&"model-alpha") && ids.contains(&"model-beta"),
            "unexpected models for {spec_id}: {ids:?}"
        );
    }

    // benchmark_models
    let seen_models: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_sink = Arc::clone(&seen_models);
    let speeds = dock
        .benchmark_models(
            &plain_profile,
            &["m1".into(), "m2".into()],
            2,
            None,
            move |res| {
                seen_sink.lock().unwrap().push(res.model.clone());
            },
        )
        .await;
    assert_eq!(speeds.len(), 2);
    assert!(speeds.iter().all(|s| s.ok));
    assert_eq!(seen_models.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn cli_capability_policy_strict_vs_best_effort_and_cancel_timeout() {
    let bin_dir = TempDir::new().expect("bin dir");
    let stub = write_tracing_cli_stub(bin_dir.path(), "mock-kimi");
    let slow_stub = common::write_sleeping_stub(bin_dir.path(), "mock-slow");

    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    // `kimi` does not natively support in-process Rust tools, subagents, or
    // ephemeral `--mcp-config` injection.
    let kimi_profile = ProviderProfile::Cli {
        spec_id: "kimi".into(),
        command_override: Some(stub.to_string_lossy().into_owned()),
        args_override: None,
        model: None,
        working_dir: None,
        extra_args: vec![],
        env: vec![],
    };

    let strict_task = TaskDispatch::new("strict", "sys")
        .with_input(TaskInput::text("hi"))
        .with_in_process_tool(dummy_in_process_tool())
        .with_subagent(SubagentSpec::new("sub", "desc", "inst"))
        .with_mcp_server(McpServerSpec::stdio(
            "srv",
            "cmd",
            Vec::<String>::new(),
        ))
        .with_capability_policy(CapabilityPolicy::Strict);

    let err = dock.dispatch(&kimi_profile, strict_task).await.unwrap_err();
    assert!(
        matches!(err, AiError::UnsupportedCapability(_)),
        "expected UnsupportedCapability, got {err:?}"
    );

    let best_effort_task = TaskDispatch::new("best-effort", "sys")
        .with_input(TaskInput::text("hi"))
        .with_in_process_tool(dummy_in_process_tool())
        .with_subagent(SubagentSpec::new("sub", "desc", "inst"))
        .with_mcp_server(McpServerSpec::stdio(
            "srv",
            "cmd",
            Vec::<String>::new(),
        ))
        .with_capability_policy(CapabilityPolicy::BestEffort);

    let res = dock
        .dispatch(&kimi_profile, best_effort_task)
        .await
        .expect("BestEffort should succeed with warnings");
    assert!(
        res.warnings.len() >= 2,
        "expected degradation warnings, got {:?}",
        res.warnings
    );

    // Timeout enforcement
    let slow_profile = ProviderProfile::Cli {
        spec_id: "custom".into(),
        command_override: Some(slow_stub.to_string_lossy().into_owned()),
        args_override: None,
        model: None,
        working_dir: None,
        extra_args: vec![],
        env: vec![],
    };
    let timeout_task = TaskDispatch::new("timeout", "sys")
        .with_input(TaskInput::text("slow"))
        .with_timeout(Duration::from_millis(120));
    let t_start = Instant::now();
    let timeout_err = dock
        .dispatch(&slow_profile, timeout_task)
        .await
        .unwrap_err();
    assert!(
        matches!(timeout_err, AiError::Timeout(_)),
        "expected Timeout, got {timeout_err:?}"
    );
    assert!(t_start.elapsed() < Duration::from_secs(3));

    // CancelToken interruption
    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_trigger.cancel();
    });
    let cancel_task = TaskDispatch::new("cancel", "sys")
        .with_input(TaskInput::text("slow"))
        .with_cancel(cancel)
        .with_timeout(Duration::from_secs(10));
    let c_start = Instant::now();
    let cancel_err =
        dock.dispatch(&slow_profile, cancel_task).await.unwrap_err();
    assert!(
        matches!(cancel_err, AiError::Cancelled),
        "expected Cancelled, got {cancel_err:?}"
    );
    assert!(c_start.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn cli_timeout_with_grandchild_pipe_and_midflight_benchmark_cancel() {
    let bin_dir = TempDir::new().expect("bin dir");
    let orphan_stub = common::write_mock_executable(
        bin_dir.path(),
        "mock-orphan-pipe",
        "(sleep 6) &\nsleep 6",
        "start /b ping -n 7 127.0.0.1\r\nping -n 7 127.0.0.1 >nul",
    );
    let slow_stub = common::write_sleeping_stub(bin_dir.path(), "mock-slow-bm");

    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    // Grandchild keeping stdout open after parent kill must NOT deadlock.
    let orphan_profile = ProviderProfile::Cli {
        spec_id: "custom".into(),
        command_override: Some(orphan_stub.to_string_lossy().into_owned()),
        args_override: None,
        model: None,
        working_dir: None,
        extra_args: vec![],
        env: vec![],
    };
    let t_start = Instant::now();
    let timeout_err = dock
        .dispatch(
            &orphan_profile,
            TaskDispatch::new("orphan", "sys")
                .with_input(TaskInput::text("hi"))
                .with_timeout(Duration::from_millis(120)),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(timeout_err, AiError::Timeout(_)),
        "expected Timeout, got {timeout_err:?}"
    );
    assert!(
        t_start.elapsed() < Duration::from_secs(2),
        "timed out CLI deadlocked waiting on grandchild stdout pipe"
    );

    // Mid-flight CancelToken during CLI benchmark_models aborts promptly.
    let slow_profile = ProviderProfile::Cli {
        spec_id: "custom".into(),
        command_override: Some(slow_stub.to_string_lossy().into_owned()),
        args_override: None,
        model: None,
        working_dir: None,
        extra_args: vec![],
        env: vec![],
    };
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger.cancel();
    });
    let bm_start = Instant::now();
    let speeds = dock
        .benchmark_models(
            &slow_profile,
            &["m1".into(), "m2".into(), "m3".into()],
            2,
            Some(&cancel),
            |_| {},
        )
        .await;
    assert!(bm_start.elapsed() < Duration::from_secs(2));
    assert!(speeds.iter().all(|s| !s.ok));
}
