//! Output and model-list parsers for headless CLI tools.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::registry::CliOutputFormat;
use crate::text::{
    clean_terminal_line, clean_terminal_text, extract_json_block,
    strip_thinking_from_text,
};
use crate::types::DiscoveredModel;

/// Structured outcome parsed from a headless CLI invocation's stdout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ParsedCliOutput {
    pub text: String,
    pub reasoning: Option<String>,
    pub session_id: Option<String>,
    pub tool_calls_made: usize,
}

/// Parses CLI stdout according to [`CliOutputFormat`], stripping `<think>`
/// blocks into `reasoning`.
pub(super) fn parse_cli_output(
    raw: &str,
    format: &CliOutputFormat,
) -> ParsedCliOutput {
    match format {
        CliOutputFormat::PlainText => parse_plain_text(raw),
        CliOutputFormat::JsonField(fields) => parse_json_field(raw, fields),
        CliOutputFormat::StreamJson => parse_stream_json(raw),
    }
}

fn parse_plain_text(raw: &str) -> ParsedCliOutput {
    let cleaned = clean_terminal_text(raw);
    let (text, reasoning) = strip_thinking_from_text(&cleaned);
    ParsedCliOutput {
        text,
        reasoning,
        session_id: None,
        tool_calls_made: 0,
    }
}

fn parse_json_field(raw: &str, fields: &[String]) -> ParsedCliOutput {
    let parsed_val = serde_json::from_str::<Value>(raw.trim())
        .ok()
        .or_else(|| {
            extract_json_block(raw)
                .and_then(|block| serde_json::from_str::<Value>(block).ok())
        })
        .or_else(|| {
            raw.lines().rev().find_map(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    serde_json::from_str::<Value>(trimmed).ok()
                }
            })
        });

    let Some(val) = parsed_val else {
        return parse_plain_text(raw);
    };

    let session_id = extract_session_id(&val);
    let mut reasoning_parts = Vec::new();
    if let Some(r) = extract_reasoning_field(&val) {
        reasoning_parts.push(r);
    }

    let extracted_text = find_first_matching_field(&val, fields)
        .unwrap_or_else(|| raw.trim().to_owned());
    let (clean_text, inline_reasoning) =
        strip_thinking_from_text(&extracted_text);
    if let Some(r) = inline_reasoning {
        reasoning_parts.push(r);
    }

    let reasoning = if reasoning_parts.is_empty() {
        None
    } else {
        Some(reasoning_parts.join("\n"))
    };

    ParsedCliOutput {
        text: clean_text,
        reasoning,
        session_id,
        tool_calls_made: 0,
    }
}

fn find_first_matching_field(val: &Value, fields: &[String]) -> Option<String> {
    if let Some(obj) = val.as_object() {
        let mut first_empty = false;
        for field in fields {
            if let Some(candidate) = obj.get(field)
                && let Some(text) = value_as_text(candidate)
            {
                if !text.trim().is_empty() {
                    return Some(text);
                }
                first_empty = true;
            }
        }
        if first_empty {
            return Some(String::new());
        }
        if let Some(msg) = obj.get("message")
            && let Some(text) = value_as_text(msg)
        {
            return Some(text);
        }
    } else if let Some(arr) = val.as_array() {
        for item in arr.iter().rev() {
            if let Some(found) = find_first_matching_field(item, fields) {
                return Some(found);
            }
        }
    }
    None
}

fn value_as_text(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Object(obj) => obj
            .get("text")
            .or_else(|| obj.get("content"))
            .or_else(|| obj.get("result"))
            .or_else(|| obj.get("response"))
            .and_then(value_as_text),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                if let Some(part) = value_as_text(item) {
                    out.push_str(&part);
                }
            }
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

