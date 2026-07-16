//! Error types for LLM backends.

use thiserror::Error;

/// Errors that can occur when interacting with LLM backends.
#[derive(Debug, Error)]
pub enum LlmError {
    /// Backend-specific error (e.g., malformed response).
    #[error("Backend error: {0}")]
    BackendError(String),

    /// API error (e.g., rate limit, invalid request).
    #[error("API error: {0}")]
    ApiError(String),

    /// Request timeout.
    #[error("Request timeout after {0} seconds")]
    Timeout(u64),

    /// Invalid API key or authentication failure.
    #[error("Authentication failed: {0}")]
    AuthError(String),

    /// Failed to parse the LLM response.
    #[error("Failed to parse response: {0}")]
    ParseError(String),

    /// No LLM backend configured.
    #[error("No LLM backend configured")]
    NoBackendConfigured,

    /// Unsupported backend type.
    #[error("Unsupported backend type: {0}")]
    UnsupportedBackend(String),
}

impl LlmError {
    /// Create a backend error.
    pub fn backend(message: impl Into<String>) -> Self {
        Self::BackendError(message.into())
    }

    /// Create an API error.
    pub fn api(message: impl Into<String>) -> Self {
        Self::ApiError(message.into())
    }

    /// Create a timeout error.
    pub fn timeout(seconds: u64) -> Self {
        Self::Timeout(seconds)
    }

    /// Create an authentication error.
    pub fn auth(message: impl Into<String>) -> Self {
        Self::AuthError(message.into())
    }

    /// Create a parse error.
    pub fn parse(message: impl Into<String>) -> Self {
        Self::ParseError(message.into())
    }
}
