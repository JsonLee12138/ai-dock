//! README §4.B, §8, §9: ADK runtime E2E tests against loopback HTTP/SSE mock
//! servers (`OpenAI`, Anthropic, Gemini, Custom Gateway hooks, Tools, Skills,
//! Subagents, `CancelToken`, and optional `adk-mcp` HTTP MCP server).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ai_dock::{
    AiDock, AiError, AiEvent, AiRegistry, AiStage, ApiAuth, ApiCallContext,
    ApiPreset, ApiProbeHooks, ApiProtocol, ApiRequestContext, ApiRequestHook,
    AuthContext, CancelToken, CapabilityPolicy, CustomLlmFactory,
    DiscoveredModel, IsolationPolicy, McpServerSpec, ModelSpeedResult,
    ProbeOptions, ProviderProfile, SessionMode, SkillInjectionMode, SkillSpec,
    SubagentSpec, SubagentTarget, TaskDispatch, TaskInput, TaskResult,
    TokenUsage, ToolCallStatus, ToolDef, ToolExecutor,
};
use futures::stream;
use http::{HeaderMap, HeaderValue};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

// ---------------------------------------------------------------------------
// Minimal loopback HTTP/1.1 + SSE mock server
// ---------------------------------------------------------------------------

struct HttpReq {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

struct HttpResp {
    status: u16,
    content_type: &'static str,
    extra_headers: Vec<(String, String)>,
    chunks: Vec<Vec<u8>>,
    delay_between_chunks: Option<Duration>,
}

impl HttpResp {
    fn json(status: u16, val: &serde_json::Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            extra_headers: Vec::new(),
            chunks: vec![serde_json::to_vec(val).unwrap()],
            delay_between_chunks: None,
        }
    }

    fn sse(events: Vec<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            extra_headers: Vec::new(),
            chunks: events.into_iter().map(String::into_bytes).collect(),
            delay_between_chunks: None,
        }
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<HttpReq> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).await.ok()?;
    if n == 0 {
        return None;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();

    let mut headers = HashMap::new();
    let mut content_length = 0_usize;
    let mut is_chunked = false;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.ok()?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            } else if key == "transfer-encoding"
                && val.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
            headers.insert(key, val);
        }
    }

    let body = if is_chunked {
        let mut collected = Vec::new();
        loop {
            let mut size_line = String::new();
            reader.read_line(&mut size_line).await.ok()?;
            let hex = size_line.trim().split(';').next().unwrap_or("0");
            let len = usize::from_str_radix(hex, 16).unwrap_or(0);
            if len == 0 {
                let mut trail = String::new();
                let _ = reader.read_line(&mut trail).await;
                break;
            }
            let mut buf = vec![0_u8; len];
            reader.read_exact(&mut buf).await.ok()?;
            collected.extend_from_slice(&buf);
            let mut crlf = [0_u8; 2];
            let _ = reader.read_exact(&mut crlf).await;
        }
        String::from_utf8_lossy(&collected).into_owned()
    } else if content_length > 0 {
        let mut buf = vec![0_u8; content_length];
        reader.read_exact(&mut buf).await.ok()?;
        String::from_utf8_lossy(&buf).into_owned()
    } else {
        String::new()
    };

    Some(HttpReq {
        method,
        path,
        headers,
        body,
    })
}

async fn write_http_response(stream: &mut TcpStream, resp: HttpResp) {
    let reason = match resp.status {
        200 => "OK",
        202 => "Accepted",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Error",
    };

    if resp.content_type == "text/event-stream" {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: text/event-stream\r\n\
             Cache-Control: no-cache\r\nConnection: close\r\n",
            resp.status, reason
        );
        for (k, v) in &resp.extra_headers {
            let _ = write!(head, "{k}: {v}\r\n");
        }
        head.push_str("\r\n");
        if stream.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        for chunk in resp.chunks {
            if let Some(delay) = resp.delay_between_chunks {
                tokio::time::sleep(delay).await;
            }
            if stream.write_all(&chunk).await.is_err() {
                return;
            }
            let _ = stream.flush().await;
        }
    } else {
        if let Some(delay) = resp.delay_between_chunks {
            tokio::time::sleep(delay).await;
        }
        let body: Vec<u8> = resp.chunks.into_iter().flatten().collect();
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
             Connection: close\r\n",
            resp.status,
            reason,
            resp.content_type,
            body.len()
        );
        for (k, v) in &resp.extra_headers {
            let _ = write!(head, "{k}: {v}\r\n");
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(&body).await;
        let _ = stream.flush().await;
    }
}

async fn spawn_mock_server<F>(handler: F) -> String
where
    F: Fn(HttpReq) -> HttpResp + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                if let Some(req) = read_http_request(&mut stream).await {
                    let resp = handler(req);
                    write_http_response(&mut stream, resp).await;
                }
            });
        }
    });

    format!("http://{addr}")
}

fn openai_sse_text(chunks: &[&str], comments: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for c in comments {
        out.push(format!(": {c}\n\n"));
    }
    for (idx, chunk) in chunks.iter().enumerate() {
        let delta = if idx == 0 {
            serde_json::json!({ "role": "assistant", "content": chunk })
        } else {
            serde_json::json!({ "content": chunk })
        };
        let payload = serde_json::json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": null }]
        });
        out.push(format!("data: {payload}\n\n"));
    }
    let finish = serde_json::json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
    });
    out.push(format!("data: {finish}\n\n"));
    out.push("data: [DONE]\n\n".into());
    out
}

