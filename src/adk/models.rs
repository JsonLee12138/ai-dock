//! ADK connection testing, model discovery, and streaming TTFT probing.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use adk_core::{Content, GenerateContentConfig, LlmRequest};
use futures::StreamExt;
use http::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue,
};
use serde_json::{Value, json};

use super::hooked_llm::build_header_map;
use super::{ResolvedAdkProfile, build_llm_for_resolved, resolve_adk_profile};
use crate::api_preset::{
    ApiCallContext, ApiProtocol, ApiRequestContext, AuthContext,
};
use crate::cancel::{CancelToken, race_cancel};
use crate::error::{AiError, sanitize_secret};
use crate::registry::AiRegistry;
use crate::types::{
    ConnectionResult, DiscoveredModel, ModelDiscoveryResult, ModelSpeedResult,
    ProbeOptions, ProviderProfile,
};

const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const MODEL_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_MAX_TOKENS: u32 = 64;
const MAX_PROBE_STREAM_BYTES: usize = 256 * 1024;

pub async fn test_connection(
    http: &reqwest::Client,
    registry: &AiRegistry,
    profile: &ProviderProfile,
    opts: &ProbeOptions,
) -> Result<ConnectionResult, AiError> {
    if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Err(AiError::Cancelled);
    }
    let timeout = opts.timeout.unwrap_or(MODEL_DISCOVERY_TIMEOUT);
    let resolved = resolve_adk_profile(registry, profile, None)?;
    let ctx = ApiCallContext {
        preset_id: &resolved.preset_id,
        protocol: resolved.protocol,
        base_url: &resolved.endpoints.sdk_base_url,
        api_key: &resolved.api_key,
        model: resolved.model.as_deref(),
    };

    if let Some(hooks) = resolved.probe_hooks.as_ref()
        && let Some(outcome) = race_cancel(
            opts.cancel.as_ref(),
            tokio::time::timeout(timeout, hooks.discover_models(&ctx)),
        )
        .await
        .map_err(|()| AiError::Cancelled)?
        .map_err(|_| AiError::Timeout(timeout))?
    {
        let models = outcome?;
        let count = models.len();
        return Ok(ConnectionResult {
            ok: true,
            summary: format!("Connected ({count} models available)"),
            endpoint: resolved.endpoints.sdk_base_url,
            model_count: Some(count),
            version: None,
        });
    }

    match discover_models_http(http, &resolved, opts).await {
        Ok(models) => {
            let count = models.len();
            Ok(ConnectionResult {
                ok: true,
                summary: format!("Connected ({count} models available)"),
                endpoint: resolved.endpoints.sdk_base_url,
                model_count: Some(count),
                version: None,
            })
        }
        Err(AiError::Http {
            status: Some(404 | 405),
            ..
        }) if resolved.model.is_some()
            && matches!(
                resolved.protocol,
                ApiProtocol::OpenAi | ApiProtocol::Anthropic
            ) =>
        {
            probe_minimal_completion(&resolved, opts).await
        }
        Err(err) => Err(err),
    }
}

pub async fn discover_models(
    http: &reqwest::Client,
    registry: &AiRegistry,
    profile: &ProviderProfile,
    opts: &ProbeOptions,
) -> Result<ModelDiscoveryResult, AiError> {
    if opts.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
        return Err(AiError::Cancelled);
    }
    let timeout = opts.timeout.unwrap_or(MODEL_DISCOVERY_TIMEOUT);
    let resolved = resolve_adk_profile(registry, profile, None)?;
    let ctx = ApiCallContext {
        preset_id: &resolved.preset_id,
        protocol: resolved.protocol,
        base_url: &resolved.endpoints.sdk_base_url,
        api_key: &resolved.api_key,
        model: resolved.model.as_deref(),
    };

    if let Some(hooks) = resolved.probe_hooks.as_ref()
        && let Some(outcome) = race_cancel(
            opts.cancel.as_ref(),
            tokio::time::timeout(timeout, hooks.discover_models(&ctx)),
        )
        .await
        .map_err(|()| AiError::Cancelled)?
        .map_err(|_| AiError::Timeout(timeout))?
    {
        let models = outcome?;
        return Ok(ModelDiscoveryResult { models, note: None });
    }

    let models = discover_models_http(http, &resolved, opts).await?;
    Ok(ModelDiscoveryResult { models, note: None })
}

