//! Hookable `OpenAI`-compatible [`adk_core::Llm`] implementation supporting
//! [`ApiAuth`], [`ApiRequestHook`], 401 refresh replay, bounded 429/503 retries,
//! SSE comment forwarding, reasoning deltas, and tool-call accumulation.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use adk_core::{
    AdkError, Content, ErrorCategory, ErrorComponent, FinishReason, Llm,
    LlmRequest, LlmResponse, LlmResponseStream, Part, Result as AdkResult,
    SchemaAdapter, UsageMetadata,
};
use async_stream::try_stream;
use async_trait::async_trait;
use futures::StreamExt;
use http::HeaderMap;
use http::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue,
};
use serde_json::{Map, Value, json};

use crate::api_preset::{
    ApiAuth, ApiRequestContext, ApiRequestHook, AuthContext,
};
use crate::cancel::{CancelToken, race_cancel};
use crate::error::{AiError, sanitize_secret};
use crate::types::AiEvent;

const MAX_TRANSIENT_RETRIES: u32 = 2;
const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_mins(3);

/// Converts `(key, value)` header pairs from preset defaults and profile
/// overrides into an [`http::HeaderMap`], letting later pairs override earlier
/// ones with the same header name.
pub(super) fn build_header_map(
    default_headers: &[(String, String)],
    extra_headers: &[(String, String)],
) -> Result<HeaderMap, AiError> {
    let mut map = HeaderMap::new();
    for (key, value) in default_headers.iter().chain(extra_headers.iter()) {
        let name =
            HeaderName::from_bytes(key.trim().as_bytes()).map_err(|err| {
                AiError::InvalidConfig(format!(
                    "invalid HTTP header name `{key}`: {err}"
                ))
            })?;
        let val = HeaderValue::from_str(value).map_err(|err| {
            AiError::InvalidConfig(format!(
                "invalid HTTP header value for `{key}`: {err}"
            ))
        })?;
        map.insert(name, val);
    }
    Ok(map)
}

/// Configuration for [`HookedOpenAiLlm`].
pub(super) struct HookedOpenAiConfig {
    pub http: reqwest::Client,
    pub preset_id: String,
    pub model: String,
    pub session_id: String,
    pub chat_completions_url: String,
    pub api_key: String,
    pub default_headers: HeaderMap,
    pub auth: Option<Arc<dyn ApiAuth>>,
    pub request_hook: Option<Arc<dyn ApiRequestHook>>,
    pub cancel: Option<CancelToken>,
    pub on_event: Option<Arc<dyn Fn(AiEvent) + Send + Sync>>,
    pub timeout: Duration,
}

/// `OpenAI`-compatible [`Llm`] client executing [`ApiAuth`] and
/// [`ApiRequestHook`] callbacks around every request and SSE stream.
pub(super) struct HookedOpenAiLlm {
    http: reqwest::Client,
    preset_id: String,
    model: String,
    session_id: String,
    chat_completions_url: String,
    api_key: String,
    default_headers: HeaderMap,
    auth: Option<Arc<dyn ApiAuth>>,
    request_hook: Option<Arc<dyn ApiRequestHook>>,
    cancel: Option<CancelToken>,
    on_event: Option<Arc<dyn Fn(AiEvent) + Send + Sync>>,
    timeout: Duration,
}

impl fmt::Debug for HookedOpenAiLlm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HookedOpenAiLlm")
            .field("preset_id", &self.preset_id)
            .field("model", &self.model)
            .field("session_id", &self.session_id)
            .field("chat_completions_url", &self.chat_completions_url)
            .field(
                "api_key",
                &if self.api_key.is_empty() {
                    "<empty>"
                } else {
                    "<redacted>"
                },
            )
            .field("has_auth", &self.auth.is_some())
            .field("has_request_hook", &self.request_hook.is_some())
            .finish_non_exhaustive()
    }
}

impl HookedOpenAiLlm {
    pub(crate) fn new(cfg: HookedOpenAiConfig) -> Self {
        let timeout = if cfg.timeout.is_zero() {
            DEFAULT_REQUEST_TIMEOUT
        } else {
            cfg.timeout
        };
        Self {
            http: cfg.http,
            preset_id: cfg.preset_id,
            model: cfg.model,
            session_id: cfg.session_id,
            chat_completions_url: cfg.chat_completions_url,
            api_key: cfg.api_key,
            default_headers: cfg.default_headers,
            auth: cfg.auth,
            request_hook: cfg.request_hook,
            cancel: cfg.cancel,
            on_event: cfg.on_event,
            timeout,
        }
    }

