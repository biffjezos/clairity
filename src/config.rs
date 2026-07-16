//! Configuration for the Clairity service.

use serde::Deserialize;
use std::env;

use crate::llm::{BackendType, LlmConfig};

/// Application configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    /// LLM backend configuration.
    pub llm: LlmConfig,
    /// Server port.
    #[serde(default = "default_port")]
    pub port: u16,
    /// Log level.
    #[serde(default = "default_log_level")]
    pub log_level: String,
}

fn default_port() -> u16 {
    3000
}

fn default_log_level() -> String {
    "info".to_string()
}

impl AppConfig {
    /// Load configuration from environment variables.
    pub fn load() -> Result<Self, String> {
        // Try to load from .env file first
        dotenvy::dotenv().ok();

        let backend_type = env::var("LLM_BACKEND")
            .unwrap_or_else(|_| "openai".to_string())
            .parse::<BackendType>()
            .map_err(|_| "Invalid LLM_BACKEND value".to_string())?;

        let api_key = env::var("LLM_API_KEY")
            .map_err(|_| "LLM_API_KEY environment variable not set".to_string())?;

        let model = env::var("LLM_MODEL")
            .unwrap_or_else(|_| {
                match backend_type {
                    BackendType::OpenAI => "gpt-4".to_string(),
                    BackendType::Anthropic => "claude-3-sonnet-20240229".to_string(),
                }
            });

        let timeout = env::var("LLM_TIMEOUT")
            .unwrap_or_else(|_| "30".to_string())
            .parse::<u64>()
            .map_err(|_| "Invalid LLM_TIMEOUT value".to_string())?;

        let port = env::var("PORT")
            .unwrap_or_else(|_| "3000".to_string())
            .parse::<u16>()
            .map_err(|_| "Invalid PORT value".to_string())?;

        let log_level = env::var("RUST_LOG")
            .unwrap_or_else(|_| "info".to_string());

        Ok(Self {
            llm: LlmConfig {
                backend_type,
                api_key,
                model,
                timeout,
            },
            port,
            log_level,
        })
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            llm: LlmConfig {
                backend_type: BackendType::OpenAI,
                api_key: "".to_string(),
                model: "gpt-4".to_string(),
                timeout: 30,
            },
            port: 3000,
            log_level: "info".to_string(),
        }
    }
}