fn openai_sse_tool_call(
    call_id: &str,
    name: &str,
    args_json: &str,
) -> Vec<String> {
    let c1 = serde_json::json!({
        "id": "chatcmpl-tc",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": { "name": name, "arguments": args_json }
                }]
            },
            "finish_reason": null
        }]
    });
    let c2 = serde_json::json!({
        "id": "chatcmpl-tc",
        "object": "chat.completion.chunk",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
    });
    vec![
        format!("data: {c1}\n\n"),
        format!("data: {c2}\n\n"),
        "data: [DONE]\n\n".into(),
    ]
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn endpoint_security_normalization_discovery_and_benchmark() {
    let base = spawn_mock_server(|req| {
        if req.method == "GET" && req.path.ends_with("/models") {
            return HttpResp::json(
                200,
                &serde_json::json!({
                    "object": "list",
                    "data": [
                        { "id": "gpt-5.2" },
                        { "id": "gpt-5.2" },
                        { "id": "gpt-4o-mini" }
                    ]
                }),
            );
        }
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            return HttpResp::sse(openai_sse_text(&["pong"], &[]));
        }
        HttpResp::json(404, &serde_json::json!({"error": "not found"}))
    })
    .await;

    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    // Non-loopback http:// must be rejected with AiError::InsecureEndpoint
    let secret = "sk-do-not-leak-secret-4242";
    let insecure_profile = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: Some("http://llm.corp.example.com/v1".into()),
        api_key: Some(secret.into()),
        model: Some("gpt-5.2".into()),
        extra_headers: vec![],
    };
    let err = dock.test_connection(&insecure_profile).await.unwrap_err();
    assert!(
        matches!(err, AiError::InsecureEndpoint(_)),
        "expected InsecureEndpoint, got {err:?}"
    );
    assert!(!err.to_string().contains(secret));

    // Loopback http:// allowed even when allow_insecure_http=false, and `/chat/completions`
    // suffix is normalized cleanly.
    let loopback_profile = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: Some(format!("{base}/v1/chat/completions")),
        api_key: Some("sk-local".into()),
        model: Some("gpt-5.2".into()),
        extra_headers: vec![],
    };

    let conn = dock
        .test_connection(&loopback_profile)
        .await
        .expect("loopback test_connection");
    assert!(conn.ok);

    let disc = dock
        .discover_models(&loopback_profile)
        .await
        .expect("discover_models");
    let ids: Vec<&str> = disc.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&"gpt-5.2"));
    assert!(ids.contains(&"gpt-4o-mini"));

    let progress = Arc::new(Mutex::new(Vec::<String>::new()));
    let prog_sink = Arc::clone(&progress);
    let speeds = dock
        .benchmark_models(
            &loopback_profile,
            &["gpt-5.2".into(), "gpt-4o-mini".into()],
            2,
            None,
            move |res| prog_sink.lock().unwrap().push(res.model.clone()),
        )
        .await;
    assert_eq!(speeds.len(), 2);
    assert!(speeds.iter().all(|s| s.ok && s.ttft_ms.is_some()));
    assert_eq!(progress.lock().unwrap().len(), 2);

    // Pre-cancelled benchmark exits early without errors
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancelled_speeds = dock
        .benchmark_models(
            &loopback_profile,
            &["gpt-5.2".into()],
            1,
            Some(&cancel),
            |_| {},
        )
        .await;
    assert!(
        cancelled_speeds.is_empty() || !cancelled_speeds[0].ok,
        "pre-cancelled benchmark should not succeed"
    );
}

#[tokio::test]
async fn anthropic_and_gemini_protocols_work_end_to_end() {
    let base = spawn_mock_server(|req| {
        if req.method == "GET" && req.path.starts_with("/v1/models") {
            return HttpResp::json(
                200,
                &serde_json::json!({
                    "data": [{ "id": "claude-sonnet-4-6", "display_name": "Claude Sonnet 4.6" }]
                }),
            );
        }
        if req.method == "POST" && req.path.starts_with("/v1/messages") {
            let events = vec![
                format!(
                    "event: message_start\ndata: {}\n\n",
                    serde_json::json!({
                        "type": "message_start",
                        "message": {
                            "id": "msg_1",
                            "type": "message",
                            "role": "assistant",
                            "model": "claude-sonnet-4-6",
                            "content": [],
                            "stop_reason": null,
                            "stop_sequence": null,
                            "usage": { "input_tokens": 5, "output_tokens": 0 }
                        }
                    })
                ),
                format!(
                    "event: content_block_start\ndata: {}\n\n",
                    serde_json::json!({
                        "type": "content_block_start",
                        "index": 0,
                        "content_block": { "type": "text", "text": "" }
                    })
                ),
                format!(
                    "event: content_block_delta\ndata: {}\n\n",
                    serde_json::json!({
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": { "type": "text_delta", "text": "anthropic ok" }
                    })
                ),
                format!(
                    "event: content_block_stop\ndata: {}\n\n",
                    serde_json::json!({ "type": "content_block_stop", "index": 0 })
                ),
                format!(
                    "event: message_delta\ndata: {}\n\n",
                    serde_json::json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": "end_turn" },
                        "usage": { "output_tokens": 2 }
                    })
                ),
                format!(
                    "event: message_stop\ndata: {}\n\n",
                    serde_json::json!({ "type": "message_stop" })
                ),
            ];
            return HttpResp::sse(events);
        }
        if req.method == "GET" && req.path.starts_with("/v1beta/models") {
            return HttpResp::json(
                200,
                &serde_json::json!({
                    "models": [{ "name": "models/gemini-2.5-pro", "displayName": "Gemini 2.5 Pro" }]
                }),
            );
        }
        if req.method == "POST"
            && (req.path.contains(":streamGenerateContent")
                || req.path.contains(":generateContent"))
        {
            let payload = serde_json::json!({
                "candidates": [{
                    "content": { "role": "model", "parts": [{ "text": "gemini ok" }] },
                    "finishReason": "STOP"
                }]
            });
            return HttpResp::sse(vec![format!("data: {payload}\n\n")]);
        }
        HttpResp::json(404, &serde_json::json!({"error": req.path}))
    })
    .await;

    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    let anthropic_profile = ProviderProfile::AdkApi {
        preset_id: "anthropic".into(),
        protocol_override: None,
        base_url_override: Some(base.clone()),
        api_key: Some("sk-ant-test".into()),
        model: Some("claude-sonnet-4-6".into()),
        extra_headers: vec![],
    };
    let ant_models = dock.discover_models(&anthropic_profile).await.unwrap();
    assert!(
        ant_models
            .models
            .iter()
            .any(|m| m.id == "claude-sonnet-4-6")
    );
    let ant_res = dock
        .dispatch(
            &anthropic_profile,
            TaskDispatch::new("ant", "sys").with_input(TaskInput::text("hi")),
        )
        .await
        .expect("anthropic dispatch");
    assert_eq!(ant_res.text, "anthropic ok");

    let gemini_profile = ProviderProfile::AdkApi {
        preset_id: "gemini".into(),
        protocol_override: None,
        base_url_override: Some(base),
        api_key: Some("AIza-test".into()),
        model: Some("gemini-2.5-pro".into()),
        extra_headers: vec![],
    };
    let gem_models = dock.discover_models(&gemini_profile).await.unwrap();
    assert!(
        gem_models
            .models
            .iter()
            .any(|m| m.id.contains("gemini-2.5-pro"))
    );
    let gem_res = dock
        .dispatch(
            &gemini_profile,
            TaskDispatch::new("gem", "sys").with_input(TaskInput::text("hi")),
        )
        .await
        .expect("gemini dispatch");
    assert_eq!(gem_res.text, "gemini ok");
}

// ---------------------------------------------------------------------------
// README §4.B Custom Cloud Gateway Hooks (ApiAuth + ApiRequestHook +
// ApiProbeHooks + CustomLlmFactory)
// ---------------------------------------------------------------------------

struct CloudGatewayState {
    jwt: Mutex<String>,
    refresh_count: AtomicUsize,
    after_run_called: AtomicBool,
}

struct MockCloudAuth {
    state: Arc<CloudGatewayState>,
}

#[async_trait::async_trait]
impl ApiAuth for MockCloudAuth {
    async fn apply_auth(
        &self,
        headers: &mut HeaderMap,
        _ctx: &AuthContext<'_>,
    ) -> Result<(), AiError> {
        let token = self.state.jwt.lock().unwrap().clone();
        headers.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        Ok(())
    }

