//! README §5.2, §8, §9: ACP runtime E2E tests via pure-Rust self-re-exec
//! JSON-RPC 2.0 stdio mock server (`harness = false`).

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AuthMethod, AuthMethodAgent, AuthMethodTerminal,
    AuthenticateRequest, AuthenticateResponse, CancelNotification,
    ContentBlock, ContentChunk, Implementation, InitializeRequest,
    InitializeResponse, NewSessionRequest, NewSessionResponse,
    PermissionOption, PermissionOptionId, PermissionOptionKind, PromptRequest,
    PromptResponse, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SessionNotification, SessionUpdate, StopReason,
    TextContent, ToolCall, ToolCallId, ToolCallStatus as AcpToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use ai_dock::{
    AcpAuthMethod, AiDock, AiError, AiEvent, AiRegistry, CancelToken,
    CapabilityPolicy, IsolationPolicy, McpServerSpec, PermissionPolicy,
    ProbeOptions, ProviderProfile, SessionMode, SubagentSpec, TaskDispatch,
    TaskInput, ToolDef, ToolExecutor,
};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Self-re-exec pure-Rust ACP JSON-RPC 2.0 stdio mock server
// ---------------------------------------------------------------------------

struct StdinRequest {
    id: serde_json::Value,
    method: String,
    params: serde_json::Value,
}

fn write_json_line(out: &Arc<Mutex<std::io::Stdout>>, val: &serde_json::Value) {
    let mut guard = out.lock().unwrap();
    let line = serde_json::to_string(val).unwrap();
    writeln!(guard, "{line}").unwrap();
    guard.flush().unwrap();
}

fn send_notification<T: serde::Serialize>(
    out: &Arc<Mutex<std::io::Stdout>>,
    method: &str,
    params: &T,
) {
    write_json_line(
        out,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": serde_json::to_value(params).unwrap(),
        }),
    );
}

fn send_response<T: serde::Serialize>(
    out: &Arc<Mutex<std::io::Stdout>>,
    id: &serde_json::Value,
    result: &T,
) {
    write_json_line(
        out,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": serde_json::to_value(result).unwrap(),
        }),
    );
}

fn send_error(
    out: &Arc<Mutex<std::io::Stdout>>,
    id: &serde_json::Value,
    code: i32,
    message: &str,
) {
    write_json_line(
        out,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            },
        }),
    );
}

fn request_permission(
    out: &Arc<Mutex<std::io::Stdout>>,
    perm_rx: &mpsc::Receiver<(serde_json::Value, serde_json::Value)>,
    next_id: &AtomicU64,
    session_id: &str,
    tool_id: &str,
    title: &str,
    kind: ToolKind,
) -> String {
    let req_id = serde_json::json!(next_id.fetch_add(1, Ordering::Relaxed));
    let mut fields = ToolCallUpdateFields::new();
    fields.title = Some(title.into());
    fields.kind = Some(kind);
    fields.status = Some(AcpToolCallStatus::Pending);
    let tool_call = ToolCallUpdate::new(ToolCallId::new(tool_id), fields);

    let req = RequestPermissionRequest::new(
        session_id.to_owned(),
        tool_call,
        vec![
            PermissionOption::new(
                PermissionOptionId::new("allow_once"),
                "Allow once",
                PermissionOptionKind::AllowOnce,
            ),
            PermissionOption::new(
                PermissionOptionId::new("reject_once"),
                "Reject once",
                PermissionOptionKind::RejectOnce,
            ),
        ],
    );

    write_json_line(
        out,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/request_permission",
            "params": serde_json::to_value(req).unwrap(),
        }),
    );

    loop {
        match perm_rx.recv_timeout(Duration::from_secs(10)) {
            Ok((resp_id, result)) if resp_id == req_id => {
                let parsed: RequestPermissionResponse =
                    serde_json::from_value(result).unwrap();
                return match parsed.outcome {
                    RequestPermissionOutcome::Cancelled => "cancelled".into(),
                    RequestPermissionOutcome::Selected(sel) => {
                        sel.option_id.0.to_string()
                    }
                    _ => "unknown".into(),
                };
            }
            Ok(_) => {}
            Err(_) => return "timeout".into(),
        }
    }
}