    fn map_ai_error(&self, err: &AiError) -> AdkError {
        let msg = sanitize_secret(&err.to_string(), &self.api_key);
        match err {
            AiError::Cancelled => AdkError::new(
                ErrorComponent::Model,
                ErrorCategory::Cancelled,
                "model.hooked_openai.cancelled",
                "operation cancelled",
            ),
            AiError::Unauthorized { status, .. } => AdkError::new(
                ErrorComponent::Model,
                if *status == 403 {
                    ErrorCategory::Forbidden
                } else {
                    ErrorCategory::Unauthorized
                },
                "model.hooked_openai.unauthorized",
                msg,
            )
            .with_upstream_status(*status),
            AiError::Timeout(_) => AdkError::new(
                ErrorComponent::Model,
                ErrorCategory::Timeout,
                "model.hooked_openai.timeout",
                msg,
            ),
            AiError::InvalidConfig(_) => AdkError::new(
                ErrorComponent::Model,
                ErrorCategory::InvalidInput,
                "model.hooked_openai.invalid_config",
                msg,
            ),
            AiError::Http { status, .. } => {
                let category = match status {
                    Some(401) => ErrorCategory::Unauthorized,
                    Some(403) => ErrorCategory::Forbidden,
                    Some(404) => ErrorCategory::NotFound,
                    Some(408 | 504) => ErrorCategory::Timeout,
                    Some(429) => ErrorCategory::RateLimited,
                    Some(400..=499) => ErrorCategory::InvalidInput,
                    _ => ErrorCategory::Unavailable,
                };
                let mut out = AdkError::new(
                    ErrorComponent::Model,
                    category,
                    "model.hooked_openai.http",
                    msg,
                );
                if let Some(code) = status {
                    out = out.with_upstream_status(*code);
                }
                out
            }
            _ => AdkError::new(
                ErrorComponent::Model,
                ErrorCategory::Internal,
                "model.hooked_openai.error",
                msg,
            ),
        }
    }

    async fn build_prepared_attempt(
        &self,
        model: &str,
        base_body: &Value,
    ) -> Result<(HeaderMap, Value), AdkError> {
        let mut headers = self.default_headers.clone();
        if !headers.contains_key(CONTENT_TYPE) {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
        }
        if !headers.contains_key(ACCEPT) {
            headers.insert(
                ACCEPT,
                HeaderValue::from_static("text/event-stream, application/json"),
            );
        }
        if !self.api_key.is_empty()
            && !headers.contains_key(AUTHORIZATION)
            && let Ok(val) =
                HeaderValue::from_str(&format!("Bearer {}", self.api_key))
        {
            headers.insert(AUTHORIZATION, val);
        }

        if let Some(ref auth) = self.auth {
            let auth_ctx = AuthContext {
                preset_id: &self.preset_id,
                model: Some(model),
                endpoint: &self.chat_completions_url,
            };
            auth.apply_auth(&mut headers, &auth_ctx)
                .await
                .map_err(|err| self.map_ai_error(&err))?;
        }

        let mut body = base_body.clone();
        if let Some(ref hook) = self.request_hook {
            let mut req_ctx = ApiRequestContext {
                preset_id: &self.preset_id,
                model,
                session_id: &self.session_id,
                headers: &mut headers,
                body: &mut body,
            };
            hook.before_request(&mut req_ctx)
                .await
                .map_err(|err| self.map_ai_error(&err))?;
        }

        Ok((headers, body))
    }

    async fn send_once(
        &self,
        headers: HeaderMap,
        body: &Value,
    ) -> Result<reqwest::Response, AdkError> {
        let mut builder = self.http.post(&self.chat_completions_url).json(body);
        for (name, value) in &headers {
            builder = builder.header(name, value);
        }
        let fut = builder.timeout(self.timeout).send();
        let resp = match race_cancel(self.cancel.as_ref(), fut).await {
            Err(()) => return Err(self.map_ai_error(&AiError::Cancelled)),
            Ok(Ok(r)) => r,
            Ok(Err(err)) => {
                let category = if err.is_timeout() {
                    ErrorCategory::Timeout
                } else {
                    ErrorCategory::Unavailable
                };
                return Err(AdkError::new(
                    ErrorComponent::Model,
                    category,
                    "model.hooked_openai.transport",
                    sanitize_secret(
                        &format!("request failed: {err}"),
                        &self.api_key,
                    ),
                ));
            }
        };
        Ok(resp)
    }