pub async fn probe_model(
    http: &reqwest::Client,
    registry: &AiRegistry,
    profile: &ProviderProfile,
    model: &str,
    cancel: Option<&CancelToken>,
) -> ModelSpeedResult {
    let started = Instant::now();
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return ModelSpeedResult {
            model: model.to_owned(),
            ok: false,
            elapsed_ms: 0,
            ttft_ms: None,
            budget_exhausted: false,
            detail: "cancelled".into(),
        };
    }

    let resolved = match resolve_adk_profile(registry, profile, Some(model)) {
        Ok(r) => r,
        Err(err) => {
            return ModelSpeedResult {
                model: model.to_owned(),
                ok: false,
                elapsed_ms: elapsed_ms_since(started),
                ttft_ms: None,
                budget_exhausted: false,
                detail: err.to_string(),
            };
        }
    };

    let ctx = ApiCallContext {
        preset_id: &resolved.preset_id,
        protocol: resolved.protocol,
        base_url: &resolved.endpoints.sdk_base_url,
        api_key: &resolved.api_key,
        model: Some(model),
    };

    if let Some(hooks) = resolved.probe_hooks.as_ref()
        && let Some(outcome) = hooks.probe_model(&ctx, model).await
    {
        return match outcome {
            Ok(res) => res,
            Err(err) => ModelSpeedResult {
                model: model.to_owned(),
                ok: false,
                elapsed_ms: elapsed_ms_since(started),
                ttft_ms: None,
                budget_exhausted: false,
                detail: sanitize_secret(&err.to_string(), &resolved.api_key),
            },
        };
    }

    match probe_model_http(http, &resolved, model, cancel, started).await {
        Ok(res) => res,
        Err(err) => ModelSpeedResult {
            model: model.to_owned(),
            ok: false,
            elapsed_ms: elapsed_ms_since(started),
            ttft_ms: None,
            budget_exhausted: false,
            detail: sanitize_secret(&err.to_string(), &resolved.api_key),
        },
    }
}

fn elapsed_ms_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn apply_protocol_and_preset_auth(
    resolved: &ResolvedAdkProfile,
    endpoint: &str,
    headers: &mut HeaderMap,
) -> Result<(), AiError> {
    match resolved.protocol {
        ApiProtocol::OpenAi => {
            if !resolved.api_key.is_empty()
                && !headers.contains_key(AUTHORIZATION)
                && let Ok(val) = HeaderValue::from_str(&format!(
                    "Bearer {}",
                    resolved.api_key
                ))
            {
                headers.insert(AUTHORIZATION, val);
            }
        }
        ApiProtocol::Anthropic => {
            if !resolved.api_key.is_empty()
                && !headers.contains_key("x-api-key")
                && let Ok(val) = HeaderValue::from_str(&resolved.api_key)
            {
                headers.insert("x-api-key", val);
            }
            if !headers.contains_key("anthropic-version") {
                headers.insert(
                    "anthropic-version",
                    HeaderValue::from_static(ANTHROPIC_API_VERSION),
                );
            }
        }
        ApiProtocol::Gemini => {}
    }

    if let Some(ref auth) = resolved.auth {
        let auth_ctx = AuthContext {
            preset_id: &resolved.preset_id,
            model: resolved.model.as_deref(),
            endpoint,
        };
        auth.apply_auth(headers, &auth_ctx).await?;
    }

    Ok(())
}