fn run_mock_acp_server() -> ! {
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_flag = Arc::clone(&cancelled);

    let (msg_tx, msg_rx) = mpsc::channel::<StdinRequest>();
    let (resp_tx, resp_rx) =
        mpsc::channel::<(serde_json::Value, serde_json::Value)>();

    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
            else {
                continue;
            };
            if let Some(method) = val.get("method").and_then(|m| m.as_str()) {
                let params = val
                    .get("params")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                if method == "session/cancel" {
                    let _ =
                        serde_json::from_value::<CancelNotification>(params);
                    cancel_flag.store(true, Ordering::Release);
                } else if let Some(id) = val.get("id").cloned() {
                    let _ = msg_tx.send(StdinRequest {
                        id,
                        method: method.to_owned(),
                        params,
                    });
                }
            } else if let Some(id) = val.get("id").cloned() {
                let result = val
                    .get("result")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let _ = resp_tx.send((id, result));
            }
        }
    });

    let mut session_seq = 0_u64;
    let mut sessions: HashMap<String, (PathBuf, usize)> = HashMap::new();
    let next_srv_req_id = AtomicU64::new(9000);
    let auth_required = std::env::var_os("AI_DOCK_ACP_AUTH_REQUIRED").is_some();
    let slow_auth = std::env::var_os("AI_DOCK_ACP_AUTH_SLEEP").is_some();
    let slow_init = std::env::var_os("AI_DOCK_ACP_INIT_SLEEP").is_some();
    let mut is_authenticated = !auth_required;

    while let Ok(StdinRequest { id, method, params }) = msg_rx.recv() {
        match method.as_str() {
            "initialize" => {
                if slow_init {
                    std::thread::sleep(Duration::from_secs(5));
                }
                let req: InitializeRequest =
                    serde_json::from_value(params).unwrap();
                let mut resp = InitializeResponse::new(ProtocolVersion::V1)
                    .agent_capabilities(AgentCapabilities::new())
                    .agent_info(Implementation::new("mock-acp", "1.2.3"));
                if auth_required {
                    resp = resp.auth_methods(vec![
                        AuthMethod::Agent(
                            AuthMethodAgent::new("oauth", "OAuth Login")
                                .description("Sign in via browser"),
                        ),
                        AuthMethod::Terminal(AuthMethodTerminal::new(
                            "term-only",
                            "Terminal",
                        )),
                    ]);
                }
                let _ = req.protocol_version;
                send_response(&out, &id, &resp);
            }
            "authenticate" => {
                if slow_auth {
                    std::thread::sleep(Duration::from_secs(5));
                }
                let req: AuthenticateRequest =
                    serde_json::from_value(params).unwrap();
                if req.method_id.0.as_ref() == "oauth" {
                    is_authenticated = true;
                    send_response(&out, &id, &AuthenticateResponse::new());
                } else {
                    send_error(&out, &id, -32602, "unsupported auth method");
                }
            }
            "session/new" => {
                if !is_authenticated {
                    send_error(&out, &id, -32000, "Authentication required");
                    continue;
                }
                let req: NewSessionRequest =
                    serde_json::from_value(params).unwrap();
                session_seq += 1;
                let sid = format!("sess-{}-{session_seq}", std::process::id());
                sessions.insert(
                    sid.clone(),
                    (req.cwd.clone(), req.mcp_servers.len()),
                );
                let resp = NewSessionResponse::new(sid);
                send_response(&out, &id, &resp);
            }
            "session/prompt" => {
                cancelled.store(false, Ordering::Release);
                let req: PromptRequest =
                    serde_json::from_value(params).unwrap();
                let sid = req.session_id.0.to_string();
                let prompt_text: String = req
                    .prompt
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");

                if prompt_text.contains("FAST_50") {
                    std::thread::sleep(Duration::from_millis(50));
                } else if prompt_text.contains("SLOW_400") {
                    std::thread::sleep(Duration::from_millis(400));
                }

                if std::env::var_os("AI_DOCK_ACP_SLEEP_PROMPT").is_some()
                    || prompt_text.contains("SLEEP")
                {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    let mut was_cancelled = false;
                    while Instant::now() < deadline {
                        if cancelled.load(Ordering::Acquire) {
                            was_cancelled = true;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    let stop = if was_cancelled {
                        StopReason::Cancelled
                    } else {
                        StopReason::EndTurn
                    };
                    send_response(&out, &id, &PromptResponse::new(stop));
                    continue;
                }

                // Emit thought chunk
                send_notification(
                    &out,
                    "session/update",
                    &SessionNotification::new(
                        sid.clone(),
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            ContentBlock::Text(TextContent::new(
                                "acp-thinking",
                            )),
                        )),
                    ),
                );

                // Emit tool call update
                send_notification(
                    &out,
                    "session/update",
                    &SessionNotification::new(
                        sid.clone(),
                        SessionUpdate::ToolCall(
                            ToolCall::new("tc-1", "read_file")
                                .name("read_file")
                                .kind(ToolKind::Read)
                                .status(AcpToolCallStatus::InProgress),
                        ),
                    ),
                );

                let (cwd, mcp_count) = sessions
                    .get(&sid)
                    .cloned()
                    .unwrap_or_else(|| (PathBuf::new(), 0));

                let reply = if prompt_text.contains("CHECK_PERMS") {
                    let ro = request_permission(
                        &out,
                        &resp_rx,
                        &next_srv_req_id,
                        &sid,
                        "perm-ro",
                        "read_file",
                        ToolKind::Read,
                    );
                    let wr = request_permission(
                        &out,
                        &resp_rx,
                        &next_srv_req_id,
                        &sid,
                        "perm-wr",
                        "write_file",
                        ToolKind::Edit,
                    );
                    format!("ro={ro};wr={wr}")
                } else {
                    format!(
                        "pid={};sid={sid};mcp={mcp_count};cwd={}",
                        std::process::id(),
                        cwd.display()
                    )
                };

                send_notification(
                    &out,
                    "session/update",
                    &SessionNotification::new(
                        sid,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            ContentBlock::Text(TextContent::new(reply)),
                        )),
                    ),
                );
                send_response(
                    &out,
                    &id,
                    &PromptResponse::new(StopReason::EndTurn),
                );
            }
            _ => {}
        }
    }

    std::process::exit(0);
}