    async fn send_with_auth_and_retries(
        &self,
        model: &str,
        base_body: &Value,
    ) -> Result<reqwest::Response, AdkError> {
        let mut refreshed_401 = false;
        let mut transient_attempt = 0_u32;

        loop {
            if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                return Err(self.map_ai_error(&AiError::Cancelled));
            }

            let (headers, body) =
                self.build_prepared_attempt(model, base_body).await?;
            let resp = self.send_once(headers, &body).await?;
            let status = resp.status();

            if status.is_success() {
                return Ok(resp);
            }

            let code = status.as_u16();
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            let err_body = resp.text().await.unwrap_or_default();
            let sanitized = sanitize_secret(&err_body, &self.api_key);

            if code == 401
                && !refreshed_401
                && let Some(ref auth) = self.auth
            {
                let should_replay = auth
                    .on_unauthorized(401, &sanitized)
                    .await
                    .map_err(|err| self.map_ai_error(&err))?;
                if should_replay {
                    refreshed_401 = true;
                    continue;
                }
            }

            if matches!(code, 429 | 503)
                && transient_attempt < MAX_TRANSIENT_RETRIES
                && self
                    .request_hook
                    .as_ref()
                    .is_none_or(|hook| hook.should_retry_http(code, &sanitized))
            {
                let delay = retry_backoff(retry_after, transient_attempt);
                transient_attempt += 1;
                if race_cancel(self.cancel.as_ref(), tokio::time::sleep(delay))
                    .await
                    .is_err()
                {
                    return Err(self.map_ai_error(&AiError::Cancelled));
                }
                continue;
            }

            let category = match code {
                401 => ErrorCategory::Unauthorized,
                403 => ErrorCategory::Forbidden,
                404 => ErrorCategory::NotFound,
                408 | 504 => ErrorCategory::Timeout,
                429 => ErrorCategory::RateLimited,
                400..=499 => ErrorCategory::InvalidInput,
                _ => ErrorCategory::Unavailable,
            };
            return Err(AdkError::new(
                ErrorComponent::Model,
                category,
                "model.hooked_openai.status",
                format!("upstream returned HTTP {code}: {sanitized}"),
            )
            .with_upstream_status(code));
        }
    }
}

fn retry_backoff(retry_after_secs: Option<u64>, attempt: u32) -> Duration {
    if let Some(secs) = retry_after_secs {
        Duration::from_millis(secs.saturating_mul(1000).clamp(100, 5_000))
    } else {
        let ms = match attempt {
            0 => 200,
            1 => 600,
            _ => 1200,
        };
        Duration::from_millis(ms)
    }
}

#[async_trait]
impl Llm for HookedOpenAiLlm {
    fn name(&self) -> &str {
        &self.model
    }

    async fn generate_content(
        &self,
        req: LlmRequest,
        stream: bool,
    ) -> AdkResult<LlmResponseStream> {
        let model_name = if req.model.trim().is_empty() {
            self.model.clone()
        } else {
            req.model.trim().to_owned()
        };
        let declared_tools: Vec<String> = req.tools.keys().cloned().collect();
        let base_body = build_openai_request_body(
            &model_name,
            &req,
            stream,
            self.schema_adapter(),
        );

        let resp = self
            .send_with_auth_and_retries(&model_name, &base_body)
            .await?;

        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| {
                ct.to_ascii_lowercase().contains("text/event-stream")
            });