    async fn on_unauthorized(
        &self,
        _status: u16,
        _body: &str,
    ) -> Result<bool, AiError> {
        self.state.refresh_count.fetch_add(1, Ordering::Relaxed);
        *self.state.jwt.lock().unwrap() = "fresh-jwt".into();
        Ok(true)
    }
}

struct MockCloudHook;

#[async_trait::async_trait]
impl ApiRequestHook for MockCloudHook {
    async fn before_request(
        &self,
        ctx: &mut ApiRequestContext<'_>,
    ) -> Result<(), AiError> {
        ctx.headers.insert(
            "X-App-Session",
            HeaderValue::from_str(ctx.session_id).unwrap(),
        );
        if let Some(obj) = ctx.body.as_object_mut() {
            obj.insert("x_hooked".into(), serde_json::json!(true));
        }
        Ok(())
    }

    fn on_sse_comment(&self, comment: &str, emit: &dyn Fn(AiEvent)) {
        if comment.contains("\"thinking\"") {
            emit(AiEvent::Stage(AiStage::Thinking));
        }
    }
}

struct MockProbeHooks {
    state: Arc<CloudGatewayState>,
}

#[async_trait::async_trait]
impl ApiProbeHooks for MockProbeHooks {
    async fn discover_models(
        &self,
        _ctx: &ApiCallContext<'_>,
    ) -> Option<Result<Vec<DiscoveredModel>, AiError>> {
        Some(Ok(vec![DiscoveredModel {
            id: "virtual-cloud-pro".into(),
            label: "Virtual Cloud Pro".into(),
            provider: Some("my-cloud".into()),
        }]))
    }

    async fn probe_model(
        &self,
        _ctx: &ApiCallContext<'_>,
        model: &str,
    ) -> Option<Result<ModelSpeedResult, AiError>> {
        Some(Ok(ModelSpeedResult {
            model: model.to_owned(),
            ok: true,
            elapsed_ms: 12,
            ttft_ms: Some(5),
            budget_exhausted: false,
            detail: "custom probe".into(),
        }))
    }

    async fn after_run(&self, outcome: &Result<TaskResult, AiError>) {
        if outcome.is_ok() {
            self.state.after_run_called.store(true, Ordering::Release);
        }
    }
}

#[tokio::test]
async fn custom_cloud_gateway_hooks_401_refresh_and_sse_comments() {
    let saw_hooked_body = Arc::new(AtomicBool::new(false));
    let saw_session_header = Arc::new(AtomicBool::new(false));
    let fresh_attempts = Arc::new(AtomicUsize::new(0));
    let body_flag = Arc::clone(&saw_hooked_body);
    let hdr_flag = Arc::clone(&saw_session_header);
    let fresh_counter = Arc::clone(&fresh_attempts);

    let base = spawn_mock_server(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            let auth = req.headers.get("authorization").map(String::as_str);
            if auth != Some("Bearer fresh-jwt") {
                return HttpResp::json(
                    401,
                    &serde_json::json!({"error": "expired jwt"}),
                );
            }
            if fresh_counter.fetch_add(1, Ordering::AcqRel) == 0 {
                return HttpResp::json(
                    503,
                    &serde_json::json!({"error": "transient unavailable"}),
                );
            }
            if req.headers.contains_key("x-app-session") {
                hdr_flag.store(true, Ordering::Release);
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&req.body)
                && v.get("x_hooked") == Some(&serde_json::json!(true))
            {
                body_flag.store(true, Ordering::Release);
            }
            return HttpResp::sse(openai_sse_text(
                &["<think>cloud thought</think>cloud ok"],
                &["app-stage {\"stage\":\"thinking\"}"],
            ));
        }
        HttpResp::json(404, &serde_json::json!({}))
    })
    .await;

    let state = Arc::new(CloudGatewayState {
        jwt: Mutex::new("stale-jwt".into()),
        refresh_count: AtomicUsize::new(0),
        after_run_called: AtomicBool::new(false),
    });

    let preset =
        ApiPreset::new("my-cloud", "My App Cloud", ApiProtocol::OpenAi)
            .with_base_url(format!("{base}/v1"))
            .with_default_model("virtual-cloud-pro")
            .with_locked_endpoint(true)
            .with_requires_api_key(false)
            .with_auth(Arc::new(MockCloudAuth {
                state: Arc::clone(&state),
            }))
            .with_request_hook(Arc::new(MockCloudHook))
            .with_probe_hooks(Arc::new(MockProbeHooks {
                state: Arc::clone(&state),
            }));

    let dock = AiDock::new(
        AiRegistry::with_builtins()
            .register_api_preset(preset)
            .build(),
    )
    .expect("AiDock::new");

    let profile = ProviderProfile::AdkApi {
        preset_id: "my-cloud".into(),
        protocol_override: None,
        base_url_override: None,
        api_key: None,
        model: None,
        extra_headers: vec![],
    };

    // ProbeHooks overrides discover_models & benchmark_models
    let disc = dock.discover_models(&profile).await.unwrap();
    assert_eq!(disc.models[0].id, "virtual-cloud-pro");

    let speeds = dock
        .benchmark_models(
            &profile,
            &["virtual-cloud-pro".into()],
            1,
            None,
            |_| {},
        )
        .await;
    assert_eq!(speeds[0].detail, "custom probe");

    // Dispatch triggers 401 -> on_unauthorized -> replay -> SSE comment -> after_run
    let events = Arc::new(Mutex::new(Vec::<AiEvent>::new()));
    let sink = Arc::clone(&events);
    let res = dock
        .dispatch(
            &profile,
            TaskDispatch::new("cloud-task", "sys")
                .with_input(TaskInput::text("run"))
                .with_on_event(move |ev| sink.lock().unwrap().push(ev)),
        )
        .await
        .expect("cloud gateway dispatch");

    assert_eq!(res.text, "cloud ok");
    assert_eq!(res.reasoning.as_deref(), Some("cloud thought"));
    assert_eq!(state.refresh_count.load(Ordering::Relaxed), 1);
    assert_eq!(fresh_attempts.load(Ordering::Acquire), 2);
    assert!(saw_session_header.load(Ordering::Acquire));
    assert!(saw_hooked_body.load(Ordering::Acquire));
    assert!(state.after_run_called.load(Ordering::Acquire));
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&AiEvent::Stage(AiStage::Thinking))
    );
}