// ---------------------------------------------------------------------------
// Test harness (`harness = false`)
// ---------------------------------------------------------------------------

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
        Box::pin(async { Ok(serde_json::json!({})) })
    }
}

fn mock_acp_profile(
    exe: &std::path::Path,
    mode: SessionMode,
    perms: PermissionPolicy,
) -> ProviderProfile {
    ProviderProfile::Acp {
        spec_id: "custom".into(),
        command_override: Some(exe.to_string_lossy().into_owned()),
        args_override: Some(vec![]),
        model: None,
        session_mode_override: Some(mode),
        permission_policy_override: Some(perms),
    }
}

fn extract_field<'a>(text: &'a str, key: &str) -> &'a str {
    text.split(';')
        .find_map(|part| part.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("missing {key}= in {text:?}"))
}

async fn test_connection_and_oneshot_vs_persistent(
    dock: &AiDock,
    exe: &std::path::Path,
) {
    let work_a = TempDir::new().unwrap();
    let work_b = TempDir::new().unwrap();

    let oneshot =
        mock_acp_profile(exe, SessionMode::OneShot, PermissionPolicy::DenyAll);

    // 1. test_connection
    let conn = dock
        .test_connection(&oneshot)
        .await
        .expect("test_connection");
    assert!(conn.ok);
    assert_eq!(conn.version.as_deref(), Some("1.2.3"));

    // 2. OneShot spawns distinct processes
    let r1 = dock
        .dispatch(
            &oneshot,
            TaskDispatch::new("os-1", "sys")
                .with_input(TaskInput::text("ping"))
                .with_working_dir(work_a.path())
                .with_mcp_server(McpServerSpec::stdio(
                    "s1",
                    "/usr/bin/s1",
                    Vec::<String>::new(),
                )),
        )
        .await
        .expect("oneshot 1");
    let r2 = dock
        .dispatch(
            &oneshot,
            TaskDispatch::new("os-2", "sys")
                .with_input(TaskInput::text("ping"))
                .with_working_dir(work_a.path()),
        )
        .await
        .expect("oneshot 2");
    assert_ne!(
        extract_field(&r1.text, "pid"),
        extract_field(&r2.text, "pid"),
        "OneShot must spawn fresh PIDs"
    );
    assert_eq!(extract_field(&r1.text, "mcp"), "1");

    // 3. Persistent reuses PID & session_id across turns
    let events_t1 = Arc::new(Mutex::new(Vec::<AiEvent>::new()));
    let events_t2 = Arc::new(Mutex::new(Vec::<AiEvent>::new()));
    let sink_t1 = Arc::clone(&events_t1);
    let sink_t2 = Arc::clone(&events_t2);

    let persistent = mock_acp_profile(
        exe,
        SessionMode::Persistent {
            session_key: "main-panel".into(),
            idle_timeout: Some(Duration::from_secs(30)),
        },
        PermissionPolicy::DenyAll,
    );

    let p1 = dock
        .dispatch(
            &persistent,
            TaskDispatch::new("p-1", "sys")
                .with_input(TaskInput::text("turn 1"))
                .with_working_dir(work_a.path())
                .with_on_event(move |ev| sink_t1.lock().unwrap().push(ev)),
        )
        .await
        .expect("persistent 1");
    let p2 = dock
        .dispatch(
            &persistent,
            TaskDispatch::new("p-2", "sys")
                .with_input(TaskInput::text("turn 2"))
                .with_working_dir(work_a.path())
                .with_on_event(move |ev| sink_t2.lock().unwrap().push(ev)),
        )
        .await
        .expect("persistent 2");

    assert_eq!(
        extract_field(&p1.text, "pid"),
        extract_field(&p2.text, "pid"),
        "Persistent must reuse child PID"
    );
    assert_eq!(
        extract_field(&p1.text, "sid"),
        extract_field(&p2.text, "sid"),
        "Persistent must reuse session_id"
    );
    assert!(p1.tool_calls_made >= 1);
    assert_eq!(p1.reasoning.as_deref(), Some("acp-thinking"));
    assert!(
        events_t2
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, AiEvent::TextDelta(_))),
        "turn 2 on_event sink should receive streamed deltas"
    );
    let _ = events_t1;

    // 4. Config mismatch on same session_key evicts old process and spawns new
    let p_mismatch = dock
        .dispatch(
            &persistent,
            TaskDispatch::new("p-mismatch", "sys")
                .with_input(TaskInput::text("turn 3"))
                .with_working_dir(work_b.path()),
        )
        .await
        .expect("persistent mismatch");
    assert_ne!(
        extract_field(&p2.text, "pid"),
        extract_field(&p_mismatch.text, "pid"),
        "config mismatch should evict and respawn"
    );

    // 5. close_persistent_session forces clean teardown
    dock.close_persistent_session("main-panel")
        .await
        .expect("close_persistent_session");
    let p_after_close = dock
        .dispatch(
            &persistent,
            TaskDispatch::new("p-after-close", "sys")
                .with_input(TaskInput::text("turn 4"))
                .with_working_dir(work_b.path()),
        )
        .await
        .expect("persistent after close");
    assert_ne!(
        extract_field(&p_mismatch.text, "pid"),
        extract_field(&p_after_close.text, "pid"),
        "closed session should respawn"
    );
    dock.close_persistent_session("main-panel").await.unwrap();
}

