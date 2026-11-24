use std::fmt;
use std::time::Duration;

use serde::Serialize;
use thiserror::Error;

use crate::model::ModelError;
use crate::state::{TurnEvent, TurnState};

/// Stable error codes used at every kernel boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArguments,
    NotFound,
    PermissionDenied,
    Timeout,
    Cancelled,
    Io,
    ModelProvider,
    StreamCut,
    InvalidResponse,
    ContextOverflow,
    InvalidProfile,
    InvalidTransition,
    InvalidConfig,
    Unsupported,
    VerificationFailed,
    Internal,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::NotFound => "not_found",
            Self::PermissionDenied => "permission_denied",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Io => "io",
            Self::ModelProvider => "model_provider",
            Self::StreamCut => "stream_cut",
            Self::InvalidResponse => "invalid_response",
            Self::ContextOverflow => "context_overflow",
            Self::InvalidProfile => "invalid_profile",
            Self::InvalidTransition => "invalid_transition",
            Self::InvalidConfig => "invalid_config",
            Self::Unsupported => "unsupported",
            Self::VerificationFailed => "verification_failed",
            Self::Internal => "internal",
        }
    }
}

/// Typed tool error returned inside a tool result envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
}

impl ToolError {
    pub fn new(code: ErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    pub fn invalid_arguments(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArguments, message, false)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message, false)
    }

    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::PermissionDenied, message, false)
    }

    /// The wall clock for one call ran out.
    pub fn deadline(limit: Duration) -> Self {
        Self::new(
            ErrorCode::Timeout,
            format!("tool call did not finish within {} ms", limit.as_millis()),
            true,
        )
    }

    /// The command printed nothing for the whole inactivity window. Distinct
    /// from `deadline` on purpose: a `cargo test` that stops printing for sixty
    /// seconds is a different event from a call that ran five minutes, and the
    /// two are fixed by different numbers.
    pub fn idle_window(limit: Duration) -> Self {
        Self::new(
            ErrorCode::Timeout,
            format!(
                "no output for {} ms; the command was stopped",
                limit.as_millis()
            ),
            true,
        )
    }

    pub fn cancelled() -> Self {
        Self::new(ErrorCode::Cancelled, "tool call cancelled", false)
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Io, message, true)
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

/// Turn-level failure with a stable code, a retryable flag and a user message.
#[derive(Debug, Clone, Error)]
pub enum KernelError {
    #[error("invalid transition from {from} on {event}")]
    InvalidTransition { from: TurnState, event: TurnEvent },
    #[error("tool failure: {0}")]
    Tool(ToolError),
    #[error("model failure: {0}")]
    Model(ModelError),
    #[error("timeout during {stage} after {limit_ms} ms")]
    Timeout { stage: &'static str, limit_ms: u64 },
    #[error("cancelled during {stage}")]
    Cancelled { stage: &'static str },
    #[error("context overflow: used {used} tokens, budget {budget}")]
    ContextOverflow { used: u32, budget: u32 },
    #[error("invalid profile: {message}")]
    InvalidProfile { message: String },
    #[error("invalid configuration: {message}")]
    InvalidConfig { message: String },
    #[error("unsupported feature: {feature}")]
    Unsupported { feature: String },
    #[error("verification failed: {failures:?}")]
    VerificationFailed { failures: Vec<String> },
    #[error("i/o failure: {message}")]
    Io { message: String },
    #[error("internal failure: {message}")]
    Internal { message: String },
}

impl KernelError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidTransition { .. } => ErrorCode::InvalidTransition,
            Self::Tool(error) => error.code,
            Self::Model(error) => error.code,
            Self::Timeout { .. } => ErrorCode::Timeout,
            Self::Cancelled { .. } => ErrorCode::Cancelled,
            Self::ContextOverflow { .. } => ErrorCode::ContextOverflow,
            Self::InvalidProfile { .. } => ErrorCode::InvalidProfile,
            Self::InvalidConfig { .. } => ErrorCode::InvalidConfig,
            Self::Unsupported { .. } => ErrorCode::Unsupported,
            Self::VerificationFailed { .. } => ErrorCode::VerificationFailed,
            Self::Io { .. } => ErrorCode::Io,
            Self::Internal { .. } => ErrorCode::Internal,
        }
    }

    pub fn retryable(&self) -> bool {
        match self {
            Self::Tool(error) => error.retryable,
            Self::Model(error) => error.retryable,
            Self::Timeout { .. } | Self::Io { .. } => true,
            Self::InvalidTransition { .. }
            | Self::Cancelled { .. }
            | Self::ContextOverflow { .. }
            | Self::InvalidProfile { .. }
            | Self::InvalidConfig { .. }
            | Self::Unsupported { .. }
            | Self::VerificationFailed { .. }
            | Self::Internal { .. } => false,
        }
    }

    pub fn user_message(&self) -> String {
        self.to_string()
    }
}

/// Joins an error with the reasons behind it.
///
/// A transport error names the request it failed and keeps the reason —
/// `connection refused`, `operation timed out`, `dns error` — in its source
/// chain. A turn that stops on one shows only its message, so the chain has to
/// be walked before the message is written down: "error sending request for url
/// (https://api.example.com)" tells a reader nothing they can act on, while the
/// same error with `tcp connect error: Connection refused` appended tells them
/// the service was not listening.
pub fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !text.is_empty() && !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = std::error::Error::source(cause);
    }
    message
}

#[cfg(test)]
mod tests {
    use super::error_chain;

    #[derive(Debug)]
    struct Cause(&'static str);

    impl std::fmt::Display for Cause {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Cause {}

    #[derive(Debug)]
    struct Outer {
        cause: Cause,
        repeated: bool,
    }

    impl std::fmt::Display for Outer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("error sending request for url (https://api.deepseek.com)")?;
            if self.repeated {
                f.write_str(": operation timed out")?;
            }
            Ok(())
        }
    }

    impl std::error::Error for Outer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.cause)
        }
    }

    #[test]
    fn an_error_names_the_reason_behind_it() {
        let error = Outer {
            cause: Cause("operation timed out"),
            repeated: false,
        };
        assert_eq!(
            error_chain(&error),
            "error sending request for url (https://api.deepseek.com): operation timed out"
        );
    }

    #[test]
    fn a_reason_already_in_the_message_is_not_written_twice() {
        let error = Outer {
            cause: Cause("operation timed out"),
            repeated: true,
        };
        assert_eq!(
            error_chain(&error),
            "error sending request for url (https://api.deepseek.com): operation timed out"
        );
    }
}
