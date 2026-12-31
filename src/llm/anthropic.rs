//! Anthropic (Claude) backend implementation for the Clairity service.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::models::{AnalysisConfig, Document};

use super::{AnalyzeResult, BackendType, BatchRequest, BatchResult, BatchStatus, LlmBackend, LlmError};

/// A message for the Anthropic API request. `content` is either a plain
/// string (the uncached path) or an array of content blocks (the cached
/// path, where the static prefix block carries `cache_control`) - see
/// `build_message_content`.
#[derive(Debug, Serialize)]
struct RequestMessage {
    /// The role of the message ("user" or "assistant").
    role: String,
    /// The content of the message.
    content: MessageContent,
}

/// See `RequestMessage::content`.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum MessageContent {
    Text(String),
    Blocks(Vec<ContentBlockRequest>),
}

#[derive(Debug, Serialize)]
struct ContentBlockRequest {
    #[serde(rename = "type")]
    block_type: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Debug, Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    control_type: String,
}

/// Build a request message's content, splitting `prompt` at `cache_boundary`
/// (see `LlmBackend::analyze`) into a cache-marked static block plus an
/// uncached per-document block when caching is requested, or a single plain
/// string when it isn't - identical wire format to before prompt caching
/// existed in the `None` case.
fn build_message_content(prompt: &str, cache_boundary: Option<usize>) -> MessageContent {
    match cache_boundary {
        // A boundary at or past the end of the prompt would leave nothing
        // to mark as per-document content - fall back to uncached rather
        // than send a pointless empty block.
        Some(boundary) if boundary > 0 && boundary < prompt.len() => {
            let (static_part, dynamic_part) = prompt.split_at(boundary);
            MessageContent::Blocks(vec![
                ContentBlockRequest {
                    block_type: "text".to_string(),
                    text: static_part.to_string(),
                    cache_control: Some(CacheControl {
                        control_type: "ephemeral".to_string(),
                    }),
                },
                ContentBlockRequest {
                    block_type: "text".to_string(),
                    text: dynamic_part.to_string(),
                    cache_control: None,
                },
            ])
        }
        _ => MessageContent::Text(prompt.to_string()),
    }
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
    /// Provider-generated message identifier. Anthropic Messages does not
    /// expose a corresponding retrieve endpoint in this integration.
    #[serde(default)]
    id: Option<String>,
    /// The type of response (should be "message").
    r#type: String,
    /// The content blocks in the response.
    content: Vec<ContentBlock>,
    /// Absent on some malformed/error-adjacent responses - kept optional
    /// rather than failing the whole response over a missing usage block.
    #[serde(default)]
    usage: Option<AnthropicUsage>,
}

/// Anthropic's per-response token accounting - `cache_read_input_tokens`
/// and `cache_creation_input_tokens` are only ever nonzero when
/// `Settings.llm_prompt_caching_enabled` was on for this call.
///
/// Unlike OpenAI/Mistral, Anthropic's `input_tokens` counts only the
/// *fresh* (non-cached) input for this call - `cache_read_input_tokens`
/// and `cache_creation_input_tokens` are separate, additive counters, not
/// a subset of `input_tokens`. `TokenUsage::prompt_tokens` is documented
/// as the *total* prompt size, so it has to be the sum of all three, or
/// accumulated stats undercount real usage (and can even show more
/// cached tokens than "prompt" tokens, which is what tipped this off).
#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
}

