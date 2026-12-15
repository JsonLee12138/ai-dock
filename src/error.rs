//! Error types and secret-redaction helpers for `ai-dock`.

use std::time::Duration;

/// Unified error returned by all `ai-dock` operations.
#[derive(Debug, thiserror::Error)]
pub enum AiError {
    /// Operation was aborted via [`crate::CancelToken`].
    #[error("operation cancelled")]
    Cancelled,

    /// Invalid configuration or malformed user input.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    /// Non-loopback `http://` endpoint rejected by security policy.
    #[error(
        "insecure HTTP endpoint rejected (enable allow_insecure_http for \
         non-loopback http://): {0}"
    )]
    InsecureEndpoint(String),

    /// Unknown preset, CLI spec, or ACP spec identifier.
    #[error("unknown preset or spec id: {0}")]
    UnknownSpec(String),

    /// Requested task capability is unsupported by the target runtime.
    #[error("unsupported capability: {0}")]
    UnsupportedCapability(String),

    /// Requested runtime or feature is disabled at compile time.
    #[error("feature `{0}` is not enabled in this build of ai-dock")]
    UnsupportedFeature(&'static str),

    /// Authentication or authorization failure from an API endpoint.
    #[error("authentication failed (HTTP {status}): {message}")]
    Unauthorized {
        /// HTTP status code returned by the endpoint.
        status: u16,
        /// Sanitized error message.
        message: String,
    },

    /// Transport or non-auth HTTP error.
    #[error("HTTP request failed: {message}")]
    Http {
        /// Optional HTTP status code if a response was received.
        status: Option<u16>,
        /// Sanitized error message.
        message: String,
    },

    /// Operation exceeded its configured timeout.
    #[error("operation timed out after {0:?}")]
    Timeout(Duration),

    /// Subprocess spawn, exit status, or I/O failure.
    #[error("process execution failed: {0}")]
    Process(String),

    /// Wire protocol violation (ACP JSON-RPC, SSE, or JSON envelope).
    #[error("protocol error: {0}")]
    Protocol(String),

    /// Local environment provisioning failure.
    #[error("provisioning error: {0}")]
    Provision(String),

    /// Model or agent runtime execution error.
    #[error("model/runtime error: {0}")]
    Runtime(String),

    /// Underlying filesystem or OS I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Redacts occurrences of `secret` from `raw` so credentials never leak into
/// [`AiError`] messages or logs.
pub fn sanitize_secret(raw: &str, secret: &str) -> String {
    if secret.is_empty() {
        raw.to_owned()
    } else {
        raw.replace(secret, "[REDACTED]")
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_secret;

    #[test]
    fn sanitize_secret_redacts_non_empty_secrets() {
        assert_eq!(
            sanitize_secret("auth failed for sk-12345 at endpoint", "sk-12345"),
            "auth failed for [REDACTED] at endpoint"
        );
        assert_eq!(sanitize_secret("plain error", ""), "plain error");
    }
}