        if !is_sse {
            let bytes = match race_cancel(self.cancel.as_ref(), resp.bytes())
                .await
            {
                Err(()) => return Err(self.map_ai_error(&AiError::Cancelled)),
                Ok(Ok(b)) => b,
                Ok(Err(err)) => {
                    return Err(AdkError::model(sanitize_secret(
                        &format!("failed reading response body: {err}"),
                        &self.api_key,
                    )));
                }
            };
            let val: Value = serde_json::from_slice(&bytes).map_err(|err| {
                AdkError::model(format!("invalid JSON response: {err}"))
            })?;
            if let Some(err_val) = val.get("error").filter(|v| !v.is_null()) {
                return Err(AdkError::model(sanitize_secret(
                    &err_val.to_string(),
                    &self.api_key,
                )));
            }
            let parsed = parse_non_streaming_response(&val, &declared_tools);
            return Ok(Box::pin(futures::stream::iter(vec![Ok(parsed)])));
        }

        let cancel = self.cancel.clone();
        let request_hook = self.request_hook.clone();
        let on_event = self.on_event.clone();
        let api_key = self.api_key.clone();
        let read_timeout = self.timeout;

        let out_stream = try_stream! {
            let mut byte_stream = resp.bytes_stream();
            let mut buffer: Vec<u8> = Vec::new();
            let mut tool_calls: BTreeMap<usize, SseToolCallAccum> = BTreeMap::new();
            let mut finished = false;
            let mut refused = false;
            let mut last_usage: Option<UsageMetadata> = None;
            let mut pending_finish_reason: Option<FinishReason> = None;
            let mut emitted_final = false;
            let mut ended = false;

            while !ended {
                let next = match race_cancel(
                    cancel.as_ref(),
                    tokio::time::timeout(read_timeout, byte_stream.next()),
                )
                .await
                {
                    Err(()) => {
                        Err(AdkError::new(
                            ErrorComponent::Model,
                            ErrorCategory::Cancelled,
                            "model.hooked_openai.cancelled",
                            "operation cancelled",
                        ))?;
                        unreachable!()
                    }
                    Ok(Err(_elapsed)) => {
                        Err(AdkError::new(
                            ErrorComponent::Model,
                            ErrorCategory::Timeout,
                            "model.hooked_openai.stream_timeout",
                            "SSE stream read timed out",
                        ))?;
                        unreachable!()
                    }
                    Ok(Ok(item)) => item,
                };

                match next {
                    Some(Ok(chunk)) => buffer.extend_from_slice(&chunk),
                    Some(Err(_)) if finished => {
                        ended = true;
                    }
                    Some(Err(err)) => {
                        Err(AdkError::model(sanitize_secret(
                            &format!("SSE stream read error: {err}"),
                            &api_key,
                        )))?;
                    }
                    None => {
                        ended = true;
                        buffer.push(b'\n');
                    }
                }

                loop {
                    let Some(nl_pos) =
                        buffer.iter().position(|&b| b == b'\n')
                    else {
                        if buffer.len() > MAX_SSE_LINE_BYTES {
                            Err(AdkError::model(
                                "SSE line exceeded 1 MiB limit",
                            ))?;
                        }
                        break;
                    };
                    if nl_pos > MAX_SSE_LINE_BYTES {
                        Err(AdkError::model("SSE line exceeded 1 MiB limit"))?;
                    }
                    let line_bytes: Vec<u8> = buffer.drain(..=nl_pos).collect();
                    let line_no_nl = line_bytes
                        .strip_suffix(b"\n")
                        .unwrap_or(&line_bytes);
                    let line_no_cr = line_no_nl
                        .strip_suffix(b"\r")
                        .unwrap_or(line_no_nl);
                    let line = std::str::from_utf8(line_no_cr).map_err(|err| {
                        AdkError::model(format!("invalid UTF-8 in SSE stream: {err}"))
                    })?;
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }

                    if let Some(comment_raw) = trimmed.strip_prefix(':') {
                        if let Some(ref hook) = request_hook {
                            let comment = comment_raw.trim();
                            let emit = |ev: AiEvent| {
                                if let Some(ref cb) = on_event {
                                    cb(ev);
                                }
                            };
                            hook.on_sse_comment(comment, &emit);
                        }
                        continue;
                    }

                    let Some(data_raw) = trimmed.strip_prefix("data:") else {
                        continue;
                    };
                    let payload = data_raw.trim();
                    if payload.is_empty() {
                        continue;
                    }

                    if payload == "[DONE]" {
                        if !emitted_final {
                            finished = true;
                            emitted_final = true;
                            let finish_reason =
                                pending_finish_reason.take().or(Some(
                                    if refused {
                                        FinishReason::Refusal
                                    } else {
                                        FinishReason::Stop
                                    },
                                ));
                            if tool_calls.is_empty() {
                                yield LlmResponse {
                                    usage_metadata: last_usage.take(),
                                    finish_reason,
                                    partial: false,
                                    turn_complete: true,
                                    ..Default::default()
                                };
                            } else {
                                yield flush_tool_calls_response(
                                    &mut tool_calls,
                                    last_usage.take(),
                                    finish_reason,
                                );
                            }
                        }
                        ended = true;
                        break;
                    }

                    let chunk_json: Value = match serde_json::from_str(payload) {
                        Ok(v) => v,
                        Err(_) if finished => continue,
                        Err(err) => {
                            Err(AdkError::model(format!(
                                "invalid SSE JSON payload: {err}"
                            )))?;
                            unreachable!()
                        }
                    };

                    if let Some(err_val) =
                        chunk_json.get("error").filter(|v| !v.is_null())
                    {
                        Err(AdkError::model(sanitize_secret(
                            &err_val.to_string(),
                            &api_key,
                        )))?;
                    }

                    if let Some(u) = parse_usage_metadata(chunk_json.get("usage")) {
                        last_usage = Some(u);
                    }

                    let Some(choice) = chunk_json
                        .get("choices")
                        .and_then(|c| c.get(0))
                    else {
                        continue;
                    };

                    if let Some(delta) = choice.get("delta") {
                        if let Some(reasoning) = delta
                            .get("reasoning_content")
                            .or_else(|| delta.get("reasoning"))
                            .and_then(Value::as_str)
                            && !reasoning.is_empty()
                        {
                            yield LlmResponse {
                                content: Some(Content {
                                    role: "model".into(),
                                    parts: vec![Part::Thinking {
                                        thinking: reasoning.to_owned(),
                                        signature: None,
                                    }],
                                }),
                                partial: true,
                                turn_complete: false,
                                ..Default::default()
                            };
                        }

                        if let Some(tc_arr) =
                            delta.get("tool_calls").and_then(Value::as_array)
                        {
                            accumulate_delta_tool_calls(&mut tool_calls, tc_arr);
                        }

                        if let Some(text) =
                            delta.get("content").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            yield LlmResponse {
                                content: Some(Content {
                                    role: "model".into(),
                                    parts: vec![Part::Text {
                                        text: text.to_owned(),
                                    }],
                                }),
                                partial: true,
                                turn_complete: false,
                                ..Default::default()
                            };
                        }

                        if let Some(refusal) =
                            delta.get("refusal").and_then(Value::as_str)
                            && !refusal.is_empty()
                        {
                            refused = true;
                            yield LlmResponse {
                                content: Some(Content {
                                    role: "model".into(),
                                    parts: vec![Part::Text {
                                        text: refusal.to_owned(),
                                    }],
                                }),
                                partial: true,
                                turn_complete: false,
                                ..Default::default()
                            };
                        }
                    }

                    if let Some(fr_str) =
                        choice.get("finish_reason").and_then(Value::as_str)
                    {
                        if fr_str == "error" {
                            Err(AdkError::model(
                                "upstream stream terminated with finish_reason=error",
                            ))?;
                        }
                        finished = true;
                        pending_finish_reason = Some(if refused {
                            FinishReason::Refusal
                        } else {
                            parse_finish_reason(fr_str)
                        });
                    }
                }
            }

            if !emitted_final {
                if finished {
                    let finish_reason =
                        pending_finish_reason.take().or(Some(if refused {
                            FinishReason::Refusal
                        } else {
                            FinishReason::Stop
                        }));
                    if tool_calls.is_empty() {
                        yield LlmResponse {
                            usage_metadata: last_usage.take(),
                            finish_reason,
                            partial: false,
                            turn_complete: true,
                            ..Default::default()
                        };
                    } else {
                        yield flush_tool_calls_response(
                            &mut tool_calls,
                            last_usage.take(),
                            finish_reason,
                        );
                    }
                } else if tool_calls.is_empty() {
                    Err(AdkError::model(
                        "SSE stream closed before finish_reason or [DONE]",
                    ))?;
                } else {
                    yield flush_tool_calls_response(
                        &mut tool_calls,
                        last_usage.take(),
                        Some(FinishReason::Stop),
                    );
                }
            }
        };

        Ok(Box::pin(out_stream))
    }
}

