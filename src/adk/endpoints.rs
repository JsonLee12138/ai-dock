//! Endpoint URL normalization and HTTPS security enforcement for ADK presets.

use url::{Host, Url};

use crate::api_preset::ApiProtocol;
use crate::error::AiError;

/// Normalized HTTP endpoints derived from an [`ApiProtocol`] and base URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedEndpoints {
    pub protocol: ApiProtocol,
    pub origin_url: String,
    pub sdk_base_url: String,
    pub models_url: String,
    pub chat_completions_url: String,
    pub is_loopback: bool,
    pub is_https: bool,
    pub is_official_anthropic: bool,
}

fn strip_suffix_ci<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    if value.len() < suffix.len() {
        return None;
    }
    let split = value.len() - suffix.len();
    if !value.is_char_boundary(split) {
        return None;
    }
    value[split..]
        .eq_ignore_ascii_case(suffix)
        .then_some(&value[..split])
}

fn is_loopback_host(host: Option<&Host<&str>>) -> bool {
    match host {
        Some(Host::Domain(domain)) => {
            let trimmed = domain.trim_end_matches('.');
            trimmed.eq_ignore_ascii_case("localhost")
                || trimmed.to_ascii_lowercase().ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => {
            ip.is_loopback()
                || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        None => false,
    }
}

fn strip_gemini_model_action(path: &str) -> Option<&str> {
    for action in [":streamGenerateContent", ":generateContent"] {
        if let Some(before_action) = strip_suffix_ci(path, action) {
            if let Some(models_idx) =
                before_action.to_ascii_lowercase().rfind("/models/")
            {
                return Some(&before_action[..models_idx]);
            }
            return Some(before_action);
        }
    }
    None
}

/// Normalizes a user-supplied or preset base URL for `protocol` and enforces
/// `https://` unless the host is loopback or `allow_insecure_http` is set.
#[allow(
    dead_code,
    reason = "used by unit tests and general callers without preset context"
)]
pub fn normalize_endpoints(
    protocol: ApiProtocol,
    raw_base_url: Option<&str>,
    allow_insecure_http: bool,
) -> Result<NormalizedEndpoints, AiError> {
    normalize_endpoints_for_preset(
        "",
        protocol,
        raw_base_url,
        allow_insecure_http,
    )
}

