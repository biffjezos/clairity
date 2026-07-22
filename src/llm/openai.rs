//! OpenAI backend implementation for the Clairity service.
//!
//! Uses reqwest for HTTP requests to avoid OpenSSL dependencies.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::models::{AnalysisConfig, Document};

use super::{AnalyzeResult, BackendType, BatchRequest, BatchResult, BatchStatus, LlmBackend, LlmError};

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
    /// Mistral-only: a stable key that groups requests sharing a prompt
    /// prefix into the same cache scope (cache hits billed at 10% of input
    /// price - see Mistral's prompt-caching docs). OpenAI has no equivalent
    /// field - its own caching is fully automatic, keyed off the prompt
    /// content itself. `None` (omitted from the request) unless
    /// `Settings.llm_prompt_caching_enabled` is on and this is a Mistral
    /// request - see `OpenAiBackend::analyze`.
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
}

/// Fixed cache-scope key sent as Mistral's `prompt_cache_key` - every
/// analysis call shares the same schema+instructions prefix under a given
/// `document_types`/near-duplicate-detection config, so grouping them all
/// under one constant key (rather than a per-page or per-session one)
/// maximizes cache hits instead of fragmenting them.
pub(crate) const MISTRAL_PROMPT_CACHE_KEY: &str = "clairity-analysis";

/// What to send as `OpenAiRequest.prompt_cache_key` (or a batch request's
/// equivalent `body.prompt_cache_key`) for a given backend/caching state -
/// only Mistral has this field, and only when caching was actually
/// requested for this prompt.
fn mistral_prompt_cache_key(backend_type: BackendType, cache_boundary: Option<usize>) -> Option<String> {
    (backend_type == BackendType::Mistral && cache_boundary.is_some())
        .then(|| MISTRAL_PROMPT_CACHE_KEY.to_string())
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
    #[serde(default)]
    usage: Option<OpenAiUsage>,
}

/// Shared by OpenAI's and Mistral's chat completions response shape.
/// `prompt_tokens_details.cached_tokens` is only ever nonzero when
/// `Settings.llm_prompt_caching_enabled` was on for this call and it hit
/// the cache (Mistral: an explicit `prompt_cache_key` match; OpenAI: its
/// own automatic prefix match).
#[derive(Debug, Deserialize)]
struct OpenAiUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<OpenAiPromptTokensDetails>,
}

#[derive(Debug, Deserialize, Default)]
struct OpenAiPromptTokensDetails {
    #[serde(default)]
    cached_tokens: u64,
}

impl From<OpenAiUsage> for super::TokenUsage {
    fn from(u: OpenAiUsage) -> Self {
        super::TokenUsage {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            cached_tokens: u.prompt_tokens_details.unwrap_or_default().cached_tokens,
        }
    }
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

/// Backend for any OpenAI-compatible chat completions API - OpenAI itself,
/// and Mistral, whose API mirrors the same request/response shape closely
/// enough to share this implementation rather than duplicate it (see
/// `with_base_url` and `create_backend`).
pub struct OpenAiBackend {
    client: Client,
    backend_type: BackendType,
    api_key: String,
    model: String,
    timeout: Duration,
    base_url: String,
}

impl OpenAiBackend {
    /// Create a new OpenAI backend.
    pub fn new(api_key: String, model: String, timeout_secs: u64) -> Self {
        Self::with_base_url(
            BackendType::OpenAI,
            api_key,
            model,
            timeout_secs,
            "https://api.openai.com/v1/chat/completions".to_string(),
        )
    }

    /// Create a backend for an OpenAI-compatible API at a different URL
    /// (e.g. Mistral). `backend_type` is what `backend_type()` reports back
    /// - it doesn't change request/response handling, which is identical
    /// across OpenAI-compatible providers.
    pub fn with_base_url(
        backend_type: BackendType,
        api_key: String,
        model: String,
        timeout_secs: u64,
        base_url: String,
    ) -> Self {
        Self {
            client: Client::new(),
            backend_type,
            api_key,
            model,
            timeout: Duration::from_secs(timeout_secs),
            base_url,
        }
    }