#[derive(Default)]
struct SseToolCallAccum {
    id: String,
    name: String,
    arguments: String,
}

fn accumulate_delta_tool_calls(
    accum: &mut BTreeMap<usize, SseToolCallAccum>,
    arr: &[Value],
) {
    for item in arr {
        let fallback = accum.len();
        let idx = item
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(fallback);
        let entry = accum.entry(idx).or_default();
        if let Some(id) = item.get("id").and_then(Value::as_str)
            && !id.is_empty()
        {
            id.clone_into(&mut entry.id);
        }
        if let Some(func) = item.get("function") {
            if let Some(name) = func.get("name").and_then(Value::as_str)
                && !name.is_empty()
            {
                name.clone_into(&mut entry.name);
            }
            if let Some(args) = func.get("arguments") {
                match args {
                    Value::String(s) => entry.arguments.push_str(s),
                    Value::Null => {}
                    other => {
                        entry.arguments.clear();
                        entry.arguments.push_str(&other.to_string());
                    }
                }
            }
        }
    }
}

fn parse_tool_arguments(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    serde_json::from_str::<Value>(trimmed)
        .unwrap_or_else(|_| Value::String(raw.to_owned()))
}

fn flush_tool_calls_response(
    accum: &mut BTreeMap<usize, SseToolCallAccum>,
    usage_metadata: Option<UsageMetadata>,
    finish_reason: Option<FinishReason>,
) -> LlmResponse {
    let drained = std::mem::take(accum);
    let parts = drained
        .into_values()
        .enumerate()
        .map(|(i, tc)| {
            let id = if tc.id.is_empty() {
                format!("call_{}_{i}", tc.name)
            } else {
                tc.id
            };
            Part::FunctionCall {
                name: tc.name,
                args: parse_tool_arguments(&tc.arguments),
                id: Some(id),
                thought_signature: None,
            }
        })
        .collect();

    LlmResponse {
        content: Some(Content {
            role: "model".into(),
            parts,
        }),
        usage_metadata,
        finish_reason,
        partial: false,
        turn_complete: false,
        ..Default::default()
    }
}