async fn test_permission_policies_and_capabilities(
    dock: &AiDock,
    exe: &std::path::Path,
) {
    let work = TempDir::new().unwrap();

    for (policy, expected_ro, expected_wr) in [
        (PermissionPolicy::DenyAll, "reject_once", "reject_once"),
        (PermissionPolicy::AllowReadOnly, "allow_once", "reject_once"),
        (PermissionPolicy::AllowAll, "allow_once", "allow_once"),
        (
            PermissionPolicy::Custom(Arc::new(|name, _| name == "write_file")),
            "reject_once",
            "allow_once",
        ),
    ] {
        let profile = mock_acp_profile(exe, SessionMode::OneShot, policy);
        let res = dock
            .dispatch(
                &profile,
                TaskDispatch::new("perm", "sys")
                    .with_input(TaskInput::text("CHECK_PERMS"))
                    .with_working_dir(work.path()),
            )
            .await
            .expect("perm dispatch");
        assert_eq!(extract_field(&res.text, "ro"), expected_ro);
        assert_eq!(extract_field(&res.text, "wr"), expected_wr);
    }

    // Strict vs BestEffort capability checks
    let profile =
        mock_acp_profile(exe, SessionMode::OneShot, PermissionPolicy::DenyAll);
    let in_proc = ToolDef::new("t", "d", serde_json::json!({"type": "object"}))
        .with_executor(Arc::new(DummyTool));

    let strict_err = dock
        .dispatch(
            &profile,
            TaskDispatch::new("strict", "sys")
                .with_input(TaskInput::text("hi"))
                .with_working_dir(work.path())
                .with_in_process_tool(in_proc.clone())
                .with_subagent(SubagentSpec::new("sub", "d", "i"))
                .with_capability_policy(CapabilityPolicy::Strict),
        )
        .await
        .unwrap_err();
    assert!(matches!(strict_err, AiError::UnsupportedCapability(_)));

    let best_res = dock
        .dispatch(
            &profile,
            TaskDispatch::new("best", "sys")
                .with_input(TaskInput::text("hi"))
                .with_working_dir(work.path())
                .with_in_process_tool(in_proc)
                .with_subagent(SubagentSpec::new("sub", "d", "i"))
                .with_isolation(IsolationPolicy::Isolated)
                .with_capability_policy(CapabilityPolicy::BestEffort),
        )
        .await
        .expect("BestEffort ACP");
    assert_ne!(best_res.warnings.len(), 0);
}