/// Normalizes a user-supplied or preset base URL with preset-specific rules
/// (for example, auto-appending `/v1` on Ollama URLs without a path).
pub fn normalize_endpoints_for_preset(
    preset_id: &str,
    protocol: ApiProtocol,
    raw_base_url: Option<&str>,
    allow_insecure_http: bool,
) -> Result<NormalizedEndpoints, AiError> {
    let candidate = raw_base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| protocol.default_base_url());

    if candidate
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(AiError::InvalidConfig(
            "base URL must not contain whitespace or control characters".into(),
        ));
    }

    let mut parsed = Url::parse(candidate).map_err(|err| {
        AiError::InvalidConfig(format!("invalid base URL: {err}"))
    })?;

    let is_https = match parsed.scheme() {
        "https" => true,
        "http" => false,
        other => {
            return Err(AiError::InvalidConfig(format!(
                "unsupported URL scheme `{other}` (expected http or https)"
            )));
        }
    };

    if parsed.host().is_none() {
        return Err(AiError::InvalidConfig(
            "base URL must include a host".into(),
        ));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AiError::InvalidConfig(
            "base URL must not embed credentials".into(),
        ));
    }

    let is_loopback = is_loopback_host(parsed.host().as_ref());

    parsed.set_query(None);
    parsed.set_fragment(None);

    let mut path = parsed.path().trim_end_matches('/').to_owned();
    let is_ollama = preset_id.eq_ignore_ascii_case("ollama")
        && protocol == ApiProtocol::OpenAi;
    match protocol {
        ApiProtocol::OpenAi => {
            let suffixes: &[&str] = if is_ollama {
                &[
                    "/chat/completions",
                    "/models",
                    "/api/tags",
                    "/api/chat",
                    "/api/generate",
                ]
            } else {
                &["/chat/completions", "/models"]
            };
            for suffix in suffixes {
                if let Some(stripped) = strip_suffix_ci(&path, suffix) {
                    path = stripped.trim_end_matches('/').to_owned();
                    break;
                }
            }
            if is_ollama && path.is_empty() {
                "/v1".clone_into(&mut path);
            }
        }
        ApiProtocol::Anthropic => {
            // `adk-anthropic` always appends `/v1/messages`, so strip any
            // trailing `/v1`, `/messages`, or `/models` segments.
            for _ in 0..2 {
                let mut changed = false;
                for suffix in [
                    "/v1/messages",
                    "/v1/models",
                    "/messages",
                    "/models",
                    "/v1",
                ] {
                    if let Some(stripped) = strip_suffix_ci(&path, suffix) {
                        path = stripped.trim_end_matches('/').to_owned();
                        changed = true;
                        break;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        ApiProtocol::Gemini => {
            if let Some(stripped) = strip_gemini_model_action(&path) {
                path = stripped.trim_end_matches('/').to_owned();
            }
            for _ in 0..2 {
                let mut changed = false;
                for suffix in [
                    "/v1beta/models",
                    "/v1/models",
                    "/models",
                    "/v1beta",
                    "/v1",
                ] {
                    if let Some(stripped) = strip_suffix_ci(&path, suffix) {
                        path = stripped.trim_end_matches('/').to_owned();
                        changed = true;
                        break;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
    }

    let mut origin_parsed = parsed.clone();
    origin_parsed.set_path("");
    let origin_url = origin_parsed.as_str().trim_end_matches('/').to_owned();

    parsed.set_path(&path);
    let base_no_slash = parsed.as_str().trim_end_matches('/').to_owned();

    if !is_https && !is_loopback && !allow_insecure_http {
        return Err(AiError::InsecureEndpoint(base_no_slash));
    }

    let is_official_anthropic = protocol == ApiProtocol::Anthropic
        && is_https
        && parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("api.anthropic.com"))
        && path.is_empty();

    let (sdk_base_url, models_url, chat_completions_url) = match protocol {
        ApiProtocol::OpenAi => (
            base_no_slash.clone(),
            format!("{base_no_slash}/models"),
            format!("{base_no_slash}/chat/completions"),
        ),
        ApiProtocol::Anthropic => (
            base_no_slash.clone(),
            format!("{base_no_slash}/v1/models"),
            format!("{base_no_slash}/v1/messages"),
        ),
        ApiProtocol::Gemini => {
            // `adk-gemini` resolves relative paths with `Url::join`, which
            // requires the base URL to end with `/v1beta/`.
            (
                format!("{base_no_slash}/v1beta/"),
                format!("{base_no_slash}/v1beta/models"),
                format!("{base_no_slash}/v1beta/models"),
            )
        }
    };

    Ok(NormalizedEndpoints {
        protocol,
        origin_url,
        sdk_base_url,
        models_url,
        chat_completions_url,
        is_loopback,
        is_https,
        is_official_anthropic,
    })
}

#[cfg(test)]
mod tests {
    use super::{normalize_endpoints, normalize_endpoints_for_preset};
    use crate::api_preset::ApiProtocol;
    use crate::error::AiError;

    #[test]
    fn normalizes_openai_anthropic_and_gemini_suffixes() {
        let oai = normalize_endpoints(
            ApiProtocol::OpenAi,
            Some("https://gateway.example.com/v1/chat/completions/"),
            false,
        )
        .unwrap();
        assert_eq!(oai.sdk_base_url, "https://gateway.example.com/v1");
        assert_eq!(oai.models_url, "https://gateway.example.com/v1/models");
        assert_eq!(
            oai.chat_completions_url,
            "https://gateway.example.com/v1/chat/completions"
        );
        assert!(oai.is_https);
        assert!(!oai.is_loopback);

        let ant = normalize_endpoints(
            ApiProtocol::Anthropic,
            Some("https://api.anthropic.com/v1/messages"),
            false,
        )
        .unwrap();
        assert_eq!(ant.sdk_base_url, "https://api.anthropic.com");
        assert_eq!(ant.models_url, "https://api.anthropic.com/v1/models");
        assert!(ant.is_official_anthropic);

        let gem = normalize_endpoints(
            ApiProtocol::Gemini,
            Some("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent"),
            false,
        )
        .unwrap();
        assert_eq!(
            gem.sdk_base_url,
            "https://generativelanguage.googleapis.com/v1beta/"
        );
        assert_eq!(
            gem.models_url,
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
    }

    #[test]
    fn enforces_https_except_loopback_or_explicit_opt_in_and_rejects_creds() {
        let err = normalize_endpoints(
            ApiProtocol::OpenAi,
            Some("http://llm.example.com/v1"),
            false,
        )
        .unwrap_err();
        assert!(matches!(err, AiError::InsecureEndpoint(_)));

        let allowed = normalize_endpoints(
            ApiProtocol::OpenAi,
            Some("http://llm.example.com/v1"),
            true,
        )
        .unwrap();
        assert!(!allowed.is_https);

        let loopback = normalize_endpoints(
            ApiProtocol::OpenAi,
            Some("http://127.0.0.1:11434/v1"),
            false,
        )
        .unwrap();
        assert!(loopback.is_loopback);

        let cred_err = normalize_endpoints(
            ApiProtocol::OpenAi,
            Some("https://user:secret@api.openai.com/v1"),
            false,
        )
        .unwrap_err();
        assert!(matches!(cred_err, AiError::InvalidConfig(_)));
    }

    #[test]
    fn ollama_preset_appends_v1_when_path_is_empty() {
        let ollama = normalize_endpoints_for_preset(
            "ollama",
            ApiProtocol::OpenAi,
            Some("http://127.0.0.1:11434"),
            false,
        )
        .unwrap();
        assert_eq!(ollama.origin_url, "http://127.0.0.1:11434");
        assert_eq!(ollama.sdk_base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(ollama.models_url, "http://127.0.0.1:11434/v1/models");

        let ollama_tags = normalize_endpoints_for_preset(
            "ollama",
            ApiProtocol::OpenAi,
            Some("http://127.0.0.1:11434/api/tags"),
            false,
        )
        .unwrap();
        assert_eq!(ollama_tags.sdk_base_url, "http://127.0.0.1:11434/v1");

        let generic = normalize_endpoints_for_preset(
            "openai",
            ApiProtocol::OpenAi,
            Some("http://127.0.0.1:8080"),
            false,
        )
        .unwrap();
        assert_eq!(generic.sdk_base_url, "http://127.0.0.1:8080");
    }
}