    /// Where to upload a batch's input file - OpenAI and Mistral both use a
    /// generic Files API at their respective API roots.
    fn files_url(&self) -> String {
        match self.backend_type {
            BackendType::Mistral => "https://api.mistral.ai/v1/files".to_string(),
            _ => "https://api.openai.com/v1/files".to_string(),
        }
    }

    /// Where to create/list batch jobs - the one part of this that isn't
    /// shared: OpenAI calls this `/v1/batches`, Mistral `/v1/batch/jobs`.
    fn batch_jobs_url(&self) -> String {
        match self.backend_type {
            BackendType::Mistral => "https://api.mistral.ai/v1/batch/jobs".to_string(),
            _ => "https://api.openai.com/v1/batches".to_string(),
        }
    }

    fn batch_job_url(&self, batch_id: &str) -> String {
        format!("{}/{}", self.batch_jobs_url(), batch_id)
    }

    fn file_content_url(&self, file_id: &str) -> String {
        format!("{}/{}/content", self.files_url(), file_id)
    }

    /// Upload a batch's request file (one JSON object per line) and return
    /// its file ID, for use as `submit_batch`'s first step.
    async fn upload_batch_file(&self, jsonl: String) -> Result<String, LlmError> {
        let part = reqwest::multipart::Part::bytes(jsonl.into_bytes())
            .file_name("batch.jsonl")
            .mime_str("application/jsonl")
            .map_err(|e| LlmError::backend(e.to_string()))?;
        let form = reqwest::multipart::Form::new()
            .text("purpose", "batch")
            .part("file", part);

        let response = tokio::time::timeout(
            self.timeout,
            self.client
                .post(self.files_url())
                .header("Authorization", format!("Bearer {}", self.api_key))
                .multipart(form)
                .send(),
        )
        .await
        .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
        .map_err(|e| LlmError::api(e.to_string()))?;

        let status = response.status();
        let body = response.text().await.map_err(|e| LlmError::api(e.to_string()))?;
        if !status.is_success() {
            return Err(LlmError::api(format!(
                "{:?} file upload returned HTTP {}: {}",
                self.backend_type, status, body
            )));
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| LlmError::parse(e.to_string()))?;
        parsed
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| LlmError::parse(format!("No 'id' in file upload response: {}", body)))
    }
}

