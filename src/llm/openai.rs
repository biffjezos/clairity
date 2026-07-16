//! OpenAI backend implementation for the Clairity service.
//!
//! Uses reqwest for HTTP requests to avoid OpenSSL dependencies.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::models::{AnalysisConfig, Document};

use super::{BackendType, LlmBackend, LlmError};

/// OpenAI API request body.
#[derive(Debug, Serialize)]
struct OpenAiRequest {
    /// The model to use (e.g., "gpt-4").
    model: String,
    /// The messages in the conversation.
    messages: Vec<OpenAiMessage>,
    /// Maximum tokens to generate.
    #[serde(default = "default_max_tokens")]
    max_tokens: u32,
}

fn default_max_tokens() -> u32 {
    4096
}

/// A message in the OpenAI API.
#[derive(Debug, Serialize)]
struct OpenAiMessage {
    /// The role of the message ("user", "assistant", or "system").
    role: String,
    /// The content of the message.
    content: String,
}

/// OpenAI API response.
#[derive(Debug, Deserialize)]
struct OpenAiResponse {
    /// List of choices.
    choices: Vec<OpenAiChoice>,
}

/// A single choice in the OpenAI API response.
#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    /// The message content.
    message: OpenAiMessageResponse,
}

/// The message in the response.
#[derive(Debug, Deserialize)]
struct OpenAiMessageResponse {
    /// The content of the message.
    content: String,
}

/// OpenAI backend for LLM analysis.
pub struct OpenAiBackend {
    client: Client,
    api_key: String,
    model: String,
    timeout: Duration,
    base_url: String,
}

impl OpenAiBackend {
    /// Create a new OpenAI backend.
    pub fn new(api_key: String, model: String, timeout_secs: u64) -> Self {
        Self {
            client: Client::new(),
            api_key,
            model,
            timeout: Duration::from_secs(timeout_secs),
            base_url: "https://api.openai.com/v1/chat/completions".to_string(),
        }
    }
}

#[async_trait::async_trait]
impl LlmBackend for OpenAiBackend {
    async fn analyze(
        &self,
        prompt: &str,
        _document: &Document,
        _config: &AnalysisConfig,
    ) -> Result<String, LlmError> {
        let request = OpenAiRequest {
            model: self.model.clone(),
            messages: vec![OpenAiMessage {
                role: "user".to_string(),
                content: prompt.to_string(),
            }],
            max_tokens: 4096,
        };

        let response = tokio::time::timeout(
            self.timeout,
            self.client
                .post(&self.base_url)
                .header("Authorization", format!("Bearer {}", self.api_key))
                .header("Content-Type", "application/json")
                .json(&request)
                .send(),
        )
        .await
        .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
        .map_err(|e| LlmError::api(e.to_string()))?;

        let status = response.status();
        let body = response.text().await
            .map_err(|e| LlmError::api(format!("Failed to read response body: {}", e)))?;

        // If the response is not successful, return the error message
        if !status.is_success() {
            return Err(LlmError::api(format!(
                "OpenAI API returned error (HTTP {}): {}",
                status, body
            )));
        }

        let response_body: OpenAiResponse = serde_json::from_str(&body)
            .map_err(|e| LlmError::parse(format!(
                "Failed to parse OpenAI response: {}. Response body: {}",
                e, body
            )))?;

        let content = response_body
            .choices
            .first()
            .map(|choice| choice.message.content.clone())
            .ok_or_else(|| LlmError::backend("No content in OpenAI response"))?;

        Ok(content)
    }

    fn backend_type(&self) -> BackendType {
        BackendType::OpenAI
    }

    fn model(&self) -> &str {
        &self.model
    }
}
