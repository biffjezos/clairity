//! LLM backend abstraction for the Clairity service.
//!
//! This module defines the trait and types for LLM backends (OpenAI, Anthropic, etc.).

pub mod anthropic;
pub mod error;
pub mod openai;

use serde::{Deserialize, Serialize};
use std::str::FromStr;

use crate::models::{AnalysisConfig, Document};
use error::LlmError;

/// Configuration for an LLM backend.
#[derive(Debug, Clone, Deserialize)]
pub struct LlmConfig {
    /// Type of backend (e.g., OpenAI, Anthropic).
    #[serde(deserialize_with = "deserialize_backend_type")]
    pub backend_type: BackendType,
    /// API key for the backend.
    pub api_key: String,
    /// Model to use (e.g., "gpt-4", "claude-3-sonnet").
    pub model: String,
    /// Request timeout in seconds.
    #[serde(default = "default_timeout")]
    pub timeout: u64,
}

fn default_timeout() -> u64 {
    30
}

/// Deserialize BackendType from string.
fn deserialize_backend_type<'de, D>(deserializer: D) -> Result<BackendType, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s: String = Deserialize::deserialize(deserializer)?;
    BackendType::from_str(&s).map_err(serde::de::Error::custom)
}

/// Supported LLM backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendType {
    OpenAI,
    Anthropic,
    /// Mistral's chat completions API is OpenAI-compatible (same request/
    /// response shape), so this reuses `openai::OpenAiBackend` with a
    /// different base URL rather than a separate implementation - see
    /// `create_backend`.
    Mistral,
}

impl FromStr for BackendType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "openai" => Ok(Self::OpenAI),
            "anthropic" => Ok(Self::Anthropic),
            "mistral" => Ok(Self::Mistral),
            _ => Err(format!("Unknown backend type: {}", s)),
        }
    }
}

impl BackendType {
    fn as_str(&self) -> &'static str {
        match self {
            BackendType::OpenAI => "openai",
            BackendType::Anthropic => "anthropic",
            BackendType::Mistral => "mistral",
        }
    }
}

/// Trait for LLM backends.
/// 
/// Implementations must be thread-safe (Send + Sync) for use in Axum handlers.
#[async_trait::async_trait]
pub trait LlmBackend: Send + Sync {
    /// Analyze a document and return the result.
    /// 
    /// # Arguments
    /// * `prompt` - The full prompt to send to the LLM.
    /// * `document` - The document to analyze.
    /// * `config` - Analysis configuration (fields, output format, etc.).
    /// 
    /// # Returns
    /// The raw LLM response (JSON or TOML string).
    async fn analyze(
        &self,
        prompt: &str,
        document: &Document,
        config: &AnalysisConfig,
    ) -> Result<String, LlmError>;

    /// Get the backend type.
    fn backend_type(&self) -> BackendType;

    /// Get the model name.
    fn model(&self) -> &str;
}

/// Factory function to create an LLM backend from config.
pub async fn create_backend(config: &LlmConfig) -> Result<Box<dyn LlmBackend>, LlmError> {
    match config.backend_type {
        BackendType::OpenAI => {
            let backend = openai::OpenAiBackend::new(
                config.api_key.clone(),
                config.model.clone(),
                config.timeout,
            );
            Ok(Box::new(backend))
        }
        BackendType::Anthropic => {
            let backend = anthropic::AnthropicBackend::new(
                config.api_key.clone(),
                config.model.clone(),
                config.timeout,
            );
            Ok(Box::new(backend))
        }
        BackendType::Mistral => {
            let backend = openai::OpenAiBackend::with_base_url(
                BackendType::Mistral,
                config.api_key.clone(),
                config.model.clone(),
                config.timeout,
                "https://api.mistral.ai/v1/chat/completions".to_string(),
            );
            Ok(Box::new(backend))
        }
    }
}