#[async_trait::async_trait]
impl LlmBackend for OpenAiBackend {
    async fn analyze(
        &self,
        prompt: &str,
        _document: &Document,
        _config: &AnalysisConfig,
        // OpenAI caches matching prompt prefixes fully automatically (no
        // request-level opt-in) once a prompt is long enough - this backend
        // ignores the boundary itself for OpenAI, unlike Anthropic's
        // explicit `cache_control`. Mistral, however, has its own explicit
        // `prompt_cache_key` field - see `MISTRAL_PROMPT_CACHE_KEY`.
        cache_boundary: Option<usize>,
    ) -> Result<AnalyzeResult, LlmError> {
        let request = OpenAiRequest {
            model: self.model.clone(),
            messages: vec![OpenAiMessage {
                role: "user".to_string(),
                content: prompt.to_string(),
            }],
            max_tokens: 4096,
            prompt_cache_key: mistral_prompt_cache_key(self.backend_type, cache_boundary),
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
                "{:?} API returned error (HTTP {}): {}",
                self.backend_type, status, body
            )));
        }

        let response_body: OpenAiResponse = serde_json::from_str(&body)
            .map_err(|e| LlmError::parse(format!(
                "Failed to parse {:?} response: {}. Response body: {}",
                self.backend_type, e, body
            )))?;

        let content = response_body
            .choices
            .first()
            .map(|choice| choice.message.content.clone())
            .ok_or_else(|| LlmError::backend(format!("No content in {:?} response", self.backend_type)))?;

        Ok(AnalyzeResult {
            text: content,
            usage: response_body.usage.map(Into::into),
        })
    }

    fn backend_type(&self) -> BackendType {
        self.backend_type
    }

    fn model(&self) -> &str {
        &self.model
    }

    async fn submit_batch(&self, requests: &[BatchRequest]) -> Result<String, LlmError> {
        if !matches!(self.backend_type, BackendType::OpenAI | BackendType::Mistral) {
            return Err(LlmError::UnsupportedBackend(format!(
                "{:?} does not support batch processing",
                self.backend_type
            )));
        }

        // One JSON object per line, each a full chat-completions request
        // body addressed back to its page via `custom_id` - the shape both
        // OpenAI's and Mistral's batch file formats expect.
        let mut jsonl = String::new();
        for r in requests {
            let mut body = serde_json::json!({
                "model": self.model,
                "messages": [{"role": "user", "content": r.prompt}],
                "max_tokens": 4096,
            });
            if let Some(cache_key) = mistral_prompt_cache_key(self.backend_type, r.cache_boundary) {
                body["prompt_cache_key"] = serde_json::json!(cache_key);
            }
            let line = serde_json::json!({
                "custom_id": r.custom_id,
                "method": "POST",
                "url": "/v1/chat/completions",
                "body": body,
            });
            jsonl.push_str(&line.to_string());
            jsonl.push('\n');
        }

        let file_id = self.upload_batch_file(jsonl).await?;

        let job_body = match self.backend_type {
            BackendType::Mistral => serde_json::json!({
                "input_files": [file_id],
                "endpoint": "/v1/chat/completions",
                "model": self.model,
            }),
            _ => serde_json::json!({
                "input_file_id": file_id,
                "endpoint": "/v1/chat/completions",
                "completion_window": "24h",
            }),
        };

        let response = tokio::time::timeout(
            self.timeout,
            self.client
                .post(self.batch_jobs_url())
                .header("Authorization", format!("Bearer {}", self.api_key))
                .header("Content-Type", "application/json")
                .json(&job_body)
                .send(),
        )
        .await
        .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
        .map_err(|e| LlmError::api(e.to_string()))?;

        let status = response.status();
        let body = response.text().await.map_err(|e| LlmError::api(e.to_string()))?;
        if !status.is_success() {
            return Err(LlmError::api(format!(
                "{:?} batch create returned HTTP {}: {}",
                self.backend_type, status, body
            )));
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| LlmError::parse(e.to_string()))?;
        parsed
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| LlmError::parse(format!("No 'id' in batch create response: {}", body)))
    }

    async fn poll_batch(&self, batch_id: &str) -> Result<BatchStatus, LlmError> {
        let response = tokio::time::timeout(
            self.timeout,
            self.client
                .get(self.batch_job_url(batch_id))
                .header("Authorization", format!("Bearer {}", self.api_key))
                .send(),
        )
        .await
        .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
        .map_err(|e| LlmError::api(e.to_string()))?;

        let status = response.status();
        let body = response.text().await.map_err(|e| LlmError::api(e.to_string()))?;
        if !status.is_success() {
            return Err(LlmError::api(format!(
                "{:?} batch poll returned HTTP {}: {}",
                self.backend_type, status, body
            )));
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| LlmError::parse(e.to_string()))?;
        let job_status = parsed.get("status").and_then(|v| v.as_str()).unwrap_or("");
        Ok(match job_status {
            "completed" | "SUCCESS" => BatchStatus::Completed,
            "validating" | "in_progress" | "finalizing" | "QUEUED" | "RUNNING" => BatchStatus::Pending,
            "failed" | "expired" | "cancelled" | "FAILED" | "TIMEOUT_EXCEEDED" | "CANCELLED" => {
                BatchStatus::Failed(format!("Batch job status: {}", job_status))
            }
            // An unrecognized status is more likely a provider-side value
            // we haven't seen than a hard failure - keep waiting rather
            // than giving up on the batch.
            _ => BatchStatus::Pending,
        })
    }

    async fn fetch_batch_results(&self, batch_id: &str) -> Result<Vec<BatchResult>, LlmError> {
        let response = tokio::time::timeout(
            self.timeout,
            self.client
                .get(self.batch_job_url(batch_id))
                .header("Authorization", format!("Bearer {}", self.api_key))
                .send(),
        )
        .await
        .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
        .map_err(|e| LlmError::api(e.to_string()))?;

        let status = response.status();
        let body = response.text().await.map_err(|e| LlmError::api(e.to_string()))?;
        if !status.is_success() {
            return Err(LlmError::api(format!(
                "{:?} batch status returned HTTP {}: {}",
                self.backend_type, status, body
            )));
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| LlmError::parse(e.to_string()))?;
        let output_field = match self.backend_type {
            BackendType::Mistral => "output_file",
            _ => "output_file_id",
        };
        let output_file_id = parsed
            .get(output_field)
            .and_then(|v| v.as_str())
            .ok_or_else(|| LlmError::backend("Batch job has no output file yet - it hasn't actually completed"))?
            .to_string();

        let content_response = tokio::time::timeout(
            self.timeout,
            self.client
                .get(self.file_content_url(&output_file_id))
                .header("Authorization", format!("Bearer {}", self.api_key))
                .send(),
        )
        .await
        .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
        .map_err(|e| LlmError::api(e.to_string()))?;

        let content_status = content_response.status();
        let text = content_response
            .text()
            .await
            .map_err(|e| LlmError::api(e.to_string()))?;
        if !content_status.is_success() {
            return Err(LlmError::api(format!(
                "{:?} batch output file returned HTTP {}: {}",
                self.backend_type, content_status, text
            )));
        }

        // One JSON object per line - one bad line is skipped rather than
        // failing the whole batch, same reasoning as the Anthropic backend.
        let mut results = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let parsed_line: serde_json::Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("Failed to parse {:?} batch result line: {}", self.backend_type, e);
                    continue;
                }
            };
            let Some(custom_id) = parsed_line.get("custom_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let custom_id = custom_id.to_string();
            let body = parsed_line.get("response").and_then(|r| r.get("body"));
            let response = if let Some(error) = parsed_line.get("error").filter(|e| !e.is_null()) {
                Err(error.to_string())
            } else {
                body.and_then(|b| b.get("choices"))
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("message"))
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_str())
                    .map(|s| s.to_string())
                    .ok_or_else(|| format!("No content found in batch result: {}", line))
            };
            let usage = body
                .and_then(|b| b.get("usage"))
                .and_then(|u| serde_json::from_value::<OpenAiUsage>(u.clone()).ok())
                .map(Into::into);
            results.push(BatchResult { custom_id, response, usage });
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_usage_converts_into_token_usage_with_cached_tokens() {
        let usage = OpenAiUsage {
            prompt_tokens: 1013,
            completion_tokens: 30,
            prompt_tokens_details: Some(OpenAiPromptTokensDetails { cached_tokens: 1008 }),
        };
        let converted: super::super::TokenUsage = usage.into();
        assert_eq!(converted.prompt_tokens, 1013);
        assert_eq!(converted.completion_tokens, 30);
        assert_eq!(converted.cached_tokens, 1008);
    }

    #[test]
    fn openai_usage_defaults_cached_tokens_to_zero_when_details_are_absent() {
        let usage = OpenAiUsage {
            prompt_tokens: 500,
            completion_tokens: 40,
            prompt_tokens_details: None,
        };
        let converted: super::super::TokenUsage = usage.into();
        assert_eq!(converted.cached_tokens, 0);
    }

    #[test]
    fn mistral_prompt_cache_key_is_set_only_for_mistral_with_caching_requested() {
        assert_eq!(
            mistral_prompt_cache_key(BackendType::Mistral, Some(42)),
            Some(MISTRAL_PROMPT_CACHE_KEY.to_string())
        );
    }

    #[test]
    fn mistral_prompt_cache_key_is_none_when_caching_is_disabled() {
        assert_eq!(mistral_prompt_cache_key(BackendType::Mistral, None), None);
    }

    #[test]
    fn mistral_prompt_cache_key_is_none_for_openai_even_with_caching_requested() {
        // OpenAI has no such field - its caching is fully automatic.
        assert_eq!(mistral_prompt_cache_key(BackendType::OpenAI, Some(42)), None);
    }
}
