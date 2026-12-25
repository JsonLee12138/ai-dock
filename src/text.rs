//! Terminal output cleanup, thinking-tag extraction, and JSON block helpers.

/// Extracts `<think>...</think>` blocks (including unclosed trailing blocks)
/// from `input`, returning `(cleaned_text, extracted_reasoning)`.
#[cfg(any(test, feature = "cli", feature = "acp", feature = "adk"))]
pub(crate) fn strip_thinking_from_text(
    input: &str,
) -> (String, Option<String>) {
    let mut clean = String::with_capacity(input.len());
    let mut reasoning = Vec::new();
    let mut rest = input;

    while let Some(start) = find_ascii_ci(rest, "<think>") {
        clean.push_str(&rest[..start]);
        let after_open = &rest[start + "<think>".len()..];
        if let Some(end) = find_ascii_ci(after_open, "</think>") {
            let inner = after_open[..end].trim();
            if !inner.is_empty() {
                reasoning.push(inner.to_owned());
            }
            rest = &after_open[end + "</think>".len()..];
        } else {
            // Unclosed `<think>` runs to the end of the text.
            let inner = after_open.trim();
            if !inner.is_empty() {
                reasoning.push(inner.to_owned());
            }
            rest = "";
            break;
        }
    }

    clean.push_str(rest);
    let cleaned = clean.trim().to_owned();
    let extracted = if reasoning.is_empty() {
        None
    } else {
        Some(reasoning.join("\n"))
    };
    (cleaned, extracted)
}

#[cfg(any(test, feature = "cli", feature = "acp", feature = "adk"))]
fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    let needle_bytes = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .enumerate()
        .find_map(|(idx, window)| {
            (haystack.is_char_boundary(idx)
                && window.eq_ignore_ascii_case(needle_bytes))
            .then_some(idx)
        })
}

