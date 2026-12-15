//! Errors shared across crates.

use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq)]
pub enum ProviderError {
    /// The user interrupted.
    #[error("interrupted")]
    Cancelled,
    /// HTTP failure with a status code. `retryable` follows the status (429, 5xx, 408...).
    #[error("HTTP {status}: {message}")]
    Http { status: u16, message: String, retryable: bool, retry_after: Option<f64> },
    /// Network / timeout / stream broke off.
    #[error("connection error: {0}")]
    Connection(String),
    /// The prompt is larger than the model's window.
    #[error("context too long: {0}")]
    ContextTooLong(String),
    /// Missing or bad credentials / configuration.
    #[error("configuration error: {0}")]
    Config(String),
    /// The response could not be understood.
    #[error("bad response: {0}")]
    BadResponse(String),
}

impl ProviderError {
    pub fn is_retryable(&self) -> bool {
        match self {
            ProviderError::Http { retryable, .. } => *retryable,
            ProviderError::Connection(_) | ProviderError::BadResponse(_) => true,
            _ => false,
        }
    }
    pub fn http(status: u16, message: impl Into<String>) -> Self {
        let retryable = matches!(status, 408 | 409 | 425 | 429 | 500..=599);
        ProviderError::Http { status, message: message.into(), retryable, retry_after: None }
    }
}