async fn test_cancel_discover_and_benchmark(
    dock: &AiDock,
    exe: &std::path::Path,
    sleep_exe: &std::path::Path,
) {
    let profile =
        mock_acp_profile(exe, SessionMode::OneShot, PermissionPolicy::DenyAll);

    let disc = dock
        .discover_models(&profile)
        .await
        .expect("discover_models");
    assert!(disc.note.is_some() || !disc.models.is_empty());

    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger.cancel();
    });
    let err = dock
        .dispatch(
            &profile,
            TaskDispatch::new("cancel-acp", "sys")
                .with_input(TaskInput::text("SLEEP"))
                .with_cancel(cancel)
                .with_timeout(Duration::from_secs(10)),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, AiError::Cancelled),
        "expected Cancelled, got {err:?}"
    );

    let speeds = dock
        .benchmark_models(&profile, &["acp-default".into()], 1, None, |_| {})
        .await;
    assert_eq!(speeds.len(), 1);
    assert!(speeds[0].ok);

    // Mid-flight CancelToken during benchmark_models must abort promptly
    let sleep_profile = mock_acp_profile(
        sleep_exe,
        SessionMode::OneShot,
        PermissionPolicy::DenyAll,
    );
    let bench_cancel = CancelToken::new();
    let bench_trigger = bench_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        bench_trigger.cancel();
    });
    let bench_started = Instant::now();
    let bench_res = dock
        .benchmark_models(
            &sleep_profile,
            &["m1".into(), "m2".into(), "m3".into()],
            2,
            Some(&bench_cancel),
            |_| {},
        )
        .await;
    assert!(bench_started.elapsed() < Duration::from_secs(2));
    assert!(bench_res.iter().all(|r| !r.ok));
}

async fn test_persistent_concurrent_inflight_not_killed_by_idle_reaper(
    dock: &AiDock,
    exe: &std::path::Path,
) {
    let work = TempDir::new().unwrap();
    let persistent = mock_acp_profile(
        exe,
        SessionMode::Persistent {
            session_key: "inflight-ttl-race".into(),
            idle_timeout: Some(Duration::from_millis(120)),
        },
        PermissionPolicy::DenyAll,
    );

    // Warm the persistent process so both turns share the same live entry.
    let warm = dock
        .dispatch(
            &persistent,
            TaskDispatch::new("warm", "sys")
                .with_input(TaskInput::text("ping"))
                .with_working_dir(work.path()),
        )
        .await
        .expect("warm persistent turn");
    let warm_pid = extract_field(&warm.text, "pid").to_owned();
    let warm_sid = extract_field(&warm.text, "sid").to_owned();

    // Queue a 50ms turn ahead of a 400ms turn on the same session_key.
    // While the 400ms turn is still executing, the 50ms turn finishes first;
    // the idle reaper (120ms) MUST NOT evict/kill the process mid-turn.
    let dock_fast = dock.clone();
    let prof_fast = persistent.clone();
    let wd_fast = work.path().to_path_buf();
    let fast_task = tokio::spawn(async move {
        dock_fast
            .dispatch(
                &prof_fast,
                TaskDispatch::new("fast", "sys")
                    .with_input(TaskInput::text("FAST_50"))
                    .with_working_dir(wd_fast),
            )
            .await
    });

    tokio::time::sleep(Duration::from_millis(10)).await;

    let dock_slow = dock.clone();
    let prof_slow = persistent.clone();
    let wd_slow = work.path().to_path_buf();
    let slow_task = tokio::spawn(async move {
        dock_slow
            .dispatch(
                &prof_slow,
                TaskDispatch::new("slow", "sys")
                    .with_input(TaskInput::text("SLOW_400"))
                    .with_working_dir(wd_slow),
            )
            .await
    });

    let fast_res = fast_task.await.unwrap().expect("fast concurrent turn");
    let slow_res = slow_task.await.unwrap().expect("slow concurrent turn");
    assert_eq!(extract_field(&fast_res.text, "pid"), warm_pid);
    assert_eq!(
        extract_field(&slow_res.text, "pid"),
        warm_pid,
        "idle reaper must not kill persistent ACP child while another turn is \
         still in flight"
    );
    assert_eq!(extract_field(&slow_res.text, "sid"), warm_sid);

    dock.close_persistent_session("inflight-ttl-race")
        .await
        .unwrap();
}