/// Strips `\r` progress-rewrite prefixes, ANSI CSI/OSC sequences, and control
/// characters (except `\t`) from a terminal line.
pub(crate) fn clean_terminal_line(line: &str) -> String {
    let latest = line
        .trim_end_matches('\r')
        .rsplit('\r')
        .next()
        .unwrap_or("");
    let mut out = String::with_capacity(latest.len());
    let mut chars = latest.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for seq_ch in chars.by_ref() {
                        if ('@'..='~').contains(&seq_ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(seq_ch) = chars.next() {
                        if seq_ch == '\x07' {
                            break;
                        }
                        if seq_ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if !ch.is_control() || ch == '\t' {
            out.push(ch);
        }
    }
    out
}

/// Cleans each line of multi-line terminal output using
/// [`clean_terminal_line`] while preserving newlines.
#[cfg(any(test, feature = "cli"))]
pub(crate) fn clean_terminal_text(raw: &str) -> String {
    raw.lines()
        .map(clean_terminal_line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Returns the first non-empty cleaned line bounded by `max_chars` characters.
pub(crate) fn first_line_snippet(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(clean_terminal_line)
        .map(|s| s.trim().to_owned())
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    if line.chars().count() <= max_chars {
        line
    } else if max_chars == 0 {
        String::new()
    } else {
        let prefix: String = line.chars().take(max_chars).collect();
        format!("{prefix}…")
    }
}

/// Extracts a fenced ```` ```json ... ``` ```` block or the first balanced
/// `{...}` / `[...]` JSON substring from `raw`.
#[cfg(any(test, feature = "cli"))]
pub(crate) fn extract_json_block(raw: &str) -> Option<&str> {
    if let Some(fenced) = extract_fenced_json(raw) {
        return Some(fenced);
    }
    extract_balanced_json(raw)
}

#[cfg(any(test, feature = "cli"))]
fn extract_fenced_json(raw: &str) -> Option<&str> {
    let mut rest = raw;
    let mut offset = 0;
    while let Some(fence_pos) = rest.find("```") {
        let after_fence = &rest[fence_pos + 3..];
        let Some(nl_pos) = after_fence.find('\n') else {
            break;
        };
        let lang = after_fence[..nl_pos].trim().to_ascii_lowercase();
        let body_start = offset + fence_pos + 3 + nl_pos + 1;
        let body_slice = &raw[body_start..];
        if let Some(end_pos) = body_slice.find("```") {
            let candidate = body_slice[..end_pos].trim();
            if lang == "json"
                || (lang.is_empty()
                    && (candidate.starts_with('{')
                        || candidate.starts_with('[')))
            {
                return Some(candidate);
            }
            let advance = fence_pos + 3 + nl_pos + 1 + end_pos + 3;
            offset += advance;
            rest = &raw[offset..];
        } else {
            break;
        }
    }
    None
}

#[cfg(any(test, feature = "cli"))]
fn extract_balanced_json(raw: &str) -> Option<&str> {
    for (start, ch) in raw.char_indices() {
        let close = match ch {
            '{' => '}',
            '[' => ']',
            _ => continue,
        };
        let mut depth = 0_usize;
        let mut in_string = false;
        let mut escaped = false;
        for (rel_idx, c) in raw[start..].char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_string = false;
                }
                continue;
            }
            match c {
                '"' => in_string = true,
                c if c == ch => depth += 1,
                c if c == close => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(&raw[start..=start + rel_idx]);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        clean_terminal_line, clean_terminal_text, extract_json_block,
        first_line_snippet, strip_thinking_from_text,
    };

    #[test]
    fn strip_thinking_handles_closed_and_unclosed_blocks() {
        let (clean, reason) = strip_thinking_from_text(
            "<THINK>step 1\nstep 2</THINK>\n\nFinal answer.",
        );
        assert_eq!(clean, "Final answer.");
        assert_eq!(reason.as_deref(), Some("step 1\nstep 2"));

        let (clean_unclosed, reason_unclosed) =
            strip_thinking_from_text("Prefix <think>trailing thought");
        assert_eq!(clean_unclosed, "Prefix");
        assert_eq!(reason_unclosed.as_deref(), Some("trailing thought"));

        let (plain, no_reason) = strip_thinking_from_text("  just text  ");
        assert_eq!(plain, "just text");
        assert!(no_reason.is_none());
    }

    #[test]
    fn clean_terminal_line_strips_cr_ansi_and_osc() {
        let raw = "spinner\r\x1b[32mcli 1.2.3\x1b[0m\x1b]0;title\x07\x08";
        assert_eq!(clean_terminal_line(raw), "cli 1.2.3");

        let osc_st = "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\";
        assert_eq!(clean_terminal_line(osc_st), "link");

        assert_eq!(
            clean_terminal_line("kept trailing cr\r"),
            "kept trailing cr"
        );
        assert_eq!(
            clean_terminal_text("spin\r\x1b[32mone\x1b[0m\r\ntwo\r\n"),
            "one\ntwo"
        );
    }

    #[test]
    fn first_line_snippet_respects_unicode_boundaries() {
        let text = "\n\n\x1b[31m  你好世界Hello  \x1b[0m\nsecond line";
        assert_eq!(first_line_snippet(text, 4), "你好世界…");
        assert_eq!(first_line_snippet(text, 20), "你好世界Hello");
        assert_eq!(first_line_snippet("", 10), "");
    }

    #[test]
    fn extract_json_block_handles_fences_and_strings_with_braces() {
        let fenced = "Here is output:\n```json\n{\"a\": 1}\n```\n";
        assert_eq!(extract_json_block(fenced), Some("{\"a\": 1}"));

        let balanced =
            r#"log prefix {"msg":"brace } inside \"str\"", "n":[1,2]} suffix"#;
        assert_eq!(
            extract_json_block(balanced),
            Some(r#"{"msg":"brace } inside \"str\"", "n":[1,2]}"#)
        );

        let array = "prefix [1, 2, 3] tail";
        assert_eq!(extract_json_block(array), Some("[1, 2, 3]"));
        assert_eq!(extract_json_block("no json here"), None);
    }
}
