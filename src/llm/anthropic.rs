//! Anthropic (Claude) backend implementation for the Clairity service.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::models::{AnalysisConfig, Document};

use super::{BackendType, BatchRequest, BatchResult, BatchStatus, LlmBackend, LlmError};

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

/// One request within a batch submission - see
/// `AnthropicBackend::submit_batch` and Anthropic's Message Batches API
/// (`POST /v1/messages/batches`).
#[derive(Debug, Serialize)]
struct BatchRequestItem {
    custom_id: String,
    params: AnthropicRequest,
}

#[derive(Debug, Serialize)]
struct BatchCreateRequest {
    requests: Vec<BatchRequestItem>,
}

#[derive(Debug, Deserialize)]
struct BatchCreateResponse {
    id: String,
}

#[derive(Debug, Deserialize)]
struct BatchStatusResponse {
    processing_status: String,
    #[serde(default)]
    results_url: Option<String>,
}

/// One line of a completed batch job's results (`GET results_url`, a
/// `.jsonl` stream - each line parsed independently, see `fetch_batch_results`).
#[derive(Debug, Deserialize)]
struct BatchResultLine {
    custom_id: String,
    result: BatchResultPayload,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum BatchResultPayload {
    #[serde(rename = "succeeded")]
    Succeeded { message: AnthropicResponse },
    #[serde(rename = "errored")]
    Errored { error: BatchResultError },
    #[serde(rename = "canceled")]
    Canceled,
    #[serde(rename = "expired")]
    Expired,
}

#[derive(Debug, Deserialize)]
struct BatchResultError {
    #[serde(default)]
    message: Option<String>,
    #[serde(rename = "type", default)]
    error_type: Option<String>,
}

/// Anthropic backend for LLM analysis.
pub struct AnthropicBackend {
    client: Client,
    api_key: String,
    model: String,
    timeout: Duration,
    base_url: String,
    /// Batch API base, derived from `base_url` (both are always
    /// `https://api.anthropic.com` in practice, but kept alongside rather
    /// than hardcoded so a future custom `base_url` still works).
    batch_base_url: String,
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
            batch_base_url: "https://api.anthropic.com/v1/messages/batches".to_string(),
        }
    }

    fn auth_headers(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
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

    async fn submit_batch(&self, requests: &[BatchRequest]) -> Result<String, LlmError> {
        let items: Vec<BatchRequestItem> = requests
            .iter()
            .map(|r| BatchRequestItem {
                custom_id: r.custom_id.clone(),
                params: AnthropicRequest {
                    model: self.model.clone(),
                    max_tokens: 4096,
                    messages: vec![RequestMessage {
                        role: "user".to_string(),
                        content: r.prompt.clone(),
                    }],
                },
            })
            .collect();

        let response = tokio::time::timeout(
            self.timeout,
            self.auth_headers(self.client.post(&self.batch_base_url))
                .header("content-type", "application/json")
                .json(&BatchCreateRequest { requests: items })
                .send(),
        )
        .await
        .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
        .map_err(|e| LlmError::api(e.to_string()))?;

        let status = response.status();
        if !status.is_success() {
            let error_msg = response.text().await.unwrap_or_else(|_| "Unknown error".to_string());
            return Err(LlmError::api(format!("HTTP {}: {}", status, error_msg)));
        }

        let body: BatchCreateResponse = response.json().await.map_err(|e| LlmError::parse(e.to_string()))?;
        Ok(body.id)
    }

    async fn poll_batch(&self, batch_id: &str) -> Result<BatchStatus, LlmError> {
        let url = format!("{}/{}", self.batch_base_url, batch_id);
        let response = tokio::time::timeout(self.timeout, self.auth_headers(self.client.get(&url)).send())
            .await
            .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
            .map_err(|e| LlmError::api(e.to_string()))?;

        let status = response.status();
        if !status.is_success() {
            let error_msg = response.text().await.unwrap_or_else(|_| "Unknown error".to_string());
            return Err(LlmError::api(format!("HTTP {}: {}", status, error_msg)));
        }

        let body: BatchStatusResponse = response.json().await.map_err(|e| LlmError::parse(e.to_string()))?;
        match body.processing_status.as_str() {
            "ended" => Ok(BatchStatus::Completed),
            "in_progress" | "canceling" => Ok(BatchStatus::Pending),
            other => Ok(BatchStatus::Failed(format!("Unexpected processing_status: {}", other))),
        }
    }

    async fn fetch_batch_results(&self, batch_id: &str) -> Result<Vec<BatchResult>, LlmError> {
        // Anthropic doesn't expose a fixed results URL - it only appears on
        // the status response once the batch has actually ended.
        let status_url = format!("{}/{}", self.batch_base_url, batch_id);
        let response = tokio::time::timeout(self.timeout, self.auth_headers(self.client.get(&status_url)).send())
            .await
            .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
            .map_err(|e| LlmError::api(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let error_msg = response.text().await.unwrap_or_else(|_| "Unknown error".to_string());
            return Err(LlmError::api(format!("HTTP {}: {}", status, error_msg)));
        }

        let body: BatchStatusResponse = response.json().await.map_err(|e| LlmError::parse(e.to_string()))?;
        let results_url = body
            .results_url
            .ok_or_else(|| LlmError::backend("Batch has no results_url yet - it hasn't actually ended"))?;

        let results_response =
            tokio::time::timeout(self.timeout, self.auth_headers(self.client.get(&results_url)).send())
                .await
                .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
                .map_err(|e| LlmError::api(e.to_string()))?;

        if !results_response.status().is_success() {
            let status = results_response.status();
            let error_msg = results_response.text().await.unwrap_or_else(|_| "Unknown error".to_string());
            return Err(LlmError::api(format!("HTTP {}: {}", status, error_msg)));
        }

        let text = results_response
            .text()
            .await
            .map_err(|e| LlmError::api(e.to_string()))?;

        // Results come back as a `.jsonl` stream, one line per originally
        // submitted request - parsed line-by-line rather than as one JSON
        // document, and one bad line is skipped rather than failing the
        // whole batch (the provider itself already isolates per-request
        // outcomes via `BatchResultPayload`; this is the same principle
        // applied to a line we simply couldn't parse at all).
        let mut results = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let parsed: BatchResultLine = match serde_json::from_str(line) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("Failed to parse Anthropic batch result line: {}", e);
                    continue;
                }
            };
            let response = match parsed.result {
                BatchResultPayload::Succeeded { message } => message
                    .content
                    .iter()
                    .find(|b| b.r#type == "text")
                    .map(|b| b.text.clone())
                    .ok_or_else(|| "No text content in batch result".to_string()),
                BatchResultPayload::Errored { error } => Err(format!(
                    "{}: {}",
                    error.error_type.unwrap_or_else(|| "error".to_string()),
                    error.message.unwrap_or_default()
                )),
                BatchResultPayload::Canceled => Err("Request was canceled".to_string()),
                BatchResultPayload::Expired => Err("Request expired before processing".to_string()),
            };
            results.push(BatchResult {
                custom_id: parsed.custom_id,
                response,
            });
        }
        Ok(results)
    }
}