async fn test_persistent_http_mcp_strict_capability_gating(
    dock: &AiDock,
    exe: &std::path::Path,
) {
    let work = TempDir::new().unwrap();
    let http_mcp =
        McpServerSpec::http("remote-http", "http://127.0.0.1:9999/mcp");

    // 1. Fresh Persistent session with Strict policy rejects HTTP MCP when
    //    agent advertises mcpCapabilities.http == false.
    let strict_profile = mock_acp_profile(
        exe,
        SessionMode::Persistent {
            session_key: "http-mcp-strict-fresh".into(),
            idle_timeout: Some(Duration::from_secs(30)),
        },
        PermissionPolicy::DenyAll,
    );
    let fresh_err = dock
        .dispatch(
            &strict_profile,
            TaskDispatch::new("strict-http-fresh", "sys")
                .with_input(TaskInput::text("hi"))
                .with_working_dir(work.path())
                .with_mcp_server(http_mcp.clone())
                .with_capability_policy(CapabilityPolicy::Strict),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(fresh_err, AiError::UnsupportedCapability(_)),
        "expected UnsupportedCapability for fresh Strict HTTP MCP, got {fresh_err:?}"
    );
    dock.close_persistent_session("http-mcp-strict-fresh")
        .await
        .unwrap();

    // 2. BestEffort turn 1 followed by Strict turn 2 on the same session_key
    //    must still enforce Strict HTTP MCP capability rejection.
    let shared_profile = mock_acp_profile(
        exe,
        SessionMode::Persistent {
            session_key: "http-mcp-strict-reuse".into(),
            idle_timeout: Some(Duration::from_secs(30)),
        },
        PermissionPolicy::DenyAll,
    );
    let best_res = dock
        .dispatch(
            &shared_profile,
            TaskDispatch::new("best-http-1", "sys")
                .with_input(TaskInput::text("turn 1"))
                .with_working_dir(work.path())
                .with_mcp_server(http_mcp.clone())
                .with_capability_policy(CapabilityPolicy::BestEffort),
        )
        .await
        .expect("BestEffort HTTP MCP turn 1 should warn and succeed");
    assert!(
        !best_res.warnings.is_empty(),
        "expected BestEffort HTTP MCP warning"
    );

    let reused_err = dock
        .dispatch(
            &shared_profile,
            TaskDispatch::new("strict-http-2", "sys")
                .with_input(TaskInput::text("turn 2"))
                .with_working_dir(work.path())
                .with_mcp_server(http_mcp)
                .with_capability_policy(CapabilityPolicy::Strict),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(reused_err, AiError::UnsupportedCapability(_)),
        "expected UnsupportedCapability on reused Persistent Strict turn 2, got {reused_err:?}"
    );
    dock.close_persistent_session("http-mcp-strict-reuse")
        .await
        .unwrap();
}