async fn discover_models_http(
    http: &reqwest::Client,
    resolved: &ResolvedAdkProfile,
    opts: &ProbeOptions,
) -> Result<Vec<DiscoveredModel>, AiError> {
    let primary_url = if resolved.protocol == ApiProtocol::Gemini
        && !resolved.api_key.is_empty()
        && resolved.auth.is_none()
    {
        let mut parsed = url::Url::parse(&resolved.endpoints.models_url)
            .map_err(|err| {
                AiError::InvalidConfig(format!("invalid models URL: {err}"))
            })?;
        parsed
            .query_pairs_mut()
            .append_pair("key", &resolved.api_key);
        parsed.to_string()
    } else {
        resolved.endpoints.models_url.clone()
    };

    match fetch_models_at_url(http, resolved, &primary_url, opts).await {
        Ok(models) => Ok(models),
        Err(AiError::Http {
            status: Some(404), ..
        }) if resolved.preset_id.eq_ignore_ascii_case("ollama")
            && resolved.protocol == ApiProtocol::OpenAi =>
        {
            let tags_url =
                format!("{}/api/tags", resolved.endpoints.origin_url);
            fetch_models_at_url(http, resolved, &tags_url, opts).await
        }
        Err(err) => Err(err),
    }
}

async fn fetch_models_at_url(
    http: &reqwest::Client,
    resolved: &ResolvedAdkProfile,
    url: &str,
    opts: &ProbeOptions,
) -> Result<Vec<DiscoveredModel>, AiError> {
    let timeout = opts.timeout.unwrap_or(MODEL_DISCOVERY_TIMEOUT);
    let base_headers =
        build_header_map(&resolved.default_headers, &resolved.extra_headers)?;

    let fut = async {
        let mut replayed_401 = false;
        loop {
            let mut headers = base_headers.clone();
            apply_protocol_and_preset_auth(resolved, url, &mut headers).await?;

            let mut req = http.get(url).timeout(timeout);
            for (k, v) in &headers {
                req = req.header(k, v);
            }

            let resp = req.send().await.map_err(|err| {
                if err.is_timeout() {
                    AiError::Timeout(timeout)
                } else {
                    AiError::Http {
                        status: err.status().map(|s| s.as_u16()),
                        message: sanitize_secret(
                            &err.to_string(),
                            &resolved.api_key,
                        ),
                    }
                }
            })?;

            let status = resp.status();
            if !status.is_success() {
                let code = status.as_u16();
                let body = resp.text().await.unwrap_or_default();
                let msg = sanitize_secret(&body, &resolved.api_key);
                if code == 401
                    && !replayed_401
                    && let Some(ref auth) = resolved.auth
                    && auth.on_unauthorized(401, &msg).await?
                {
                    replayed_401 = true;
                    continue;
                }
                if matches!(code, 401 | 403) {
                    return Err(AiError::Unauthorized {
                        status: code,
                        message: msg,
                    });
                }
                return Err(AiError::Http {
                    status: Some(code),
                    message: msg,
                });
            }

            let payload: Value =
                resp.json().await.map_err(|err| AiError::Http {
                    status: None,
                    message: sanitize_secret(
                        &format!("invalid models JSON: {err}"),
                        &resolved.api_key,
                    ),
                })?;

            return Ok(parse_models_payload(resolved.protocol, &payload));
        }
    };

    race_cancel(opts.cancel.as_ref(), tokio::time::timeout(timeout, fut))
        .await
        .map_err(|()| AiError::Cancelled)?
        .map_err(|_| AiError::Timeout(timeout))?
}

fn parse_models_payload(
    protocol: ApiProtocol,
    payload: &Value,
) -> Vec<DiscoveredModel> {
    let items = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.get("models").and_then(Value::as_array))
        .or_else(|| payload.as_array());

    let Some(items) = items else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let raw_id = item
            .get("id")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(raw_id) = raw_id else {
            continue;
        };
        let id = if protocol == ApiProtocol::Gemini {
            raw_id.strip_prefix("models/").unwrap_or(raw_id)
        } else {
            raw_id
        };
        if !seen.insert(id.to_owned()) {
            continue;
        }
        let label = item
            .get("display_name")
            .or_else(|| item.get("displayName"))
            .or_else(|| item.get("label"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        out.push(DiscoveredModel {
            id: id.to_owned(),
            label,
            provider: Some(protocol.id().to_owned()),
        });
    }
    out
}