struct EchoCustomLlm(&'static str);

#[async_trait::async_trait]
impl adk_core::Llm for EchoCustomLlm {
    fn name(&self) -> &str {
        self.0
    }

    async fn generate_content(
        &self,
        _req: adk_core::LlmRequest,
        _stream: bool,
    ) -> adk_core::Result<adk_core::LlmResponseStream> {
        let resp = adk_core::LlmResponse {
            content: Some(adk_core::Content {
                role: "model".into(),
                parts: vec![adk_core::Part::Text {
                    text: "from custom llm factory".into(),
                }],
            }),
            turn_complete: true,
            finish_reason: Some(adk_core::FinishReason::Stop),
            ..Default::default()
        };
        Ok(Box::pin(stream::iter(vec![Ok(resp)])))
    }
}

struct MockLlmFactory;

#[async_trait::async_trait]
impl CustomLlmFactory for MockLlmFactory {
    async fn create_llm(
        &self,
        _ctx: &ApiCallContext<'_>,
    ) -> Result<Arc<dyn adk_core::Llm>, AiError> {
        Ok(Arc::new(EchoCustomLlm("echo-custom-llm")))
    }
}

#[tokio::test]
async fn custom_llm_factory_escape_hatch_executes_dispatch() {
    let preset = ApiPreset::new("hetero", "Heterogeneous", ApiProtocol::OpenAi)
        .with_base_url("https://hetero.example.com")
        .with_default_model("hetero-1")
        .with_requires_api_key(false)
        .with_custom_llm_factory(Arc::new(MockLlmFactory));

    let dock = AiDock::new(
        AiRegistry::with_builtins()
            .register_api_preset(preset)
            .build(),
    )
    .unwrap();

    let profile = ProviderProfile::AdkApi {
        preset_id: "hetero".into(),
        protocol_override: None,
        base_url_override: None,
        api_key: None,
        model: None,
        extra_headers: vec![],
    };

    let res = dock
        .dispatch(
            &profile,
            TaskDispatch::new("factory-task", "sys")
                .with_input(TaskInput::text("ping")),
        )
        .await
        .expect("custom llm factory dispatch");
    assert_eq!(res.text, "from custom llm factory");
}

// ---------------------------------------------------------------------------
// In-process tool, Skills (progressive disclosure & inline), Subagents,
// Persistent session, and CancelToken
// ---------------------------------------------------------------------------

struct IndexTool {
    called: Arc<AtomicUsize>,
}

impl ToolExecutor for IndexTool {
    fn execute<'a>(
        &'a self,
        args: serde_json::Value,
    ) -> Pin<
        Box<dyn Future<Output = Result<serde_json::Value, String>> + Send + 'a>,
    > {
        Box::pin(async move {
            self.called.fetch_add(1, Ordering::Relaxed);
            Ok(serde_json::json!({ "indexed": args }))
        })
    }
}

#[tokio::test]
async fn isolated_dispatch_tools_skills_subagents_persistent_and_cancel() {
    let skill_dir = TempDir::new().unwrap();
    std::fs::create_dir_all(skill_dir.path().join("references")).unwrap();
    std::fs::write(
        skill_dir.path().join("SKILL.md"),
        "---\nname: safety-rules\ndescription: Read-only audit guidelines\n---\n\nAlways stay read-only.\n",
    )
    .unwrap();
    std::fs::write(
        skill_dir.path().join("references").join("checklist.md"),
        "- Check module boundaries\n",
    )
    .unwrap();

    let saw_subagent_prompt = Arc::new(AtomicBool::new(false));
    let saw_prior_turn = Arc::new(AtomicBool::new(false));
    let sub_flag = Arc::clone(&saw_subagent_prompt);
    let hist_flag = Arc::clone(&saw_prior_turn);

    let base = spawn_mock_server(move |req| {
        if req.method != "POST" || !req.path.ends_with("/chat/completions") {
            return HttpResp::json(404, &serde_json::json!({}));
        }
        let body: serde_json::Value =
            serde_json::from_str(&req.body).unwrap_or_default();
        let body_str = req.body.as_str();

        if body_str.contains("SLEEP_NOW") {
            return HttpResp {
                status: 200,
                content_type: "text/event-stream",
                extra_headers: Vec::new(),
                chunks: vec![
                    openai_sse_text(&["part1 "], &[])[0].clone().into_bytes(),
                    b"data: {\"id\":\"2\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"part2\"},\"finish_reason\":null}]}\n\n".to_vec(),
                    b"data: [DONE]\n\n".to_vec(),
                ],
                delay_between_chunks: Some(Duration::from_secs(3)),
            };
        }

        let msgs = body["messages"].as_array().cloned().unwrap_or_default();
        let has_tool_result = msgs.iter().any(|m| m["role"] == "tool");
        let is_subagent = body_str.contains("SUBAGENT_ISOLATED_INST");

        if is_subagent {
            sub_flag.store(true, Ordering::Release);
            return HttpResp::sse(openai_sse_text(&["git clean"], &[]));
        }

        if body_str.contains("TURN_ONE_MARKER") && body_str.contains("TURN_TWO") {
            hist_flag.store(true, Ordering::Release);
        }

        if body_str.contains("RUN_TOOLS_AND_SUBAGENT") && !has_tool_result {
            return HttpResp::sse(openai_sse_tool_call(
                "call_1",
                "fast_index",
                r#"{"path":"crates/core"}"#,
            ));
        }

        if body_str.contains("DELEGATE_SUBAGENT") && !has_tool_result {
            return HttpResp::sse(openai_sse_tool_call(
                "call_sub",
                "git_auditor",
                r#"{"request":"check git"}"#,
            ));
        }

        HttpResp::sse(openai_sse_text(&["dispatch done"], &[]))
    })
    .await;

    let dock =
        AiDock::new(AiRegistry::with_builtins().build()).expect("AiDock::new");

    let profile = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: Some(format!("{base}/v1")),
        api_key: Some("sk-test".into()),
        model: Some("gpt-5.2".into()),
        extra_headers: vec![],
    };

    // 1. In-process tool + SkillSpec::from_dir (ProgressiveDisclosure)
    let tool_called = Arc::new(AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::<AiEvent>::new()));
    let sink = Arc::clone(&events);

    let tool = ToolDef::new(
        "fast_index",
        "Index directory",
        serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }),
    )
    .with_executor(Arc::new(IndexTool {
        called: Arc::clone(&tool_called),
    }));

    let skill = SkillSpec::from_dir(skill_dir.path()).unwrap();

    let res = dock
        .dispatch(
            &profile,
            TaskDispatch::new("audit", "Audit code.")
                .with_input(TaskInput::text("RUN_TOOLS_AND_SUBAGENT"))
                .with_isolation(IsolationPolicy::Isolated)
                .with_in_process_tool(tool)
                .with_skill(skill)
                .with_skill_mode(SkillInjectionMode::ProgressiveDisclosure)
                .with_on_event(move |ev| sink.lock().unwrap().push(ev)),
        )
        .await
        .expect("in-process tool dispatch");

    assert_eq!(res.text, "dispatch done");
    assert_eq!(tool_called.load(Ordering::Relaxed), 1);
    assert!(res.tool_calls_made >= 1);
    assert!(events.lock().unwrap().iter().any(|e| matches!(
        e,
        AiEvent::ToolCall { name, status: ToolCallStatus::Completed }
            if name == "fast_index"
    )));

    // 2. SubagentSpec (Inherit)
    let sub_res = dock
        .dispatch(
            &profile,
            TaskDispatch::new("parent", "Delegate to git_auditor.")
                .with_input(TaskInput::text("DELEGATE_SUBAGENT"))
                .with_subagent(
                    SubagentSpec::new(
                        "git_auditor",
                        "Checks git cleanliness",
                        "SUBAGENT_ISOLATED_INST",
                    )
                    .with_target(SubagentTarget::Inherit)
                    .with_isolation(IsolationPolicy::Isolated),
                ),
        )
        .await
        .expect("subagent dispatch");
    assert_eq!(sub_res.text, "dispatch done");
    assert!(saw_subagent_prompt.load(Ordering::Acquire));

    // 3. Persistent session preserves conversation across turns
    let persist = SessionMode::Persistent {
        session_key: "adk-panel".into(),
        idle_timeout: None,
    };
    dock.dispatch(
        &profile,
        TaskDispatch::new("t1", "sys")
            .with_input(TaskInput::text("TURN_ONE_MARKER"))
            .with_session_mode(persist.clone()),
    )
    .await
    .unwrap();
    dock.dispatch(
        &profile,
        TaskDispatch::new("t2", "sys")
            .with_input(TaskInput::text("TURN_TWO"))
            .with_session_mode(persist),
    )
    .await
    .unwrap();
    assert!(saw_prior_turn.load(Ordering::Acquire));
    dock.close_persistent_session("adk-panel").await.unwrap();

    // 4. CancelToken aborts streaming promptly
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let err = dock
        .dispatch(
            &profile,
            TaskDispatch::new("cancel-adk", "sys")
                .with_input(TaskInput::text("SLEEP_NOW"))
                .with_cancel(cancel)
                .with_timeout(Duration::from_secs(10)),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, AiError::Cancelled), "got {err:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[cfg(not(feature = "adk-mcp"))]