fn parse_finish_reason(fr: &str) -> FinishReason {
    match fr {
        "stop" | "tool_calls" | "function_call" => FinishReason::Stop,
        "length" => FinishReason::MaxTokens,
        "content_filter" => FinishReason::Safety,
        _ => FinishReason::Other,
    }
}

fn parse_usage_metadata(usage: Option<&Value>) -> Option<UsageMetadata> {
    let u = usage?.as_object()?;
    let prompt_tokens =
        u.get("prompt_tokens").and_then(Value::as_i64).unwrap_or(0) as i32;
    let completion_tokens = u
        .get("completion_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32;
    let total_tokens = u
        .get("total_tokens")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| {
            i64::from(prompt_tokens) + i64::from(completion_tokens)
        }) as i32;
    let cached_tokens = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_i64)
        .map(|n| n as i32);
    let reasoning_tokens = u
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_i64)
        .map(|n| n as i32);

    Some(UsageMetadata {
        prompt_token_count: prompt_tokens,
        candidates_token_count: completion_tokens,
        total_token_count: total_tokens,
        cache_read_input_token_count: cached_tokens,
        thinking_token_count: reasoning_tokens,
        ..Default::default()
    })
}

fn parse_non_streaming_response(
    json: &Value,
    _declared_tools: &[String],
) -> LlmResponse {
    let choice = json.get("choices").and_then(|c| c.get(0));
    let refusal = choice
        .and_then(|c| c.pointer("/message/refusal"))
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty());

    let content = choice.map(|c| {
        let msg = &c["message"];
        let mut parts = Vec::new();
        if let Some(reasoning) = msg
            .get("reasoning_content")
            .or_else(|| msg.get("reasoning"))
            .and_then(Value::as_str)
            && !reasoning.is_empty()
        {
            parts.push(Part::Thinking {
                thinking: reasoning.to_owned(),
                signature: None,
            });
        }
        if let Some(text) = msg.get("content").and_then(Value::as_str)
            && !text.is_empty()
        {
            parts.push(Part::Text {
                text: text.to_owned(),
            });
        }
        if let Some(r) = refusal {
            parts.push(Part::Text { text: r.to_owned() });
        }
        if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let func = &tc["function"];
                if let Some(name) = func.get("name").and_then(Value::as_str) {
                    let args = match func.get("arguments") {
                        Some(Value::String(s)) => parse_tool_arguments(s),
                        Some(other) if !other.is_null() => other.clone(),
                        _ => json!({}),
                    };
                    let id = tc
                        .get("id")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    parts.push(Part::FunctionCall {
                        name: name.to_owned(),
                        args,
                        id,
                        thought_signature: None,
                    });
                }
            }
        }
        Content {
            role: "model".into(),
            parts,
        }
    });

    let finish_reason = if refusal.is_some() {
        Some(FinishReason::Refusal)
    } else {
        choice
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str)
            .map(parse_finish_reason)
    };
    let tool_call_turn = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .is_some_and(|r| matches!(r, "tool_calls" | "function_call"))
        || content.as_ref().is_some_and(Content::has_function_calls);

    LlmResponse {
        content,
        usage_metadata: parse_usage_metadata(json.get("usage")),
        finish_reason,
        partial: false,
        turn_complete: !tool_call_turn,
        model: json
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .map(ToOwned::to_owned),
        ..Default::default()
    }
}