async fn probe_minimal_completion(
    resolved: &ResolvedAdkProfile,
    opts: &ProbeOptions,
) -> Result<ConnectionResult, AiError> {
    let timeout = opts.timeout.unwrap_or(MODEL_DISCOVERY_TIMEOUT);
    let model = resolved.model.as_deref().ok_or_else(|| {
        AiError::InvalidConfig("model name is required".into())
    })?;
    let llm = build_llm_for_resolved(
        resolved,
        model,
        "connection-probe",
        opts.cancel.clone(),
        None,
        Some(1),
        true,
    )
    .await?;

    let mut req =
        LlmRequest::new(model, vec![Content::new("user").with_text("ping")]);
    req.config = Some(GenerateContentConfig {
        max_output_tokens: Some(1),
        ..Default::default()
    });

    let probe_fut = async {
        let mut stream =
            llm.generate_content(req, false).await.map_err(|err| {
                AiError::Runtime(sanitize_secret(
                    &err.to_string(),
                    &resolved.api_key,
                ))
            })?;
        while let Some(item) = stream.next().await {
            match item {
                Ok(resp) => {
                    if let Some(msg) = resp.error_message {
                        return Err(AiError::Runtime(sanitize_secret(
                            &msg,
                            &resolved.api_key,
                        )));
                    }
                }
                Err(err) => {
                    return Err(AiError::Runtime(sanitize_secret(
                        &err.to_string(),
                        &resolved.api_key,
                    )));
                }
            }
        }
        Ok::<(), AiError>(())
    };

    race_cancel(
        opts.cancel.as_ref(),
        tokio::time::timeout(timeout, probe_fut),
    )
    .await
    .map_err(|()| AiError::Cancelled)?
    .map_err(|_| AiError::Timeout(timeout))??;

    Ok(ConnectionResult {
        ok: true,
        summary: format!("Connected via minimal completion ({model})"),
        endpoint: resolved.endpoints.sdk_base_url.clone(),
        model_count: None,
        version: None,
    })
}

enum ProbeSignal {
    Continue,
    EventSeen,
    FirstToken,
    BudgetExhausted,
    Error(String),
}

fn non_empty_str(obj: &Value, key: &str) -> bool {
    obj.get(key)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

fn inspect_probe_chunk(protocol: ApiProtocol, val: &Value) -> ProbeSignal {
    if let Some(err) = val.get("error").filter(|e| !e.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| err.to_string(), ToOwned::to_owned);
        return ProbeSignal::Error(msg);
    }
    if val.get("type").and_then(Value::as_str) == Some("error") {
        return ProbeSignal::Error(val.to_string());
    }

    match protocol {
        ApiProtocol::OpenAi => {
            let Some(choices) = val.get("choices").and_then(Value::as_array)
            else {
                return ProbeSignal::Continue;
            };
            if choices.is_empty() {
                return ProbeSignal::Continue;
            }
            for ch in choices {
                if let Some(delta) = ch.get("delta")
                    && (non_empty_str(delta, "content")
                        || non_empty_str(delta, "reasoning_content")
                        || non_empty_str(delta, "reasoning")
                        || non_empty_str(delta, "thinking")
                        || delta
                            .get("tool_calls")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty()))
                {
                    return ProbeSignal::FirstToken;
                }
                if let Some(msg) = ch.get("message")
                    && (non_empty_str(msg, "content")
                        || non_empty_str(msg, "reasoning_content"))
                {
                    return ProbeSignal::FirstToken;
                }
                if let Some(reason) =
                    ch.get("finish_reason").and_then(Value::as_str)
                    && matches!(reason, "length" | "max_tokens")
                {
                    return ProbeSignal::BudgetExhausted;
                }
            }
            ProbeSignal::EventSeen
        }
        ApiProtocol::Anthropic => {
            let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
            if ev_type == "content_block_delta"
                && let Some(delta) = val.get("delta")
                && (non_empty_str(delta, "text")
                    || non_empty_str(delta, "thinking"))
            {
                return ProbeSignal::FirstToken;
            }
            if ev_type == "message_delta"
                && let Some(stop) =
                    val.pointer("/delta/stop_reason").and_then(Value::as_str)
            {
                return if stop == "max_tokens" {
                    ProbeSignal::BudgetExhausted
                } else {
                    ProbeSignal::EventSeen
                };
            }
            if matches!(
                ev_type,
                "message_start" | "content_block_start" | "message_stop"
            ) {
                ProbeSignal::EventSeen
            } else {
                ProbeSignal::Continue
            }
        }
        ApiProtocol::Gemini => {
            let Some(cand) = val.get("candidates").and_then(|c| c.get(0))
            else {
                return ProbeSignal::Continue;
            };
            if let Some(parts) =
                cand.pointer("/content/parts").and_then(Value::as_array)
                && parts.iter().any(|p| {
                    non_empty_str(p, "text") || p.get("functionCall").is_some()
                })
            {
                return ProbeSignal::FirstToken;
            }
            if cand.get("finishReason").and_then(Value::as_str)
                == Some("MAX_TOKENS")
            {
                return ProbeSignal::BudgetExhausted;
            }
            ProbeSignal::EventSeen
        }
    }
}