fn extract_session_id(val: &Value) -> Option<String> {
    val.as_object().and_then(|obj| {
        obj.get("session_id")
            .or_else(|| obj.get("sessionId"))
            .or_else(|| obj.get("sessionID"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

fn extract_reasoning_field(val: &Value) -> Option<String> {
    val.as_object().and_then(|obj| {
        obj.get("reasoning")
            .or_else(|| obj.get("thinking"))
            .or_else(|| obj.get("reasoning_content"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

fn parse_stream_json(raw: &str) -> ParsedCliOutput {
    let mut saw_json = false;
    let mut text_buf = String::new();
    let mut reasoning_buf = String::new();
    let mut session_id: Option<String> = None;
    let mut tool_calls_made = 0_usize;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val = serde_json::from_str::<Value>(trimmed).ok().or_else(|| {
            let cleaned = clean_terminal_line(line);
            let t = cleaned.trim();
            (!t.is_empty())
                .then(|| serde_json::from_str::<Value>(t).ok())
                .flatten()
        });
        let Some(val) = val else {
            continue;
        };
        saw_json = true;

        if session_id.is_none() {
            session_id = extract_session_id(&val);
        }

        let event_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        let part_type = val
            .get("part")
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");

        if matches!(event_type, "tool_use" | "tool_call" | "tool")
            || matches!(part_type, "tool" | "tool_use" | "tool_call")
        {
            tool_calls_made += 1;
            continue;
        }

        if matches!(event_type, "reasoning" | "thinking" | "thought")
            || matches!(part_type, "reasoning" | "thinking" | "thought")
        {
            if let Some(chunk) = extract_stream_chunk_text(&val) {
                reasoning_buf.push_str(&chunk);
            }
            continue;
        }

        if let Some(r) = extract_reasoning_field(&val) {
            if !reasoning_buf.is_empty() {
                reasoning_buf.push('\n');
            }
            reasoning_buf.push_str(&r);
        }

        if let Some(chunk) = extract_stream_chunk_text(&val) {
            text_buf.push_str(&chunk);
        } else if let Some(msg) = val.get("message") {
            extract_message_parts(msg, &mut text_buf, &mut reasoning_buf);
        }
    }

    if !saw_json {
        return parse_plain_text(raw);
    }

    let (clean_text, inline_reasoning) = strip_thinking_from_text(&text_buf);
    let trimmed_reasoning = reasoning_buf.trim().to_owned();
    let reasoning = match (trimmed_reasoning.is_empty(), inline_reasoning) {
        (true, None) => None,
        (false, None) => Some(trimmed_reasoning),
        (true, Some(inline)) => Some(inline),
        (false, Some(inline)) => Some(format!("{trimmed_reasoning}\n{inline}")),
    };

    ParsedCliOutput {
        text: clean_text,
        reasoning,
        session_id,
        tool_calls_made,
    }
}

fn extract_stream_chunk_text(val: &Value) -> Option<String> {
    if let Some(part) = val.get("part")
        && let Some(text) = part.get("text").and_then(Value::as_str)
    {
        return Some(text.to_owned());
    }
    if let Some(delta) = val.get("delta")
        && let Some(text) = delta
            .get("text")
            .or_else(|| delta.get("thinking"))
            .and_then(Value::as_str)
    {
        return Some(text.to_owned());
    }
    if let Some(item) = val.get("item")
        && let Some(text) = item.get("text").and_then(Value::as_str)
    {
        return Some(text.to_owned());
    }
    val.get("text")
        .or_else(|| val.get("content"))
        .or_else(|| val.get("result"))
        .or_else(|| val.get("response"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn extract_message_parts(
    msg: &Value,
    text_buf: &mut String,
    reasoning_buf: &mut String,
) {
    let Some(content) = msg.get("content") else {
        return;
    };
    match content {
        Value::String(s) => text_buf.push_str(s),
        Value::Array(parts) => {
            for part in parts {
                let kind =
                    part.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(kind, "thinking" | "reasoning") {
                    if let Some(t) = part
                        .get("thinking")
                        .or_else(|| part.get("text"))
                        .and_then(Value::as_str)
                    {
                        reasoning_buf.push_str(t);
                    }
                } else if let Some(t) = part.get("text").and_then(Value::as_str)
                {
                    text_buf.push_str(t);
                }
            }
        }
        _ => {}
    }
}

fn is_plausible_model_id(token: &str) -> bool {
    !token.is_empty()
        && !token.ends_with(':')
        && !token.ends_with("...")
        && token.bytes().any(|b| b.is_ascii_alphanumeric())
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'_' | b'.' | b'/' | b':')
        })
}

fn push_unique_model(
    out: &mut Vec<DiscoveredModel>,
    seen: &mut HashSet<String>,
    model: DiscoveredModel,
) {
    if seen.insert(model.id.clone()) {
        out.push(model);
    }
}

/// Parses `agy models` stdout into deduplicated [`DiscoveredModel`] entries.
pub(super) fn parse_agy_models(raw: &str) -> Vec<DiscoveredModel> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    for line in raw.lines() {
        let cleaned = clean_terminal_line(line);
        let trimmed = cleaned.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.starts_with('=')
            || trimmed.starts_with('─')
            || trimmed.contains("Fetching")
            || trimmed.contains("Loading")
            || trimmed.ends_with("...")
        {
            continue;
        }

        let Some((id, rest)) = trimmed.split_once(char::is_whitespace) else {
            if is_plausible_model_id(trimmed)
                && !trimmed.eq_ignore_ascii_case("model")
                && !trimmed.eq_ignore_ascii_case("id")
            {
                push_unique_model(
                    &mut models,
                    &mut seen,
                    DiscoveredModel {
                        id: trimmed.to_owned(),
                        label: trimmed.to_owned(),
                        provider: None,
                    },
                );
            }
            continue;
        };

        let label = rest.trim();
        if id.eq_ignore_ascii_case("model") || id.eq_ignore_ascii_case("id") {
            continue;
        }
        if !is_plausible_model_id(id) {
            continue;
        }
        push_unique_model(
            &mut models,
            &mut seen,
            DiscoveredModel {
                id: id.to_owned(),
                label: if label.is_empty() {
                    id.to_owned()
                } else {
                    label.to_owned()
                },
                provider: None,
            },
        );
    }

    models
}

/// Parses `opencode models` stdout into deduplicated [`DiscoveredModel`]
/// entries.
pub(super) fn parse_opencode_models(raw: &str) -> Vec<DiscoveredModel> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    for line in raw.lines() {
        let cleaned = clean_terminal_line(line);
        let trimmed = cleaned.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.starts_with('=')
            || trimmed.starts_with('─')
        {
            continue;
        }

        let token = trimmed.split_whitespace().next().unwrap_or("");
        if token.eq_ignore_ascii_case("model")
            || token.eq_ignore_ascii_case("models")
            || token.eq_ignore_ascii_case("provider")
            || !is_plausible_model_id(token)
        {
            continue;
        }

        let provider = token
            .split_once('/')
            .map(|(p, _)| p.to_owned())
            .filter(|p| !p.is_empty());

        push_unique_model(
            &mut models,
            &mut seen,
            DiscoveredModel {
                id: token.to_owned(),
                label: token.to_owned(),
                provider,
            },
        );
    }

    models
}

/// Parses `pi --list-models` tabular stdout (or single-column model lists) into
/// [`DiscoveredModel`] entries.
pub(super) fn parse_pi_models(raw: &str) -> Vec<DiscoveredModel> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();

    for line in raw.lines() {
        let cleaned = clean_terminal_line(line);
        let trimmed = cleaned.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.starts_with('=')
            || trimmed.starts_with('─')
        {
            continue;
        }

        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        let (provider, model_name) = match cols.as_slice() {
            [token] => {
                if !token.eq_ignore_ascii_case("model")
                    && !token.eq_ignore_ascii_case("models")
                    && !token.eq_ignore_ascii_case("provider")
                    && is_plausible_model_id(token)
                {
                    let provider = token
                        .split_once('/')
                        .map(|(p, _)| p.to_owned())
                        .filter(|p| !p.is_empty());
                    push_unique_model(
                        &mut models,
                        &mut seen,
                        DiscoveredModel {
                            id: (*token).to_owned(),
                            label: (*token).to_owned(),
                            provider,
                        },
                    );
                }
                continue;
            }
            [provider, model_name, ..] => (*provider, *model_name),
            [] => continue,
        };
        if provider.eq_ignore_ascii_case("provider")
            && model_name.eq_ignore_ascii_case("model")
        {
            continue;
        }
        if !is_plausible_model_id(provider)
            || !is_plausible_model_id(model_name)
        {
            continue;
        }

        let prefix = format!("{provider}/");
        let full_id = if model_name.starts_with(&prefix) {
            model_name.to_owned()
        } else {
            format!("{provider}/{model_name}")
        };

        push_unique_model(
            &mut models,
            &mut seen,
            DiscoveredModel {
                id: full_id,
                label: format!("{model_name} ({provider})"),
                provider: Some(provider.to_owned()),
            },
        );
    }

    models
}

/// Generic line-oriented model-list parser for custom CLI subcommands.
pub(super) fn parse_generic_models(raw: &str) -> Vec<DiscoveredModel> {
    parse_agy_models(raw)
}

fn parse_codex_config_toml(raw: &str) -> (Option<String>, Option<String>) {
    let mut in_root = true;
    let mut default_model = None;
    let mut catalog_path = None;

    for raw_line in raw.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_root = false;
            continue;
        }
        if !in_root {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim().trim_matches('"').trim_matches('\'').trim();
        if val.is_empty() {
            continue;
        }
        if key == "model" {
            default_model = Some(val.to_owned());
        } else if key == "model_catalog_json" {
            catalog_path = Some(val.to_owned());
        }
    }

    (default_model, catalog_path)
}

/// Parses Codex `models_cache.json` or custom `model_catalog_json` payload.
pub(super) fn parse_codex_models_json(raw: &str) -> Vec<DiscoveredModel> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(entries) = val
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| val.as_array())
    else {
        return Vec::new();
    };

    let mut visible = Vec::new();
    let mut hidden = Vec::new();
    let mut seen_visible = HashSet::new();
    let mut seen_hidden = HashSet::new();

    for entry in entries {
        let Some(id) = entry
            .get("slug")
            .or_else(|| entry.get("id"))
            .or_else(|| entry.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let display_name = entry
            .get("display_name")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);

        let is_hidden = entry
            .get("visibility")
            .and_then(Value::as_str)
            .is_some_and(|v| v.eq_ignore_ascii_case("hide"));

        let item = DiscoveredModel {
            id: id.to_owned(),
            label: display_name.to_owned(),
            provider: Some("codex".into()),
        };

        if is_hidden {
            push_unique_model(&mut hidden, &mut seen_hidden, item);
        } else {
            push_unique_model(&mut visible, &mut seen_visible, item);
        }
    }

    if visible.is_empty() { hidden } else { visible }
}

/// Reads Codex models safely from `~/.codex` without launching the interactive
/// TUI.
pub(super) fn discover_codex_models_in_dir(
    codex_dir: &Path,
) -> Vec<DiscoveredModel> {
    let config_raw =
        fs::read_to_string(codex_dir.join("config.toml")).unwrap_or_default();
    let (default_model, catalog_opt) = parse_codex_config_toml(&config_raw);

    let mut json_models = Vec::new();
    if let Some(catalog) = catalog_opt {
        let p = Path::new(&catalog);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            codex_dir.join(p)
        };
        if let Ok(raw) = fs::read_to_string(resolved) {
            json_models.extend(parse_codex_models_json(&raw));
        }
    }
    if let Ok(raw) = fs::read_to_string(codex_dir.join("models_cache.json")) {
        json_models.extend(parse_codex_models_json(&raw));
    }

    let mut result = Vec::new();
    let mut seen = HashSet::new();

    if let Some(ref def_id) = default_model {
        let def_label =
            json_models.iter().find(|m| &m.id == def_id).map_or_else(
                || format!("{def_id} (configured)"),
                |m| m.label.clone(),
            );
        push_unique_model(
            &mut result,
            &mut seen,
            DiscoveredModel {
                id: def_id.clone(),
                label: def_label,
                provider: Some("codex".into()),
            },
        );
    }

    for model in json_models {
        push_unique_model(&mut result, &mut seen, model);
    }

    result
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::{
        discover_codex_models_in_dir, parse_agy_models, parse_cli_output,
        parse_opencode_models, parse_pi_models,
    };
    use crate::registry::CliOutputFormat;

    #[test]
    fn parse_cli_output_handles_plain_json_field_and_stream_json() {
        let plain = parse_cli_output(
            "<think>plan step</think>Final answer",
            &CliOutputFormat::PlainText,
        );
        assert_eq!(plain.text, "Final answer");
        assert_eq!(plain.reasoning.as_deref(), Some("plan step"));

        let json_fmt = CliOutputFormat::JsonField(vec![
            "result".into(),
            "response".into(),
            "content".into(),
            "text".into(),
        ]);
        let json_out = parse_cli_output(
            r#"{"result":"<think>why</think>json field answer","session_id":"s-1"}"#,
            &json_fmt,
        );
        assert_eq!(json_out.text, "json field answer");
        assert_eq!(json_out.reasoning.as_deref(), Some("why"));
        assert_eq!(json_out.session_id.as_deref(), Some("s-1"));

        let stream_raw = concat!(
            "{\"type\":\"reasoning\",\"part\":{\"text\":\"think-1\"}}\n",
            "{\"type\":\"tool_use\",\"part\":{\"name\":\"read\"}}\n",
            "{\"type\":\"text\",\"part\":{\"text\":\"hello \"}}\n",
            "{\"type\":\"text\",\"part\":{\"text\":\"stream\"}}\n",
        );
        let stream_out =
            parse_cli_output(stream_raw, &CliOutputFormat::StreamJson);
        assert_eq!(stream_out.text, "hello stream");
        assert_eq!(stream_out.reasoning.as_deref(), Some("think-1"));
        assert_eq!(stream_out.tool_calls_made, 1);
    }

    #[test]
    fn parse_agy_opencode_and_pi_models() {
        let agy_raw = "\x1b[36m⠋ Fetching available models...\x1b[0m\r\
                       \x1b[2Kgemini-4-hydrogen-high  Gemini 4 Hydrogen\n\
                       claude-sonnet-4-6  Claude Sonnet 4.6\n\
                       gemini-4-hydrogen-high  Gemini 4 Hydrogen\n\
                       Loading...\n";
        let agy = parse_agy_models(agy_raw);
        assert_eq!(agy.len(), 2);
        assert_eq!(agy[0].id, "gemini-4-hydrogen-high");
        assert_eq!(agy[0].label, "Gemini 4 Hydrogen");

        let oc_raw = "openai/gpt-5\nanthropic/claude-sonnet-4-6\n";
        let oc = parse_opencode_models(oc_raw);
        assert_eq!(oc.len(), 2);
        assert_eq!(oc[0].id, "openai/gpt-5");
        assert_eq!(oc[0].provider.as_deref(), Some("openai"));

        let pi_table = "provider      model             context\n\
                        openai-codex  gpt-6-sol         272K\n\
                        anthropic     claude-opus-4-6   200K\n";
        let pi = parse_pi_models(pi_table);
        assert_eq!(pi.len(), 2);
        assert_eq!(pi[0].id, "openai-codex/gpt-6-sol");
        assert_eq!(pi[0].provider.as_deref(), Some("openai-codex"));

        let pi_single = "model-alpha\nmodel-beta\n";
        let pi_flat = parse_pi_models(pi_single);
        assert_eq!(pi_flat.len(), 2);
        assert_eq!(pi_flat[0].id, "model-alpha");
    }

    #[test]
    fn discover_codex_models_reads_config_and_cache() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "model = \"gpt-6-sol\"\n[features]\nfoo = true\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("models_cache.json"),
            r#"{"models":[
              {"slug":"gpt-6-sol","display_name":"GPT 6 Sol","visibility":"list"},
              {"slug":"o4-mini","display_name":"o4 Mini","visibility":"list"},
              {"slug":"internal-hidden","display_name":"Hidden","visibility":"hide"}
            ]}"#,
        )
        .unwrap();

        let models = discover_codex_models_in_dir(dir.path());
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["gpt-6-sol", "o4-mini"]);
        assert_eq!(models[0].label, "GPT 6 Sol");
    }
}