fn build_openai_request_body(
    model: &str,
    req: &LlmRequest,
    stream: bool,
    schema_adapter: &dyn SchemaAdapter,
) -> Value {
    let mut messages = Vec::with_capacity(req.contents.len());
    for content in &req.contents {
        append_openai_messages(content, &mut messages);
    }

    let mut obj = Map::new();
    obj.insert("model".into(), Value::String(model.to_owned()));
    obj.insert("messages".into(), Value::Array(messages));
    obj.insert("stream".into(), Value::Bool(stream));
    if stream {
        obj.insert("stream_options".into(), json!({ "include_usage": true }));
    }

    if !req.tools.is_empty() {
        let mut sorted: Vec<(&String, &Value)> = req.tools.iter().collect();
        sorted.sort_unstable_by_key(|(name, _)| *name);
        let tools_json: Vec<Value> = sorted
            .into_iter()
            .map(|(name, decl)| {
                let mut fn_obj = Map::new();
                fn_obj.insert(
                    "name".into(),
                    Value::String(
                        schema_adapter.normalize_tool_name(name).into_owned(),
                    ),
                );
                if let Some(desc) =
                    decl.get("description").and_then(Value::as_str)
                {
                    fn_obj.insert(
                        "description".into(),
                        Value::String(desc.to_owned()),
                    );
                }
                let params = decl.get("parameters").cloned().map_or_else(
                    || schema_adapter.empty_schema(),
                    |s| schema_adapter.normalize_schema(s),
                );
                fn_obj.insert("parameters".into(), params);
                json!({
                    "type": "function",
                    "function": Value::Object(fn_obj),
                })
            })
            .collect();
        obj.insert("tools".into(), Value::Array(tools_json));
        obj.insert("parallel_tool_calls".into(), Value::Bool(true));
    }

    if let Some(cfg) = &req.config {
        if let Some(temp) = cfg.temperature {
            obj.insert("temperature".into(), json!(temp));
        }
        if let Some(top_p) = cfg.top_p {
            obj.insert("top_p".into(), json!(top_p));
        }
        if let Some(max_tokens) = cfg.max_output_tokens {
            obj.insert("max_tokens".into(), json!(max_tokens));
        }
        if !cfg.stop_sequences.is_empty() {
            obj.insert("stop".into(), json!(cfg.stop_sequences));
        }
        if let Some(seed) = cfg.seed {
            obj.insert("seed".into(), json!(seed));
        }
        if let Some(penalty) = cfg.frequency_penalty {
            obj.insert("frequency_penalty".into(), json!(penalty));
        }
        if let Some(penalty) = cfg.presence_penalty {
            obj.insert("presence_penalty".into(), json!(penalty));
        }
        if let Some(effort) = cfg.effort {
            let effort_str = match effort {
                adk_core::Effort::Low => "low",
                adk_core::Effort::Medium => "medium",
                adk_core::Effort::High => "high",
            };
            obj.insert("reasoning_effort".into(), json!(effort_str));
        }
        if let Some(schema) = &cfg.response_schema {
            let mut schema = schema.clone();
            if let Some(map) = schema.as_object_mut() {
                map.insert("additionalProperties".into(), json!(false));
            }
            let safe_name: String = model
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .take(64)
                .collect();
            let schema_name = if safe_name.is_empty() {
                "response".to_owned()
            } else {
                safe_name
            };
            obj.insert(
                "response_format".into(),
                json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": schema_name,
                        "schema": schema,
                        "strict": true
                    }
                }),
            );
        }
        if let Some(ext) =
            cfg.extensions.get("openai").and_then(Value::as_object)
        {
            for (k, v) in ext {
                obj.insert(k.clone(), v.clone());
            }
        }
    }

    Value::Object(obj)
}