#[tokio::test]
async fn adk_without_adk_mcp_gates_mcp_servers_by_capability_policy() {
    let base = spawn_mock_server(|req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            return HttpResp::sse(openai_sse_text(&["ok without mcp"], &[]));
        }
        HttpResp::json(404, &serde_json::json!({}))
    })
    .await;

    let dock = AiDock::new(AiRegistry::with_builtins().build()).unwrap();
    let profile = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: Some(format!("{base}/v1")),
        api_key: Some("sk-test".into()),
        model: Some("gpt-5.2".into()),
        extra_headers: vec![],
    };

    let strict_err = dock
        .dispatch(
            &profile,
            TaskDispatch::new("strict-mcp", "sys")
                .with_input(TaskInput::text("hi"))
                .with_mcp_server(McpServerSpec::http(
                    "srv",
                    "http://127.0.0.1:9999/mcp",
                ))
                .with_capability_policy(CapabilityPolicy::Strict),
        )
        .await
        .unwrap_err();
    assert!(matches!(strict_err, AiError::UnsupportedFeature("adk-mcp")));

    let best_res = dock
        .dispatch(
            &profile,
            TaskDispatch::new("best-mcp", "sys")
                .with_input(TaskInput::text("hi"))
                .with_mcp_server(McpServerSpec::http(
                    "srv",
                    "http://127.0.0.1:9999/mcp",
                ))
                .with_capability_policy(CapabilityPolicy::BestEffort),
        )
        .await
        .expect("BestEffort should warn when adk-mcp disabled");
    assert_ne!(best_res.warnings.len(), 0);
}

#[cfg(feature = "adk-mcp")]
#[tokio::test]
async fn adk_mcp_mounts_streamable_http_mcp_server_end_to_end() {
    let mcp_called = Arc::new(AtomicBool::new(false));
    let mcp_flag = Arc::clone(&mcp_called);

    let mcp_base = spawn_mock_server(move |req| {
        if req.method == "DELETE" {
            return HttpResp::json(200, &serde_json::json!({}));
        }
        if req.method != "POST" {
            return HttpResp {
                status: 405,
                content_type: "application/json",
                extra_headers: Vec::new(),
                chunks: vec![b"{}".to_vec()],
                delay_between_chunks: None,
            };
        }
        let msg: serde_json::Value =
            serde_json::from_str(&req.body).unwrap_or_default();
        let method = msg["method"].as_str().unwrap_or("");
        let id = msg.get("id").cloned();

        match method {
            "initialize" => HttpResp {
                status: 200,
                content_type: "application/json",
                extra_headers: vec![(
                    "Mcp-Session-Id".into(),
                    "mock-mcp-session-1".into(),
                )],
                chunks: vec![
                    serde_json::to_vec(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock-mcp", "version": "1.0.0" }
                        }
                    }))
                    .unwrap(),
                ],
                delay_between_chunks: None,
            },
            "notifications/initialized" => HttpResp {
                status: 202,
                content_type: "application/json",
                extra_headers: Vec::new(),
                chunks: Vec::new(),
                delay_between_chunks: None,
            },
            "tools/list" => HttpResp::json(
                200,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [{
                            "name": "ping_mcp",
                            "description": "Pings the mock MCP server",
                            "inputSchema": {
                                "type": "object",
                                "properties": { "msg": { "type": "string" } }
                            }
                        }]
                    }
                }),
            ),
            "tools/call" => {
                mcp_flag.store(true, Ordering::Release);
                HttpResp::json(
                    200,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": "mcp-pong" }],
                            "isError": false
                        }
                    }),
                )
            }
            _ => HttpResp::json(
                200,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {}
                }),
            ),
        }
    })
    .await;

    let llm_base = spawn_mock_server(|req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            let body: serde_json::Value =
                serde_json::from_str(&req.body).unwrap_or_default();
            let has_tool = body["messages"]
                .as_array()
                .is_some_and(|m| m.iter().any(|x| x["role"] == "tool"));
            if !has_tool {
                return HttpResp::sse(openai_sse_tool_call(
                    "call_mcp_1",
                    "ping_mcp",
                    r#"{"msg":"hello"}"#,
                ));
            }
            return HttpResp::sse(openai_sse_text(&["mcp done"], &[]));
        }
        HttpResp::json(404, &serde_json::json!({}))
    })
    .await;

    let dock = AiDock::new(AiRegistry::with_builtins().build()).unwrap();
    let profile = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: Some(format!("{llm_base}/v1")),
        api_key: Some("sk-test".into()),
        model: Some("gpt-5.2".into()),
        extra_headers: vec![],
    };

    let res = dock
        .dispatch(
            &profile,
            TaskDispatch::new("adk-mcp-test", "Call ping_mcp.")
                .with_input(TaskInput::text("call ping_mcp"))
                .with_mcp_server(McpServerSpec::http(
                    "mock-mcp",
                    format!("{mcp_base}/mcp"),
                ))
                .with_capability_policy(CapabilityPolicy::Strict),
        )
        .await
        .expect("adk-mcp dispatch");

    assert_eq!(res.text, "mcp done");
    assert!(mcp_called.load(Ordering::Acquire));
}