impl From<AnthropicUsage> for super::TokenUsage {
    fn from(u: AnthropicUsage) -> Self {
        super::TokenUsage {
            prompt_tokens: u.input_tokens + u.cache_read_input_tokens + u.cache_creation_input_tokens,
            completion_tokens: u.output_tokens,
            cached_tokens: u.cache_read_input_tokens,
        }
    }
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
        Self::with_base_url(
            api_key,
            model,
            timeout_secs,
            "https://api.anthropic.com/v1/messages".to_string(),
        )
    }

    fn with_base_url(api_key: String, model: String, timeout_secs: u64, base_url: String) -> Self {
        let api_root = base_url.trim_end_matches("/v1/messages");
        let batch_base_url = format!("{}/v1/messages/batches", api_root);
        Self {
            client: Client::new(),
            api_key,
            model,
            timeout: Duration::from_secs(timeout_secs),
            base_url,
            batch_base_url,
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
        cache_boundary: Option<usize>,
    ) -> Result<AnalyzeResult, LlmError> {
        let request = AnthropicRequest {
            model: self.model.clone(),
            max_tokens: 4096, // Default to a high value for full analysis
            messages: vec![RequestMessage {
                role: "user".to_string(),
                content: build_message_content(prompt, cache_boundary),
            }],
        };

        tracing::debug!(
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

        Ok(AnalyzeResult {
            text: text_content,
            usage: response_body.usage.map(Into::into),
            provider_request_id: response_body.id,
        })
    }

    fn sync_request_capabilities(&self) -> super::SyncRequestCapabilities {
        // The Messages API returns a message ID but this integration has no
        // provider endpoint to retrieve a prior synchronous message by ID and
        // does not assume undocumented idempotency semantics.
        super::SyncRequestCapabilities::default()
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
                        content: build_message_content(&r.prompt, r.cache_boundary),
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

    async fn list_batches(&self) -> Result<Vec<super::ProviderBatch>, LlmError> {
        let mut batches = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut url = reqwest::Url::parse(&self.batch_base_url)
                .map_err(|e| LlmError::api(e.to_string()))?;
            // Anthropic's current Messages Batches API allows up to 1000
            // items per page. Use the maximum to reduce startup inventory
            // round-trips for workspaces with a large batch history.
            url.query_pairs_mut().append_pair("limit", "1000");
            if let Some(cursor) = &after {
                url.query_pairs_mut().append_pair("after_id", cursor);
            }
            let response = tokio::time::timeout(
                self.timeout,
                self.auth_headers(self.client.get(url)).send(),
            ).await.map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
              .map_err(|e| LlmError::api(e.to_string()))?;
            let status = response.status();
            let body = response.text().await.map_err(|e| LlmError::api(e.to_string()))?;
            if !status.is_success() {
                return Err(LlmError::api(format!("Anthropic batch listing returned HTTP {}: {}", status, body)));
            }
            let parsed: serde_json::Value = serde_json::from_str(&body).map_err(|e| LlmError::parse(e.to_string()))?;
            let data = parsed.get("data").and_then(|v| v.as_array())
                .ok_or_else(|| LlmError::parse("Anthropic batch listing response has no data array"))?;
            let count = data.len();
            for item in data {
                let id = item.get("id").and_then(|v| v.as_str()).unwrap_or_default();
                if id.is_empty() { continue; }
                let counts = item.get("request_counts").cloned();
                let total_requests = counts.as_ref().and_then(|v| v.as_object()).map(|obj| {
                    obj.values().filter_map(|v| v.as_u64()).sum::<u64>() as usize
                });
                batches.push(super::ProviderBatch {
                    id: id.to_string(),
                    status: item.get("processing_status").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                    created_at: item.get("created_at")
                        .and_then(|v| v.as_str())
                        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                        .map(|value| value.timestamp()),
                    // Anthropic's batch object does not expose a batch-level model.
                    model: None,
                    metadata: None,
                    request_counts: counts,
                    total_requests,
                });
            }
            let has_more = parsed.get("has_more").and_then(|v| v.as_bool()).unwrap_or(false);
            if !has_more {
                break;
            }
            if count == 0 {
                return Err(LlmError::parse("Anthropic batch listing reported has_more with an empty page"));
            }
            let next_cursor = parsed.get("last_id").and_then(|v| v.as_str())
                .filter(|cursor| !cursor.is_empty())
                .ok_or_else(|| LlmError::parse("Anthropic batch listing reported has_more without last_id"))?;
            if after.as_deref() == Some(next_cursor) {
                return Err(LlmError::parse("Anthropic batch listing cursor did not advance"));
            }
            after = Some(next_cursor.to_string());
        }
        Ok(batches)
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
                    tracing::warn!("Failed to parse Anthropic batch result line: {}", e);
                    continue;
                }
            };
            let (response, usage) = match parsed.result {
                BatchResultPayload::Succeeded { message } => {
                    let usage = message.usage.map(Into::into);
                    let text = message
                        .content
                        .iter()
                        .find(|b| b.r#type == "text")
                        .map(|b| b.text.clone())
                        .ok_or_else(|| "No text content in batch result".to_string());
                    (text, usage)
                }
                BatchResultPayload::Errored { error } => (
                    Err(format!(
                        "{}: {}",
                        error.error_type.unwrap_or_else(|| "error".to_string()),
                        error.message.unwrap_or_default()
                    )),
                    None,
                ),
                BatchResultPayload::Canceled => (Err("Request was canceled".to_string()), None),
                BatchResultPayload::Expired => (Err("Request expired before processing".to_string()), None),
            };
            results.push(BatchResult {
                custom_id: parsed.custom_id,
                response,
                usage,
            });
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn anthropic_batch_http_contract_creates_lists_polls_and_fetches_results() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut create, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 8192];
            let n = create.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..n]);
            assert!(request.starts_with("POST /v1/messages/batches HTTP/1.1"));
            assert!(request.to_ascii_lowercase().contains("x-api-key: test"));
            assert!(request.contains("\\"custom_id\\":\\"job-anthropic\\""));
            let body = r#"{"id":"msgbatch-1"}"#;
            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            create.write_all(response.as_bytes()).await.unwrap();

            let (mut list, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = list.read(&mut request).await.unwrap();
            assert!(String::from_utf8_lossy(&request[..n]).starts_with("GET /v1/messages/batches?limit=1000 HTTP/1.1"));
            let body = r#"{"data":[{"id":"msgbatch-1","processing_status":"in_progress","request_counts":{"processing":1,"succeeded":0,"errored":0,"canceled":0,"expired":0}}],"has_more":false}"#;
            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            list.write_all(response.as_bytes()).await.unwrap();

            let (mut poll, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = poll.read(&mut request).await.unwrap();
            assert!(String::from_utf8_lossy(&request[..n]).starts_with("GET /v1/messages/batches/msgbatch-1 HTTP/1.1"));
            let body = r#"{"processing_status":"ended","results_url":"http://PLACEHOLDER/v1/results"}"#;
            let body = body.replace("PLACEHOLDER", &address.to_string());
            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            poll.write_all(response.as_bytes()).await.unwrap();

            let (mut status_again, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = status_again.read(&mut request).await.unwrap();
            assert!(String::from_utf8_lossy(&request[..n]).starts_with("GET /v1/messages/batches/msgbatch-1 HTTP/1.1"));
            let body = format!(r#"{{"processing_status":"ended","results_url":"http://{}/v1/results"}}"#, address);
            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            status_again.write_all(response.as_bytes()).await.unwrap();

            let (mut results, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = results.read(&mut request).await.unwrap();
            assert!(String::from_utf8_lossy(&request[..n]).starts_with("GET /v1/results HTTP/1.1"));
            let body = r#"{"custom_id":"job-anthropic","result":{"type":"succeeded","message":{"type":"message","content":[{"type":"text","text":"anthropic answer"}],"usage":{"input_tokens":11,"output_tokens":4}}}}"#;
            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/jsonl\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            results.write_all(response.as_bytes()).await.unwrap();
        });
        let backend = AnthropicBackend::with_base_url(
            "test".into(), "claude-test".into(), 5,
            format!("http://{}/v1/messages", address),
        );
        let batch_id = backend.submit_batch(&[BatchRequest {
            custom_id: "job-anthropic".into(),
            prompt: "analyze this".into(),
            cache_boundary: None,
        }]).await.unwrap();
        assert_eq!(batch_id, "msgbatch-1");
        let batches = backend.list_batches().await.unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].id, "msgbatch-1");
        assert!(matches!(backend.poll_batch("msgbatch-1").await.unwrap(), BatchStatus::Completed));
        let results = backend.fetch_batch_results("msgbatch-1").await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].custom_id, "job-anthropic");
        assert_eq!(results[0].response.as_deref().unwrap(), "anthropic answer");
        assert_eq!(results[0].usage.as_ref().unwrap().prompt_tokens, 11);
        server.await.unwrap();
    }

    #[test]
    fn anthropic_does_not_advertise_sync_lookup_or_idempotency() {
        let backend = AnthropicBackend::new("test".into(), "model".into(), 5);
        assert_eq!(
            backend.sync_request_capabilities(),
            super::super::SyncRequestCapabilities::default()
        );
    }

    #[tokio::test]
    async fn anthropic_message_lookup_is_explicitly_unsupported() {
        let backend = AnthropicBackend::new("test".into(), "model".into(), 5);
        let result = backend.lookup_sync_request(super::super::SyncRequestLookupQuery {
            provider_request_id: Some("msg_test"),
            clairity_job_id: None,
            idempotency_key: None,
        }).await;
        assert!(matches!(result, Err(LlmError::UnsupportedBackend(_))));
    }

    #[test]
    fn anthropic_usage_sums_fresh_and_cached_tokens_into_prompt_tokens() {
        // Anthropic reports input_tokens as only the *fresh* portion -
        // cache_read/cache_creation are separate, additive counters, not a
        // subset of input_tokens (unlike OpenAI/Mistral). prompt_tokens
        // must be their sum to represent the true total prompt size.
        let usage = AnthropicUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_read_input_tokens: 900,
            cache_creation_input_tokens: 20,
        };
        let converted: super::super::TokenUsage = usage.into();
        assert_eq!(converted.prompt_tokens, 1020);
        assert_eq!(converted.completion_tokens, 50);
        assert_eq!(converted.cached_tokens, 900);
    }

    #[test]
    fn anthropic_usage_defaults_cache_fields_to_zero_when_absent() {
        let usage = AnthropicUsage {
            input_tokens: 1000,
            output_tokens: 50,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
        };
        let converted: super::super::TokenUsage = usage.into();
        assert_eq!(converted.prompt_tokens, 1000);
        assert_eq!(converted.cached_tokens, 0);
    }

    #[test]
    fn build_message_content_is_plain_text_when_caching_is_disabled() {
        let content = build_message_content("schema+instructions\ndocument text", None);
        match content {
            MessageContent::Text(t) => assert_eq!(t, "schema+instructions\ndocument text"),
            MessageContent::Blocks(_) => panic!("expected plain text, got content blocks"),
        }
    }

    #[test]
    fn build_message_content_splits_into_a_cached_prefix_and_uncached_suffix() {
        let prompt = "STATIC PREFIX\nDOCUMENT BODY";
        let boundary = "STATIC PREFIX\n".len();
        let content = build_message_content(prompt, Some(boundary));
        match content {
            MessageContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 2);
                assert_eq!(blocks[0].text, "STATIC PREFIX\n");
                assert!(blocks[0].cache_control.is_some());
                assert_eq!(blocks[1].text, "DOCUMENT BODY");
                assert!(blocks[1].cache_control.is_none());
            }
            MessageContent::Text(_) => panic!("expected content blocks, got plain text"),
        }
    }

    #[test]
    fn build_message_content_falls_back_to_plain_text_for_a_degenerate_boundary() {
        let prompt = "short prompt";
        // A boundary at (or past) the prompt's full length would leave no
        // per-document content to mark as uncached.
        assert!(matches!(
            build_message_content(prompt, Some(prompt.len())),
            MessageContent::Text(_)
        ));
        assert!(matches!(build_message_content(prompt, Some(0)), MessageContent::Text(_)));
    }
}