fn scan_sse_lines(
    protocol: ApiProtocol,
    bytes: &[u8],
    api_key: &str,
) -> Result<(bool, bool, bool), AiError> {
    let text = String::from_utf8_lossy(bytes);
    let mut saw_event = false;
    let mut saw_budget = false;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        let Some(rest) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let payload = rest.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        match inspect_probe_chunk(protocol, &val) {
            ProbeSignal::Continue => {}
            ProbeSignal::EventSeen => saw_event = true,
            ProbeSignal::FirstToken => return Ok((true, true, false)),
            ProbeSignal::BudgetExhausted => {
                saw_event = true;
                saw_budget = true;
            }
            ProbeSignal::Error(msg) => {
                return Err(AiError::Runtime(sanitize_secret(&msg, api_key)));
            }
        }
    }
    Ok((false, saw_event, saw_budget))
}

async fn probe_model_http(
    http: &reqwest::Client,
    resolved: &ResolvedAdkProfile,
    model: &str,
    cancel: Option<&CancelToken>,
    started: Instant,
) -> Result<ModelSpeedResult, AiError> {
    let (url, base_body) = match resolved.protocol {
        ApiProtocol::OpenAi => (
            resolved.endpoints.chat_completions_url.clone(),
            json!({
                "model": model,
                "messages": [{ "role": "user", "content": "ping" }],
                "stream": true,
                "max_tokens": PROBE_MAX_TOKENS,
            }),
        ),
        ApiProtocol::Anthropic => (
            resolved.endpoints.chat_completions_url.clone(),
            json!({
                "model": model,
                "max_tokens": PROBE_MAX_TOKENS,
                "messages": [{ "role": "user", "content": "ping" }],
                "stream": true,
            }),
        ),
        ApiProtocol::Gemini => {
            let bare = model.strip_prefix("models/").unwrap_or(model);
            let endpoint_base = format!(
                "{}models/{bare}:streamGenerateContent",
                resolved.endpoints.sdk_base_url
            );
            let mut parsed =
                url::Url::parse(&endpoint_base).map_err(|err| {
                    AiError::InvalidConfig(format!("invalid Gemini URL: {err}"))
                })?;
            {
                let mut pairs = parsed.query_pairs_mut();
                pairs.append_pair("alt", "sse");
                if !resolved.api_key.is_empty() && resolved.auth.is_none() {
                    pairs.append_pair("key", &resolved.api_key);
                }
            }
            (
                parsed.to_string(),
                json!({
                    "contents": [{ "role": "user", "parts": [{ "text": "ping" }] }],
                    "generationConfig": { "maxOutputTokens": PROBE_MAX_TOKENS }
                }),
            )
        }
    };

    let base_headers =
        build_header_map(&resolved.default_headers, &resolved.extra_headers)?;

    let probe_fut = async {
        let mut replayed_401 = false;
        let mut resp = loop {
            let mut headers = base_headers.clone();
            if !headers.contains_key(CONTENT_TYPE) {
                headers.insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
            }
            if !headers.contains_key(ACCEPT) {
                headers.insert(
                    ACCEPT,
                    HeaderValue::from_static(
                        "text/event-stream, application/json",
                    ),
                );
            }
            apply_protocol_and_preset_auth(resolved, &url, &mut headers)
                .await?;

            let mut body = base_body.clone();
            if resolved.protocol == ApiProtocol::OpenAi
                && let Some(ref hook) = resolved.request_hook
            {
                let mut req_ctx = ApiRequestContext {
                    preset_id: &resolved.preset_id,
                    model,
                    session_id: "probe",
                    headers: &mut headers,
                    body: &mut body,
                };
                hook.before_request(&mut req_ctx).await?;
            }

            let mut builder =
                http.post(&url).timeout(MODEL_PROBE_TIMEOUT).json(&body);
            for (k, v) in &headers {
                builder = builder.header(k, v);
            }
            let r = builder.send().await.map_err(|err| {
                if err.is_timeout() {
                    AiError::Timeout(MODEL_PROBE_TIMEOUT)
                } else {
                    AiError::Http {
                        status: err.status().map(|s| s.as_u16()),
                        message: sanitize_secret(
                            &err.to_string(),
                            &resolved.api_key,
                        ),
                    }
                }
            })?;

            let status = r.status();
            if status.is_success() {
                break r;
            }
            let code = status.as_u16();
            let err_body = r.text().await.unwrap_or_default();
            let msg = sanitize_secret(&err_body, &resolved.api_key);
            if code == 401
                && !replayed_401
                && let Some(ref auth) = resolved.auth
                && auth.on_unauthorized(401, &msg).await?
            {
                replayed_401 = true;
                continue;
            }
            if matches!(code, 401 | 403) {
                return Err(AiError::Unauthorized {
                    status: code,
                    message: msg,
                });
            }
            return Err(AiError::Http {
                status: Some(code),
                message: msg,
            });
        };

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_streaming = content_type.contains("text/event-stream")
            || content_type.contains("application/x-ndjson");

        let mut raw = Vec::new();
        let mut line_buf = Vec::new();
        let mut saw_event = false;
        let mut saw_budget = false;

        while let Some(chunk) = resp.chunk().await.map_err(|err| {
            if err.is_timeout() {
                AiError::Timeout(MODEL_PROBE_TIMEOUT)
            } else {
                AiError::Http {
                    status: None,
                    message: sanitize_secret(
                        &err.to_string(),
                        &resolved.api_key,
                    ),
                }
            }
        })? {
            if raw.len().saturating_add(chunk.len()) > MAX_PROBE_STREAM_BYTES {
                return Err(AiError::Runtime(
                    "probe stream exceeded byte limit before first token"
                        .into(),
                ));
            }
            raw.extend_from_slice(chunk.as_ref());

            if is_streaming {
                line_buf.extend_from_slice(chunk.as_ref());
                while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
                    let complete_line: Vec<u8> =
                        line_buf.drain(..=nl).collect();
                    let (first, ev, budget) = scan_sse_lines(
                        resolved.protocol,
                        &complete_line,
                        &resolved.api_key,
                    )?;
                    saw_event |= ev;
                    saw_budget |= budget;
                    if first {
                        let ms = elapsed_ms_since(started).max(1);
                        return Ok(ModelSpeedResult {
                            model: model.to_owned(),
                            ok: true,
                            elapsed_ms: ms,
                            ttft_ms: Some(ms),
                            budget_exhausted: false,
                            detail: format!("TTFT {ms} ms"),
                        });
                    }
                }
            }
        }

        if !line_buf.is_empty() {
            let (first, ev, budget) = scan_sse_lines(
                resolved.protocol,
                &line_buf,
                &resolved.api_key,
            )?;
            saw_event |= ev;
            saw_budget |= budget;
            if first {
                let ms = elapsed_ms_since(started).max(1);
                return Ok(ModelSpeedResult {
                    model: model.to_owned(),
                    ok: true,
                    elapsed_ms: ms,
                    ttft_ms: Some(ms),
                    budget_exhausted: false,
                    detail: format!("TTFT {ms} ms"),
                });
            }
        }

        let elapsed = elapsed_ms_since(started).max(1);

        if is_streaming || raw.trim_ascii_start().starts_with(b"data:") {
            if !is_streaming {
                let (first, ev, budget) =
                    scan_sse_lines(resolved.protocol, &raw, &resolved.api_key)?;
                saw_event |= ev;
                saw_budget |= budget;
                if first {
                    return Ok(ModelSpeedResult {
                        model: model.to_owned(),
                        ok: true,
                        elapsed_ms: elapsed,
                        ttft_ms: Some(elapsed),
                        budget_exhausted: false,
                        detail: format!("TTFT {elapsed} ms"),
                    });
                }
            }
            if saw_budget || saw_event {
                return Ok(ModelSpeedResult {
                    model: model.to_owned(),
                    ok: true,
                    elapsed_ms: elapsed,
                    ttft_ms: Some(elapsed),
                    budget_exhausted: saw_budget,
                    detail: if saw_budget {
                        format!("OK (thinking budget {elapsed} ms)")
                    } else {
                        format!("OK ({elapsed} ms)")
                    },
                });
            }
            return Err(AiError::Runtime(
                "probe stream closed without model output".into(),
            ));
        }

        let parsed: Value = serde_json::from_slice(&raw).map_err(|err| {
            AiError::Runtime(sanitize_secret(
                &format!("invalid probe JSON response: {err}"),
                &resolved.api_key,
            ))
        })?;
        match inspect_probe_chunk(resolved.protocol, &parsed) {
            ProbeSignal::Error(msg) => {
                Err(AiError::Runtime(sanitize_secret(&msg, &resolved.api_key)))
            }
            ProbeSignal::BudgetExhausted => Ok(ModelSpeedResult {
                model: model.to_owned(),
                ok: true,
                elapsed_ms: elapsed,
                ttft_ms: Some(elapsed),
                budget_exhausted: true,
                detail: format!("OK (thinking budget {elapsed} ms)"),
            }),
            _ => Ok(ModelSpeedResult {
                model: model.to_owned(),
                ok: true,
                elapsed_ms: elapsed,
                ttft_ms: Some(elapsed),
                budget_exhausted: false,
                detail: format!("OK ({elapsed} ms)"),
            }),
        }
    };

    let timed = async {
        tokio::time::timeout(MODEL_PROBE_TIMEOUT, probe_fut)
            .await
            .map_err(|_| AiError::Timeout(MODEL_PROBE_TIMEOUT))?
    };

    race_cancel(cancel, timed)
        .await
        .map_err(|()| AiError::Cancelled)?
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{ProbeSignal, inspect_probe_chunk, parse_models_payload};
    use crate::api_preset::ApiProtocol;

    #[test]
    fn parse_models_payload_handles_openai_anthropic_and_gemini() {
        let oai = parse_models_payload(
            ApiProtocol::OpenAi,
            &json!({ "data": [{ "id": "gpt-5.2" }, { "id": "gpt-5.2" }] }),
        );
        assert_eq!(oai.len(), 1);
        assert_eq!(oai[0].id, "gpt-5.2");
        assert_eq!(oai[0].provider.as_deref(), Some("openai"));

        let gem = parse_models_payload(
            ApiProtocol::Gemini,
            &json!({
                "models": [{
                    "name": "models/gemini-2.5-pro",
                    "displayName": "Gemini 2.5 Pro"
                }]
            }),
        );
        assert_eq!(gem.len(), 1);
        assert_eq!(gem[0].id, "gemini-2.5-pro");
        assert_eq!(gem[0].label, "Gemini 2.5 Pro");
        assert_eq!(gem[0].provider.as_deref(), Some("gemini"));
    }

    #[test]
    fn inspect_probe_chunk_detects_first_token_for_all_protocols() {
        assert!(matches!(
            inspect_probe_chunk(
                ApiProtocol::OpenAi,
                &json!({"choices": [{"delta": {"reasoning_content": "t"}}]})
            ),
            ProbeSignal::FirstToken
        ));
        assert!(matches!(
            inspect_probe_chunk(
                ApiProtocol::Anthropic,
                &json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": "hi"}})
            ),
            ProbeSignal::FirstToken
        ));
        assert!(matches!(
            inspect_probe_chunk(
                ApiProtocol::Gemini,
                &json!({"candidates": [{"content": {"parts": [{"text": "ok"}]}}]})
            ),
            ProbeSignal::FirstToken
        ));
    }
}