#[tokio::test]
async fn double_401_stops_after_one_replay_and_midflight_benchmark_cancels() {
    let always_401_base = spawn_mock_server(|req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            return HttpResp::json(
                401,
                &serde_json::json!({"error": "still unauthorized"}),
            );
        }
        if req.method == "GET" && req.path.ends_with("/models") {
            return HttpResp::json(
                401,
                &serde_json::json!({"error": "still unauthorized"}),
            );
        }
        HttpResp::json(404, &serde_json::json!({}))
    })
    .await;

    let slow_bench_base = spawn_mock_server(|req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            return HttpResp {
                status: 200,
                content_type: "text/event-stream",
                extra_headers: Vec::new(),
                chunks: openai_sse_text(&["late"], &[])
                    .into_iter()
                    .map(String::into_bytes)
                    .collect(),
                delay_between_chunks: Some(Duration::from_secs(3)),
            };
        }
        HttpResp::json(404, &serde_json::json!({}))
    })
    .await;

    let state = Arc::new(CloudGatewayState {
        jwt: Mutex::new("stale-jwt".into()),
        refresh_count: AtomicUsize::new(0),
        after_run_called: AtomicBool::new(false),
    });

    let preset_401 =
        ApiPreset::new("always-401", "Always 401", ApiProtocol::OpenAi)
            .with_base_url(format!("{always_401_base}/v1"))
            .with_default_model("m1")
            .with_requires_api_key(false)
            .with_auth(Arc::new(MockCloudAuth {
                state: Arc::clone(&state),
            }));
    let preset_ant_hook =
        ApiPreset::new("ant-hook", "Ant Hook", ApiProtocol::Anthropic)
            .with_base_url("https://ant.example.com")
            .with_request_hook(Arc::new(MockCloudHook));
    let preset_gem_auth =
        ApiPreset::new("gem-auth", "Gem Auth", ApiProtocol::Gemini)
            .with_base_url("https://gem.example.com")
            .with_auth(Arc::new(MockCloudAuth {
                state: Arc::clone(&state),
            }));

    let dock = AiDock::new(
        AiRegistry::with_builtins()
            .register_api_preset(preset_401)
            .register_api_preset(preset_ant_hook)
            .register_api_preset(preset_gem_auth)
            .build(),
    )
    .unwrap();

    // Double-401 must NOT infinite-loop replay in dispatch or discover_models.
    let profile_401 = ProviderProfile::AdkApi {
        preset_id: "always-401".into(),
        protocol_override: None,
        base_url_override: None,
        api_key: None,
        model: None,
        extra_headers: vec![],
    };
    let dispatch_err = dock
        .dispatch(
            &profile_401,
            TaskDispatch::new("d401", "sys").with_input(TaskInput::text("hi")),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        dispatch_err,
        AiError::Unauthorized { status: 401, .. }
    ));
    assert_eq!(state.refresh_count.load(Ordering::Relaxed), 1);

    state.refresh_count.store(0, Ordering::Relaxed);
    let disc_err = dock.discover_models(&profile_401).await.unwrap_err();
    assert!(matches!(
        disc_err,
        AiError::Unauthorized { status: 401, .. }
    ));
    assert_eq!(state.refresh_count.load(Ordering::Relaxed), 1);

    // Embedded credentials in URL must be rejected.
    let cred_profile = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: Some("https://user:secret@api.openai.com/v1".into()),
        api_key: Some("sk-k".into()),
        model: Some("gpt-5.2".into()),
        extra_headers: vec![],
    };
    assert!(matches!(
        dock.test_connection(&cred_profile).await,
        Err(AiError::InvalidConfig(_))
    ));

    // ApiAuth / ApiRequestHook on Anthropic / Gemini without CustomLlmFactory
    // must fail cleanly with UnsupportedCapability on dispatch.
    let ant_profile = ProviderProfile::AdkApi {
        preset_id: "ant-hook".into(),
        protocol_override: None,
        base_url_override: None,
        api_key: Some("sk-ant".into()),
        model: Some("claude-sonnet-4-6".into()),
        extra_headers: vec![],
    };
    assert!(matches!(
        dock.dispatch(
            &ant_profile,
            TaskDispatch::new("ant", "sys").with_input(TaskInput::text("hi")),
        )
        .await,
        Err(AiError::UnsupportedCapability(_))
    ));
    let gem_profile = ProviderProfile::AdkApi {
        preset_id: "gem-auth".into(),
        protocol_override: None,
        base_url_override: None,
        api_key: Some("sk-gem".into()),
        model: Some("gemini-2.5-pro".into()),
        extra_headers: vec![],
    };
    assert!(matches!(
        dock.dispatch(
            &gem_profile,
            TaskDispatch::new("gem", "sys").with_input(TaskInput::text("hi")),
        )
        .await,
        Err(AiError::UnsupportedCapability(_))
    ));

    // Mid-flight CancelToken during ADK benchmark_models aborts promptly.
    let bench_profile = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: Some(format!("{slow_bench_base}/v1")),
        api_key: Some("sk-test".into()),
        model: Some("m1".into()),
        extra_headers: vec![],
    };
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger.cancel();
    });
    let started = Instant::now();
    let speeds = dock
        .benchmark_models(
            &bench_profile,
            &["m1".into(), "m2".into(), "m3".into(), "m4".into()],
            2,
            Some(&cancel),
            |_| {},
        )
        .await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(speeds.iter().all(|s| !s.ok));
}