async fn test_acp_auth_probe_authenticate_and_probe_options(
    dock: &AiDock,
    normal_exe: &std::path::Path,
    auth_exe: &std::path::Path,
    slow_auth_exe: &std::path::Path,
    slow_init_exe: &std::path::Path,
) {
    let normal_profile = mock_acp_profile(
        normal_exe,
        SessionMode::OneShot,
        PermissionPolicy::DenyAll,
    );
    let auth_profile = mock_acp_profile(
        auth_exe,
        SessionMode::OneShot,
        PermissionPolicy::DenyAll,
    );
    let slow_auth_profile = mock_acp_profile(
        slow_auth_exe,
        SessionMode::OneShot,
        PermissionPolicy::DenyAll,
    );
    let slow_init_profile = mock_acp_profile(
        slow_init_exe,
        SessionMode::OneShot,
        PermissionPolicy::DenyAll,
    );

    // 1. Normal server reports authenticated = true
    let ok_status = dock
        .probe_acp_auth(&normal_profile, ProbeOptions::default())
        .await
        .expect("probe_acp_auth normal");
    assert!(ok_status.handshake_ok);
    assert!(ok_status.authenticated);
    assert_eq!(ok_status.agent_name, "mock-acp");
    assert_eq!(ok_status.agent_version.as_deref(), Some("1.2.3"));

    // 2. Auth-required server reports authenticated = false and only Agent authMethods
    let unauth_status = dock
        .probe_acp_auth(&auth_profile, ProbeOptions::default())
        .await
        .expect("probe_acp_auth auth-required");
    assert!(unauth_status.handshake_ok);
    assert!(!unauth_status.authenticated);
    assert!(unauth_status.detail.is_some());
    assert_eq!(
        unauth_status.auth_methods,
        vec![AcpAuthMethod {
            id: "oauth".into(),
            name: "OAuth Login".into(),
            description: Some("Sign in via browser".into()),
        }]
    );

    // 3. Terminal or unknown method_id rejected with InvalidConfig
    let term_err = dock
        .authenticate_acp(&auth_profile, "term-only", ProbeOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(term_err, AiError::InvalidConfig(_)));

    let unknown_err = dock
        .authenticate_acp(
            &auth_profile,
            "missing-method",
            ProbeOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(unknown_err, AiError::InvalidConfig(_)));

    // 4. Interactive authenticate with "oauth" succeeds and passes session/new
    let authed = dock
        .authenticate_acp(&auth_profile, "oauth", ProbeOptions::default())
        .await
        .expect("authenticate_acp oauth");
    assert!(authed.handshake_ok);
    assert!(authed.authenticated);

    // 5. Slow authenticate respects CancelToken and custom timeout
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger.cancel();
    });
    let cancel_err = dock
        .authenticate_acp(
            &slow_auth_profile,
            "oauth",
            ProbeOptions::default()
                .with_timeout(Duration::from_secs(10))
                .with_cancel(cancel),
        )
        .await
        .unwrap_err();
    assert!(matches!(cancel_err, AiError::Cancelled));

    let timeout_err = dock
        .authenticate_acp(
            &slow_auth_profile,
            "oauth",
            ProbeOptions::default().with_timeout(Duration::from_millis(80)),
        )
        .await
        .unwrap_err();
    assert!(matches!(timeout_err, AiError::Timeout(_)));

    // 6. test_connection_with_options & discover_models_with_options honor ProbeOptions
    let conn_cancel = CancelToken::new();
    let conn_trigger = conn_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        conn_trigger.cancel();
    });
    let conn_cancel_err = dock
        .test_connection_with_options(
            &slow_init_profile,
            ProbeOptions::default()
                .with_timeout(Duration::from_secs(10))
                .with_cancel(conn_cancel),
        )
        .await
        .unwrap_err();
    assert!(matches!(conn_cancel_err, AiError::Cancelled));

    let disc_timeout_err = dock
        .discover_models_with_options(
            &slow_init_profile,
            ProbeOptions::default().with_timeout(Duration::from_millis(80)),
        )
        .await
        .unwrap_err();
    assert!(matches!(disc_timeout_err, AiError::Timeout(_)));

    // 7. probe_model with empty string does NOT fall back to profile.model
    let with_bad_model = ProviderProfile::Acp {
        spec_id: "custom".into(),
        command_override: Some(normal_exe.to_string_lossy().into_owned()),
        args_override: Some(vec![]),
        model: Some("nonexistent-model".into()),
        session_mode_override: Some(SessionMode::OneShot),
        permission_policy_override: Some(PermissionPolicy::DenyAll),
    };
    let speeds = dock
        .benchmark_models(&with_bad_model, &[String::new()], 1, None, |_| {})
        .await;
    assert!(speeds[0].ok);
}

