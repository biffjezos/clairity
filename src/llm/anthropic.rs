//! Anthropic (Claude) backend implementation for the Clairity service.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::models::{AnalysisConfig, Document};

use super::{BackendType, LlmBackend, LlmError};

/// A message for the Anthropic API request.
#[derive(Debug, Serialize)]
struct RequestMessage {
    /// The role of the message ("user" or "assistant").
    role: String,
    /// The content of the message.
    content: String,
}

/// Anthropic API request body.
#[derive(Debug, Serialize)]
struct AnthropicRequest {
    /// The model to use (e.g., "claude-3-sonnet-20240229").
    model: String,
    /// Maximum tokens to generate.
    max_tokens: u32,
    /// The messages in the conversation.
    messages: Vec<RequestMessage>,
}

/// A content block in the Anthropic API response.
#[derive(Debug, Serialize, Deserialize)]
struct ContentBlock {
    /// The type of content block (e.g., "text").
    r#type: String,
    /// The text content.
    text: String,
}

/// Anthropic API response.
#[derive(Debug, Deserialize)]
struct AnthropicResponse {
    /// The type of response (should be "message").
    r#type: String,
    /// The content blocks in the response.
    content: Vec<ContentBlock>,
}

/// Anthropic backend for LLM analysis.
pub struct AnthropicBackend {
    client: Client,
    api_key: String,
    model: String,
    timeout: Duration,
    base_url: String,
}

impl AnthropicBackend {
    /// Create a new Anthropic backend.
    pub fn new(api_key: String, model: String, timeout_secs: u64) -> Self {
        Self {
            client: Client::new(),
            api_key,
            model,
            timeout: Duration::from_secs(timeout_secs),
            base_url: "https://api.anthropic.com/v1/messages".to_string(),
        }
    }
}

#[async_trait::async_trait]
impl LlmBackend for AnthropicBackend {
    async fn analyze(
        &self,
        prompt: &str,
        _document: &Document,
        _config: &AnalysisConfig,
    ) -> Result<String, LlmError> {
        let request = AnthropicRequest {
            model: self.model.clone(),
            max_tokens: 4096, // Default to a high value for full analysis
            messages: vec![RequestMessage {
                role: "user".to_string(),
                content: prompt.to_string(),
            }],
        };

        eprintln!(
            "Anthropic backend: model={}, api_key_len={}, api_key_start={}",
            self.model,
            self.api_key.len(),
            if self.api_key.len() > 10 {
                &self.api_key[..10]
            } else {
                "too short"
            }
        );

        let response = tokio::time::timeout(
            self.timeout,
            self.client
                .post(&self.base_url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
                .header("content-type", "application/json")
                .json(&request)
                .send(),
        )
        .await
        .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
        .map_err(|e| LlmError::api(e.to_string()))?;

        let status = response.status();
        if !status.is_success() {
            let error_msg = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(LlmError::api(format!(
                "HTTP {}: {}",
                status, error_msg
            )));
        }

        let response_body: AnthropicResponse = response
            .json()
            .await
            .map_err(|e| LlmError::parse(e.to_string()))?;

        if response_body.r#type != "message" {
            return Err(LlmError::backend("Unexpected response type"));
        }

        let text_content = response_body
            .content
            .iter()
            .find(|block| block.r#type == "text")
            .ok_or_else(|| LlmError::backend("No text content in response"))?
            .text
            .clone();

        Ok(text_content)
    }

    fn backend_type(&self) -> BackendType {
        BackendType::Anthropic
    }

    fn model(&self) -> &str {
        &self.model
    }
}