#[tokio::test]
async fn adk_usage_accumulation_max_output_tokens_and_ollama_fallback() {
    let openai_bodies: Arc<Mutex<Vec<serde_json::Value>>> =
        Arc::new(Mutex::new(Vec::new()));
    let openai_bodies_srv = Arc::clone(&openai_bodies);
    let openai_turn = Arc::new(AtomicUsize::new(0));
    let openai_turn_srv = Arc::clone(&openai_turn);

    let oai_base = spawn_mock_server(move |req| {
        if req.method == "POST" && req.path.ends_with("/chat/completions") {
            let body: serde_json::Value =
                serde_json::from_str(&req.body).unwrap_or_default();
            openai_bodies_srv.lock().unwrap().push(body);
            let turn = openai_turn_srv.fetch_add(1, Ordering::Relaxed);
            if turn == 0 {
                // Multi-turn tool call turn 1 with trailing usage chunk after finish_reason
                let c1 = serde_json::json!({
                    "id": "cmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_usage_1",
                                "type": "function",
                                "function": { "name": "ping_tool", "arguments": "{}" }
                            }]
                        },
                        "finish_reason": null
                    }]
                });
                let c2 = serde_json::json!({
                    "id": "cmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
                });
                let c3 = serde_json::json!({
                    "id": "cmpl-1",
                    "object": "chat.completion.chunk",
                    "choices": [],
                    "usage": {
                        "prompt_tokens": 100,
                        "completion_tokens": 20,
                        "total_tokens": 120,
                        "prompt_tokens_details": { "cached_tokens": 10 },
                        "completion_tokens_details": { "reasoning_tokens": 4 }
                    }
                });
                return HttpResp::sse(vec![
                    format!("data: {c1}\n\n"),
                    format!("data: {c2}\n\n"),
                    format!("data: {c3}\n\n"),
                    "data: [DONE]\n\n".into(),
                ]);
            }
            // Turn 2 final answer with trailing usage chunk after finish_reason="stop"
            let c1 = serde_json::json!({
                "id": "cmpl-2",
                "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "done" }, "finish_reason": null }]
            });
            let c2 = serde_json::json!({
                "id": "cmpl-2",
                "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
            });
            let c3 = serde_json::json!({
                "id": "cmpl-2",
                "object": "chat.completion.chunk",
                "choices": [],
                "usage": {
                    "prompt_tokens": 180,
                    "completion_tokens": 40,
                    "total_tokens": 220,
                    "prompt_tokens_details": { "cached_tokens": 20 },
                    "completion_tokens_details": { "reasoning_tokens": 8 }
                }
            });
            return HttpResp::sse(vec![
                format!("data: {c1}\n\n"),
                format!("data: {c2}\n\n"),
                format!("data: {c3}\n\n"),
                "data: [DONE]\n\n".into(),
            ]);
        }
        HttpResp::json(404, &serde_json::json!({}))
    })
    .await;

    let ant_bodies: Arc<Mutex<Vec<serde_json::Value>>> =
        Arc::new(Mutex::new(Vec::new()));
    let ant_bodies_srv = Arc::clone(&ant_bodies);
    let ant_base = spawn_mock_server(move |req| {
        if req.method == "POST" && req.path.ends_with("/v1/messages") {
            let body: serde_json::Value =
                serde_json::from_str(&req.body).unwrap_or_default();
            ant_bodies_srv.lock().unwrap().push(body);
            let s1 = serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": "msg_u1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": 50,
                        "output_tokens": 1,
                        "cache_read_input_tokens": 15,
                        "cache_creation_input_tokens": 5
                    }
                }
            });
            let s2 = serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "text", "text": "" }
            });
            let s3 = serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": "ant ok" }
            });
            let s4 =
                serde_json::json!({ "type": "content_block_stop", "index": 0 });
            let s5 = serde_json::json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn", "stop_sequence": null },
                "usage": { "output_tokens": 25 }
            });
            let s6 = serde_json::json!({ "type": "message_stop" });
            return HttpResp::sse(vec![
                format!("event: message_start\ndata: {s1}\n\n"),
                format!("event: content_block_start\ndata: {s2}\n\n"),
                format!("event: content_block_delta\ndata: {s3}\n\n"),
                format!("event: content_block_stop\ndata: {s4}\n\n"),
                format!("event: message_delta\ndata: {s5}\n\n"),
                format!("event: message_stop\ndata: {s6}\n\n"),
            ]);
        }
        HttpResp::json(404, &serde_json::json!({}))
    })
    .await;

    let ollama_paths: Arc<Mutex<Vec<String>>> =
        Arc::new(Mutex::new(Vec::new()));
    let ollama_paths_srv = Arc::clone(&ollama_paths);
    let ollama_base = spawn_mock_server(move |req| {
        ollama_paths_srv.lock().unwrap().push(req.path.clone());
        if req.method == "GET" && req.path == "/v1/models" {
            // Simulate older Ollama or proxy missing /v1/models to trigger /api/tags fallback
            return HttpResp::json(404, &serde_json::json!({"error": "not found"}));
        }
        if req.method == "GET" && req.path == "/api/tags" {
            return HttpResp::json(
                200,
                &serde_json::json!({
                    "models": [{ "name": "llama3.2:latest" }]
                }),
            );
        }
        if req.method == "POST" && req.path == "/v1/chat/completions" {
            let c1 = serde_json::json!({
                "id": "ol-1",
                "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "ollama ok" }, "finish_reason": null }]
            });
            let c2 = serde_json::json!({
                "id": "ol-1",
                "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
            });
            let c3 = serde_json::json!({
                "id": "ol-1",
                "object": "chat.completion.chunk",
                "choices": [],
                "usage": { "prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18 }
            });
            return HttpResp::sse(vec![
                format!("data: {c1}\n\n"),
                format!("data: {c2}\n\n"),
                format!("data: {c3}\n\n"),
                "data: [DONE]\n\n".into(),
            ]);
        }
        HttpResp::json(404, &serde_json::json!({}))
    })
    .await;

    let slow_probe_base = spawn_mock_server(|_req| HttpResp {
        status: 200,
        content_type: "application/json",
        extra_headers: Vec::new(),
        chunks: vec![b"{\"data\":[]}".to_vec()],
        delay_between_chunks: Some(Duration::from_secs(3)),
    })
    .await;

    let dock = AiDock::new(
        AiRegistry::with_builtins()
            .with_common_api_presets()
            .build(),
    )
    .unwrap();

    // 1. OpenAICompatible multi-turn tool-call usage accumulation + max_output_tokens
    let ping_tool = ToolDef::new(
        "ping_tool",
        "Ping tool",
        serde_json::json!({"type": "object", "properties": {}}),
    )
    .with_executor(Arc::new(IndexTool {
        called: Arc::new(AtomicUsize::new(0)),
    }));

    let oai_compat_profile = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: Some(format!("{oai_base}/v1")),
        api_key: Some("sk-oai".into()),
        model: Some("gpt-5.2".into()),
        extra_headers: vec![],
    };
    let res_compat = dock
        .dispatch(
            &oai_compat_profile,
            TaskDispatch::new(
                "oai-compat-usage",
                "Call ping_tool then answer.",
            )
            .with_input(TaskInput::text("go"))
            .with_in_process_tool(ping_tool)
            .with_max_output_tokens(1234),
        )
        .await
        .expect("oai compat dispatch");
    assert_eq!(res_compat.text, "done");
    assert_eq!(
        res_compat.usage,
        Some(TokenUsage {
            prompt_tokens: 280,
            completion_tokens: 60,
            total_tokens: 340,
            cache_read_tokens: Some(30),
            cache_creation_tokens: None,
            thinking_tokens: Some(12),
        })
    );
    {
        let bodies = openai_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0]["stream_options"]["include_usage"], true);
        let max_tok = bodies[0]
            .get("max_completion_tokens")
            .or_else(|| bodies[0].get("max_tokens"))
            .and_then(serde_json::Value::as_u64);
        assert_eq!(max_tok, Some(1234));
    }

    // 2. HookedOpenAiLlm (triggered via extra_headers) single-turn usage & no max_tokens when None
    openai_bodies.lock().unwrap().clear();
    let oai_hooked_profile = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: Some(format!("{oai_base}/v1")),
        api_key: Some("sk-oai".into()),
        model: Some("gpt-5.2".into()),
        extra_headers: vec![("X-Custom-Header".into(), "1".into())],
    };
    let res_hooked = dock
        .dispatch(
            &oai_hooked_profile,
            TaskDispatch::new("oai-hooked-usage", "sys")
                .with_input(TaskInput::text("hi")),
        )
        .await
        .expect("oai hooked dispatch");
    assert_eq!(res_hooked.text, "done");
    assert_eq!(
        res_hooked.usage,
        Some(TokenUsage {
            prompt_tokens: 180,
            completion_tokens: 40,
            total_tokens: 220,
            cache_read_tokens: Some(20),
            cache_creation_tokens: None,
            thinking_tokens: Some(8),
        })
    );
    {
        let bodies = openai_bodies.lock().unwrap().clone();
        assert_eq!(bodies[0]["stream_options"]["include_usage"], true);
        assert!(bodies[0].get("max_tokens").is_none());
    }

    // 3. Anthropic usage + default 8192 + explicit max_output_tokens override
    let ant_profile = ProviderProfile::AdkApi {
        preset_id: "anthropic".into(),
        protocol_override: None,
        base_url_override: Some(ant_base),
        api_key: Some("sk-ant".into()),
        model: Some("claude-sonnet-4-6".into()),
        extra_headers: vec![],
    };
    let ant_default_res = dock
        .dispatch(
            &ant_profile,
            TaskDispatch::new("ant-def", "sys")
                .with_input(TaskInput::text("hi")),
        )
        .await
        .expect("anthropic default dispatch");
    assert_eq!(ant_default_res.text, "ant ok");
    let ant_usage = ant_default_res.usage.expect("anthropic usage");
    assert!(ant_usage.prompt_tokens >= 50);
    assert_eq!(ant_usage.completion_tokens, 25);
    assert_eq!(ant_usage.cache_read_tokens, Some(15));
    assert_eq!(ant_usage.cache_creation_tokens, Some(5));

    let _ant_custom_res = dock
        .dispatch(
            &ant_profile,
            TaskDispatch::new("ant-max", "sys")
                .with_input(TaskInput::text("hi"))
                .with_max_output_tokens(2222),
        )
        .await
        .expect("anthropic custom max tokens dispatch");
    {
        let bodies = ant_bodies.lock().unwrap();
        assert_eq!(bodies[0]["max_tokens"], 8192);
        assert_eq!(bodies[1]["max_tokens"], 2222);
    }

    // 4. Ollama base URL without `/v1` auto-normalizes to `/v1` and falls back to `/api/tags`
    let ollama_profile = ProviderProfile::AdkApi {
        preset_id: "ollama".into(),
        protocol_override: None,
        base_url_override: Some(ollama_base),
        api_key: None,
        model: Some("llama3.2:latest".into()),
        extra_headers: vec![],
    };
    let ol_models = dock
        .discover_models(&ollama_profile)
        .await
        .expect("ollama discover_models");
    assert_eq!(ol_models.models.len(), 1);
    assert_eq!(ol_models.models[0].id, "llama3.2:latest");
    let ol_res = dock
        .dispatch(
            &ollama_profile,
            TaskDispatch::new("ollama", "sys")
                .with_input(TaskInput::text("hi")),
        )
        .await
        .expect("ollama dispatch");
    assert_eq!(ol_res.text, "ollama ok");
    assert_eq!(
        ol_res.usage,
        Some(TokenUsage {
            prompt_tokens: 11,
            completion_tokens: 7,
            total_tokens: 18,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            thinking_tokens: None,
        })
    );
    {
        let paths = ollama_paths.lock().unwrap().clone();
        assert!(paths.contains(&"/v1/models".to_owned()));
        assert!(paths.contains(&"/api/tags".to_owned()));
        assert!(paths.contains(&"/v1/chat/completions".to_owned()));
    }

    // 5. ProbeOptions cancel & timeout on discover_models_with_options
    let slow_profile = ProviderProfile::AdkApi {
        preset_id: "openai".into(),
        protocol_override: None,
        base_url_override: Some(format!("{slow_probe_base}/v1")),
        api_key: Some("sk-test".into()),
        model: None,
        extra_headers: vec![],
    };
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancel_err = dock
        .discover_models_with_options(
            &slow_profile,
            ProbeOptions::default().with_cancel(cancel),
        )
        .await
        .unwrap_err();
    assert!(matches!(cancel_err, AiError::Cancelled));

    let timeout_err = dock
        .test_connection_with_options(
            &slow_profile,
            ProbeOptions::default().with_timeout(Duration::from_millis(80)),
        )
        .await
        .unwrap_err();
    assert!(matches!(timeout_err, AiError::Timeout(_)));
}