fn append_openai_messages(content: &Content, out: &mut Vec<Value>) {
    match content.role.as_str() {
        "system" => {
            let text = collect_plain_text(&content.parts);
            out.push(json!({ "role": "system", "content": text }));
        }
        "model" | "assistant" => {
            let text = collect_plain_text(&content.parts);
            let tool_calls: Vec<Value> = content
                .parts
                .iter()
                .filter_map(|part| match part {
                    Part::FunctionCall { name, args, id, .. } => {
                        let cid = id
                            .clone()
                            .unwrap_or_else(|| format!("call_{name}"));
                        let args_str = serde_json::to_string(args)
                            .unwrap_or_else(|_| "{}".to_owned());
                        Some(json!({
                            "id": cid,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": args_str
                            }
                        }))
                    }
                    _ => None,
                })
                .collect();
            let mut msg = Map::new();
            msg.insert("role".into(), Value::String("assistant".into()));
            if !text.is_empty() {
                msg.insert("content".into(), Value::String(text));
            } else if tool_calls.is_empty() {
                msg.insert("content".into(), Value::String(" ".into()));
            }
            if !tool_calls.is_empty() {
                msg.insert("tool_calls".into(), Value::Array(tool_calls));
            }
            out.push(Value::Object(msg));
        }
        "function" | "tool" | "user" => {
            let mut user_parts = Vec::new();
            let mut has_function_resp = false;
            for part in &content.parts {
                match part {
                    Part::FunctionResponse {
                        function_response,
                        id,
                        ..
                    } => {
                        has_function_resp = true;
                        let tool_text = match &function_response.response {
                            Value::String(s) => s.clone(),
                            other => serde_json::to_string(other)
                                .unwrap_or_else(|_| "{}".to_owned()),
                        };
                        out.push(json!({
                            "role": "tool",
                            "tool_call_id": id.as_deref().unwrap_or("unknown"),
                            "content": tool_text,
                        }));
                    }
                    _ => user_parts.push(part),
                }
            }
            if !has_function_resp || !user_parts.is_empty() {
                let has_image = user_parts.iter().any(|p| {
                    matches!(
                        p,
                        Part::FileData { mime_type, .. }
                            if mime_type.starts_with("image/")
                    )
                });
                if has_image {
                    let blocks: Vec<Value> = user_parts
                        .iter()
                        .filter_map(|p| match p {
                            Part::Text { text } => Some(json!({
                                "type": "text",
                                "text": text
                            })),
                            Part::FileData {
                                mime_type,
                                file_uri,
                                ..
                            } if mime_type.starts_with("image/") => Some(json!({
                                "type": "image_url",
                                "image_url": { "url": file_uri, "detail": "auto" }
                            })),
                            Part::InlineData {
                                mime_type, data, ..
                            } => Some(json!({
                                "type": "text",
                                "text": format!("[inline {mime_type}, {} bytes]", data.len())
                            })),
                            _ => None,
                        })
                        .collect();
                    if !blocks.is_empty() {
                        out.push(json!({ "role": "user", "content": blocks }));
                    }
                } else {
                    let text = collect_plain_text_refs(&user_parts);
                    if !has_function_resp || !text.is_empty() {
                        out.push(json!({ "role": "user", "content": text }));
                    }
                }
            }
        }
        _ => {
            let text = collect_plain_text(&content.parts);
            out.push(json!({ "role": "user", "content": text }));
        }
    }
}

fn collect_plain_text(parts: &[Part]) -> String {
    let refs: Vec<&Part> = parts.iter().collect();
    collect_plain_text_refs(&refs)
}

fn collect_plain_text_refs(parts: &[&Part]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            Part::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