fn main() {
    if std::env::var_os("AI_DOCK_MOCK_ACP").is_some() {
        run_mock_acp_server();
    }

    // Set `AI_DOCK_MOCK_ACP=1` only after confirming we are the test parent?
    // No — we must NOT mutate process env globally if parallel; instead spawn
    // via a tiny wrapper OR pass env via `ProviderProfile::Acp`? Wait:
    // `ProviderProfile::Acp` doesn't have an `env` field! Let's create a tiny
    // per-tempdir wrapper script calling `current_exe` with `AI_DOCK_MOCK_ACP=1`!
    let exe_dir = TempDir::new().expect("temp dir");
    let self_exe = std::env::current_exe().expect("current_exe");

    #[cfg(unix)]
    let (
        launcher,
        sleep_launcher,
        auth_launcher,
        slow_auth_launcher,
        slow_init_launcher,
    ) = {
        use std::os::unix::fs::PermissionsExt;
        let write_sh = |name: &str, env_prefix: &str| {
            let p = exe_dir.path().join(name);
            let body = format!(
                "#!/bin/sh\nAI_DOCK_MOCK_ACP=1 {env_prefix} exec \"{}\" \"$@\"\n",
                self_exe.display()
            );
            std::fs::write(&p, body).unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };
        (
            write_sh("mock-acp-launcher", ""),
            write_sh("mock-acp-sleep-launcher", "AI_DOCK_ACP_SLEEP_PROMPT=1"),
            write_sh("mock-acp-auth-launcher", "AI_DOCK_ACP_AUTH_REQUIRED=1"),
            write_sh(
                "mock-acp-slow-auth-launcher",
                "AI_DOCK_ACP_AUTH_REQUIRED=1 AI_DOCK_ACP_AUTH_SLEEP=1",
            ),
            write_sh("mock-acp-slow-init-launcher", "AI_DOCK_ACP_INIT_SLEEP=1"),
        )
    };
    #[cfg(windows)]
    let (
        launcher,
        sleep_launcher,
        auth_launcher,
        slow_auth_launcher,
        slow_init_launcher,
    ) = {
        let write_cmd = |name: &str, extra_env: &[(&str, &str)]| {
            let p = exe_dir.path().join(format!("{name}.cmd"));
            let mut body =
                String::from("@echo off\r\nset \"AI_DOCK_MOCK_ACP=1\"\r\n");
            for (k, v) in extra_env {
                body.push_str(&format!("set \"{k}={v}\"\r\n"));
            }
            body.push_str(&format!("\"{}\" %*\r\n", self_exe.display()));
            std::fs::write(&p, body).unwrap();
            p
        };
        (
            write_cmd("mock-acp-launcher", &[]),
            write_cmd(
                "mock-acp-sleep-launcher",
                &[("AI_DOCK_ACP_SLEEP_PROMPT", "1")],
            ),
            write_cmd(
                "mock-acp-auth-launcher",
                &[("AI_DOCK_ACP_AUTH_REQUIRED", "1")],
            ),
            write_cmd(
                "mock-acp-slow-auth-launcher",
                &[
                    ("AI_DOCK_ACP_AUTH_REQUIRED", "1"),
                    ("AI_DOCK_ACP_AUTH_SLEEP", "1"),
                ],
            ),
            write_cmd(
                "mock-acp-slow-init-launcher",
                &[("AI_DOCK_ACP_INIT_SLEEP", "1")],
            ),
        )
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async {
        let dock = AiDock::new(AiRegistry::with_builtins().build())
            .expect("AiDock::new");

        eprintln!(
            "running e2e_acp_runtime::connection_and_oneshot_vs_persistent ..."
        );
        test_connection_and_oneshot_vs_persistent(&dock, &launcher).await;
        eprintln!(
            "running e2e_acp_runtime::permission_policies_and_capabilities ..."
        );
        test_permission_policies_and_capabilities(&dock, &launcher).await;
        eprintln!("running e2e_acp_runtime::cancel_discover_and_benchmark ...");
        test_cancel_discover_and_benchmark(&dock, &launcher, &sleep_launcher)
            .await;
        eprintln!(
            "running e2e_acp_runtime::persistent_concurrent_inflight_not_killed_by_idle_reaper ..."
        );
        test_persistent_concurrent_inflight_not_killed_by_idle_reaper(
            &dock, &launcher,
        )
        .await;
        eprintln!(
            "running e2e_acp_runtime::persistent_http_mcp_strict_capability_gating ..."
        );
        test_persistent_http_mcp_strict_capability_gating(&dock, &launcher)
            .await;
        eprintln!(
            "running e2e_acp_runtime::acp_auth_probe_authenticate_and_probe_options ..."
        );
        test_acp_auth_probe_authenticate_and_probe_options(
            &dock,
            &launcher,
            &auth_launcher,
            &slow_auth_launcher,
            &slow_init_launcher,
        )
        .await;
        eprintln!("e2e_acp_runtime: all tests passed");
    });
}