#[tokio::test]
async fn anthropic_and_gemini_reject_unsupported_hooks_without_factory() {
    struct NoopAuth;

    #[async_trait::async_trait]
    impl ApiAuth for NoopAuth {
        async fn apply_auth(
            &self,
            _headers: &mut HeaderMap,
            _ctx: &AuthContext<'_>,
        ) -> Result<(), AiError> {
            Ok(())
        }
    }

    struct NoopHook;

    #[async_trait::async_trait]
    impl ApiRequestHook for NoopHook {}

    let dock = AiDock::new(
        AiRegistry::with_builtins()
            .register_api_preset(
                ApiPreset::new("ant-auth", "Ant Auth", ApiProtocol::Anthropic)
                    .with_base_url("https://ant.example.com")
                    .with_auth(Arc::new(NoopAuth)),
            )
            .register_api_preset(
                ApiPreset::new("gem-hook", "Gem Hook", ApiProtocol::Gemini)
                    .with_base_url("https://gem.example.com")
                    .with_request_hook(Arc::new(NoopHook)),
            )
            .build(),
    )
    .expect("AiDock::new");

    let task = || {
        TaskDispatch::new("hook-check", "sys").with_input(TaskInput::text("hi"))
    };

    let ant_profile = ProviderProfile::AdkApi {
        preset_id: "ant-auth".into(),
        protocol_override: None,
        base_url_override: None,
        api_key: Some("k".into()),
        model: Some("claude-sonnet-4-6".into()),
        extra_headers: vec![],
    };
    assert!(matches!(
        dock.dispatch(&ant_profile, task()).await,
        Err(AiError::UnsupportedCapability(_))
    ));

    let gem_hook_profile = ProviderProfile::AdkApi {
        preset_id: "gem-hook".into(),
        protocol_override: None,
        base_url_override: None,
        api_key: Some("k".into()),
        model: Some("gemini-2.5-pro".into()),
        extra_headers: vec![],
    };
    assert!(matches!(
        dock.dispatch(&gem_hook_profile, task()).await,
        Err(AiError::UnsupportedCapability(_))
    ));

    let gem_hdr_profile = ProviderProfile::AdkApi {
        preset_id: "gemini".into(),
        protocol_override: None,
        base_url_override: None,
        api_key: Some("k".into()),
        model: Some("gemini-2.5-pro".into()),
        extra_headers: vec![("X-Custom".into(), "1".into())],
    };
    assert!(matches!(
        dock.dispatch(&gem_hdr_profile, task()).await,
        Err(AiError::UnsupportedCapability(_))
    ));
}
