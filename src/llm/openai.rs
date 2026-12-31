//! OpenAI backend implementation for the Clairity service.
//!
//! Uses reqwest for HTTP requests to avoid OpenSSL dependencies.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::models::{AnalysisConfig, Document};

use super::{AnalyzeResult, BackendType, BatchRequest, BatchResult, BatchStatus, LlmBackend, LlmError};

#[derive(Debug, Serialize)]
struct OpenAiRequest {
    model: String,
    messages: Vec<OpenAiMessage>,
    #[serde(default = "default_max_tokens")]
    max_completion_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
    /// OpenAI stores chat completions only when requested. Mistral's
    /// OpenAI-compatible endpoint does not advertise this storage contract.
    #[serde(skip_serializing_if = "Option::is_none")]
    store: Option<bool>,
    /// Provider-visible correlation metadata, supported for OpenAI stored completions.
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<serde_json::Value>,
}

pub(crate) const MISTRAL_PROMPT_CACHE_KEY: &str = "clairity-analysis";

fn mistral_prompt_cache_key(backend_type: BackendType, cache_boundary: Option<usize>) -> Option<String> {
    (backend_type == BackendType::Mistral && cache_boundary.is_some())
        .then(|| MISTRAL_PROMPT_CACHE_KEY.to_string())
}

fn default_max_tokens() -> u32 {
    4096
}

#[derive(Debug, Serialize)]
struct OpenAiMessage {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct OpenAiResponse {
    #[serde(default)]
    id: Option<String>,
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    usage: Option<OpenAiUsage>,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct OpenAiCompletionList {
    #[serde(default)]
    data: Vec<OpenAiResponse>,
    #[serde(default)]
    has_more: bool,
}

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

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessageResponse,
}

/// The message in the response.
#[derive(Debug, Deserialize)]
struct OpenAiMessageResponse {
    content: String,
}

pub struct OpenAiBackend {
    client: Client,
    backend_type: BackendType,
    api_key: String,
    model: String,
    timeout: Duration,
    base_url: String,
}

impl OpenAiBackend {
    pub fn new(api_key: String, model: String, timeout_secs: u64) -> Self {
        Self::with_base_url(
            BackendType::OpenAI,
            api_key,
            model,
            timeout_secs,
            "https://api.openai.com/v1/chat/completions".to_string(),
        )
    }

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

    fn files_url(&self) -> String {
        let root = self.base_url.trim_end_matches("/chat/completions");
        format!("{}/files", root)
    }

    fn batch_jobs_url(&self) -> String {
        let root = self.base_url.trim_end_matches("/chat/completions");
        match self.backend_type {
            BackendType::Mistral => format!("{}/batch/jobs", root),
            _ => format!("{}/batches", root),
        }
    }

    fn batch_job_url(&self, batch_id: &str) -> String {
        format!("{}/{}", self.batch_jobs_url(), batch_id)
    }

    fn file_content_url(&self, file_id: &str) -> String {
        format!("{}/{}/content", self.files_url(), file_id)
    }

    async fn analyze_request(
        &self,
        prompt: &str,
        cache_boundary: Option<usize>,
        metadata: Option<&serde_json::Value>,
    ) -> Result<AnalyzeResult, LlmError> {
        let request = OpenAiRequest {
            model: self.model.clone(),
            messages: vec![OpenAiMessage {
                role: "user".to_string(),
                content: prompt.to_string(),
            }],
            max_completion_tokens: 4096,
            prompt_cache_key: mistral_prompt_cache_key(self.backend_type, cache_boundary),
            store: (self.backend_type == BackendType::OpenAI).then_some(true),
            metadata: (self.backend_type == BackendType::OpenAI)
                .then(|| metadata.cloned())
                .flatten(),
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
        let content = response_body.choices.first()
            .map(|choice| choice.message.content.clone())
            .ok_or_else(|| LlmError::backend(format!("No content in {:?} response", self.backend_type)))?;
        Ok(AnalyzeResult {
            text: content,
            usage: response_body.usage.map(Into::into),
            provider_request_id: response_body.id,
        })
    }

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
        cache_boundary: Option<usize>,
    ) -> Result<AnalyzeResult, LlmError> {
        self.analyze_request(prompt, cache_boundary, None).await
    }

    async fn analyze_with_metadata(
        &self,
        prompt: &str,
        _document: &Document,
        _config: &AnalysisConfig,
        cache_boundary: Option<usize>,
        metadata: Option<&serde_json::Value>,
    ) -> Result<AnalyzeResult, LlmError> {
        self.analyze_request(prompt, cache_boundary, metadata).await
    }

    fn sync_request_capabilities(&self) -> super::SyncRequestCapabilities {
        match self.backend_type {
            // OpenAI's stored Chat Completions API supports retrieval by the
            // returned completion ID. It does not document an idempotency
            // guarantee for X-Client-Request-Id; that header is diagnostic only.
            BackendType::OpenAI => super::SyncRequestCapabilities {
                lookup_by_request_id: true,
                lookup_by_metadata: true,
                ..Default::default()
            },
            // Mistral's compatible endpoint has no documented stored-completion
            // retrieval contract. Do not inherit OpenAI's capability.
            BackendType::Mistral | BackendType::Custom | BackendType::Anthropic => Default::default(),
        }
    }

    async fn lookup_sync_request(
        &self,
        query: super::SyncRequestLookupQuery<'_>,
    ) -> Result<super::SyncRequestLookup, LlmError> {
        if self.backend_type != BackendType::OpenAI {
            return Err(LlmError::UnsupportedBackend(format!(
                "{:?} does not support stored chat-completion lookup",
                self.backend_type
            )));
        }
        if query.idempotency_key.is_some() {
            return Err(LlmError::UnsupportedBackend(
                "OpenAI Chat Completions does not support lookup by idempotency key".to_string(),
            ));
        }
        if query.provider_request_id.is_none() && query.clairity_job_id.is_none() {
            return Err(LlmError::backend(
                "OpenAI completion lookup requires a provider completion ID or Clairity job ID"
            ));
        }

        if let Some(completion_id) = query.provider_request_id.filter(|id| !id.trim().is_empty()) {
            let url = format!("{}/{}", self.base_url.trim_end_matches('/'), completion_id);
            let response = tokio::time::timeout(
                self.timeout,
                self.client
                    .get(url)
                    .header("Authorization", format!("Bearer {}", self.api_key))
                    .send(),
            )
            .await
            .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
            .map_err(|e| LlmError::api(e.to_string()))?;
            let status = response.status();
            let body = response.text().await.map_err(|e| LlmError::api(e.to_string()))?;
            if status.is_success() {
                let response_body: OpenAiResponse = serde_json::from_str(&body)
                    .map_err(|e| LlmError::parse(format!("Failed to parse stored OpenAI completion: {}", e)))?;
                let content = response_body.choices.first()
                    .map(|choice| choice.message.content.clone())
                    .ok_or_else(|| LlmError::backend("Stored OpenAI completion has no message content"))?;
                return Ok(super::SyncRequestLookup::Completed(AnalyzeResult {
                    text: content,
                    usage: response_body.usage.map(Into::into),
                    provider_request_id: response_body.id.or_else(|| Some(completion_id.to_string())),
                }));
            }
            if status != reqwest::StatusCode::NOT_FOUND {
                return Err(LlmError::api(format!(
                    "OpenAI completion lookup returned HTTP {}: {}", status, body
                )));
            }
            // A 404 is inconclusive, but metadata lookup may still find the
            // stored completion if its ID was not durably recorded.
        }

        let clairity_job_id = query.clairity_job_id
            .filter(|id| !id.trim().is_empty());
        let Some(clairity_job_id) = clairity_job_id else {
            return Ok(super::SyncRequestLookup::Unknown);
        };
        let mut url = reqwest::Url::parse(&self.base_url)
            .map_err(|e| LlmError::backend(format!("Invalid OpenAI Chat Completions URL: {}", e)))?;
        url.query_pairs_mut()
            .append_pair("metadata[clairity_job_id]", clairity_job_id)
            .append_pair("model", &self.model)
            .append_pair("limit", "2")
            .append_pair("order", "desc");
        let response = tokio::time::timeout(
            self.timeout,
            self.client
                .get(url)
                .header("Authorization", format!("Bearer {}", self.api_key))
                .send(),
        )
        .await
        .map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
        .map_err(|e| LlmError::api(e.to_string()))?;
        let status = response.status();
        let body = response.text().await.map_err(|e| LlmError::api(e.to_string()))?;
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(super::SyncRequestLookup::Unknown);
        }
        if !status.is_success() {
            return Err(LlmError::api(format!(
                "OpenAI completion metadata lookup returned HTTP {}: {}", status, body
            )));
        }
        let completions: OpenAiCompletionList = serde_json::from_str(&body)
            .map_err(|e| LlmError::parse(format!(
                "Failed to parse OpenAI completion metadata search: {}", e
            )))?;
        if completions.data.len() != 1 || completions.has_more {
            // Zero matches, or more than one possible match, cannot establish
            // a unique result for this durable job.
            return Ok(super::SyncRequestLookup::Unknown);
        }
        let completion = completions.data.into_iter().next().unwrap();
        if completion.metadata.as_ref()
            .and_then(|metadata| metadata.get("clairity_job_id"))
            .and_then(serde_json::Value::as_str) != Some(clairity_job_id) {
            return Ok(super::SyncRequestLookup::Unknown);
        }
        let Some(completion_id) = completion.id.clone() else {
            return Ok(super::SyncRequestLookup::Unknown);
        };
        let content = completion.choices.first()
            .map(|choice| choice.message.content.clone())
            .ok_or_else(|| LlmError::backend("Stored OpenAI completion has no message content"))?;
        Ok(super::SyncRequestLookup::Completed(AnalyzeResult {
            text: content,
            usage: completion.usage.map(Into::into),
            provider_request_id: Some(completion_id),
        }))
    }

    fn backend_type(&self) -> BackendType {
        self.backend_type
    }

    fn model(&self) -> &str {
        &self.model
    }

    async fn submit_batch(&self, requests: &[BatchRequest]) -> Result<String, LlmError> {
        self.submit_batch_with_metadata(requests, &serde_json::Value::Null).await
    }

    async fn submit_batch_with_metadata(
        &self,
        requests: &[BatchRequest],
        metadata_value: &serde_json::Value,
    ) -> Result<String, LlmError> {
        let metadata = if metadata_value.is_null() { None } else { Some(metadata_value) };
        if !matches!(self.backend_type, BackendType::OpenAI | BackendType::Mistral) {
            return Err(LlmError::UnsupportedBackend(format!(
                "{:?} does not support batch processing",
                self.backend_type
            )));
        }

        let mut jsonl = String::new();
        for r in requests {
            let mut body = serde_json::json!({
                "model": self.model,
                "messages": [{"role": "user", "content": r.prompt}],
                "max_completion_tokens": 4096,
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

        let mut job_body = match self.backend_type {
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
        // OpenAI and Mistral both persist caller-supplied batch metadata and
        // return it from their batch-listing endpoints.
        if let Some(metadata) = metadata {
            job_body["metadata"] = (*metadata).clone();
        }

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
            _ => BatchStatus::Pending,
        })
    }

    async fn list_batches(&self) -> Result<Vec<super::ProviderBatch>, LlmError> {
        // A custom backend is only guaranteed to implement the Chat
        // Completions endpoint. Its base URL may be an OpenAI-compatible
        // gateway shared by multiple applications, so /v1/batches (if it
        // exists) is not a Clairity-owned inventory. Listing it here makes a
        // fresh Clairity instance report unrelated provider jobs as orphaned
        // or open batches. Batch support is deliberately limited to the
        // providers whose batch API contract Clairity implements.
        if !matches!(self.backend_type, BackendType::OpenAI | BackendType::Mistral) {
            return Err(LlmError::UnsupportedBackend(format!(
                "{:?} does not support batch listing",
                self.backend_type
            )));
        }

        let mut batches = Vec::new();
        let mut after: Option<String> = None;
        let mut mistral_page = 0usize;
        // Mistral uses page-number pagination rather than a continuation
        // cursor. Detect an ignored/stuck page parameter before looping forever.
        let mut seen_mistral_pages: std::collections::HashSet<Vec<String>> =
            std::collections::HashSet::new();
        loop {
            let mut url = reqwest::Url::parse(&self.batch_jobs_url())
                .map_err(|e| LlmError::api(e.to_string()))?;
            if self.backend_type == BackendType::Mistral {
                url.query_pairs_mut().append_pair("page", &mistral_page.to_string()).append_pair("page_size", "100").append_pair("order_by", "-created");
            } else {
                url.query_pairs_mut().append_pair("limit", "100");
                if let Some(cursor) = &after {
                    url.query_pairs_mut().append_pair("after", cursor);
                }
            }
            let response = tokio::time::timeout(
                self.timeout,
                self.client.get(url).header("Authorization", format!("Bearer {}", self.api_key)).send(),
            ).await.map_err(|_| LlmError::timeout(self.timeout.as_secs()))?
              .map_err(|e| LlmError::api(e.to_string()))?;
            let status = response.status();
            let body = response.text().await.map_err(|e| LlmError::api(e.to_string()))?;
            if !status.is_success() {
                return Err(LlmError::api(format!("{:?} batch listing returned HTTP {}: {}", self.backend_type, status, body)));
            }
            let parsed: serde_json::Value = serde_json::from_str(&body).map_err(|e| LlmError::parse(e.to_string()))?;
            let data = parsed.get("data").and_then(|v| v.as_array())
                .ok_or_else(|| LlmError::parse("Batch listing response has no data array"))?;
            let count = data.len();
            let mut page_ids = Vec::with_capacity(count);
            for item in data {
                let id = item.get("id").and_then(|v| v.as_str()).unwrap_or_default();
                if id.is_empty() { continue; }
                page_ids.push(id.to_string());
                let created_at = item.get("created_at").and_then(|v| v.as_i64());
                let total_requests = item.get("request_counts").and_then(|v| v.get("total")).and_then(|v| v.as_u64()).map(|n| n as usize)
                    .or_else(|| item.get("total_requests").and_then(|v| v.as_u64()).map(|n| n as usize));
                batches.push(super::ProviderBatch {
                    id: id.to_string(),
                    status: item.get("status").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                    created_at,
                    model: item.get("model").and_then(|v| v.as_str()).map(str::to_string),
                    metadata: item.get("metadata").cloned(),
                    request_counts: item.get("request_counts").cloned(),
                    total_requests,
                });
            }
            if self.backend_type == BackendType::Mistral {
                if count < 100 { break; }
                if page_ids.is_empty() || !seen_mistral_pages.insert(page_ids) {
                    return Err(LlmError::parse(format!(
                        "Mistral batch listing page {} did not advance",
                        mistral_page
                    )));
                }
                mistral_page = mistral_page.checked_add(1).ok_or_else(|| {
                    LlmError::parse("Mistral batch listing page counter overflowed")
                })?;
                continue;
            }
            let has_more = parsed.get("has_more").and_then(|v| v.as_bool()).unwrap_or(false);
            if !has_more {
                break;
            }
            if count == 0 {
                return Err(LlmError::parse("OpenAI batch listing reported has_more with an empty page"));
            }
            let next_cursor = parsed.get("last_id").and_then(|v| v.as_str())
                .filter(|cursor| !cursor.is_empty())
                .ok_or_else(|| LlmError::parse("OpenAI batch listing reported has_more without last_id"))?;
            if after.as_deref() == Some(next_cursor) {
                return Err(LlmError::parse("OpenAI batch listing cursor did not advance"));
            }
            after = Some(next_cursor.to_string());
        }
        Ok(batches)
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

    #[tokio::test]
    async fn openai_batch_http_contract_lists_polls_and_maps_results() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let responses = [
                ("/v1/batches?limit=100", serde_json::json!({
                    "data": [{"id":"batch-1","status":"in_progress","metadata":{"clairity_job_key":"job-1"},"request_counts":{"total":1}}],
                    "has_more": false
                }).to_string()),
                ("/v1/batches/batch-1", serde_json::json!({
                    "status":"completed","output_file_id":"file-1"
                }).to_string()),
                ("/v1/batches/batch-1", serde_json::json!({
                    "status":"completed","output_file_id":"file-1"
                }).to_string()),
                ("/v1/files/file-1/content", serde_json::json!({
                    "custom_id":"job-1","response":{"body":{"choices":[{"message":{"content":"indexed text"}}],"usage":{"prompt_tokens":8,"completion_tokens":3}}}
                }).to_string()),
            ];
            for (path, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let n = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..n]);
                assert!(request.starts_with(&format!("GET {} ", path)), "unexpected request: {}", request);
                let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let backend = OpenAiBackend::with_base_url(
            BackendType::OpenAI, "test".into(), "model".into(), 5,
            format!("http://{}/v1/chat/completions", address),
        );
        let batches = backend.list_batches().await.unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].metadata.as_ref().unwrap()["clairity_job_key"], "job-1");
        assert!(matches!(backend.poll_batch("batch-1").await.unwrap(), BatchStatus::Completed));
        let results = backend.fetch_batch_results("batch-1").await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].custom_id, "job-1");
        assert_eq!(results[0].response.as_deref().unwrap(), "indexed text");
        assert_eq!(results[0].usage.as_ref().unwrap().prompt_tokens, 8);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn mistral_batch_http_contract_uses_mistral_paths_and_metadata() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut list, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = list.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..n]);
            assert!(request.starts_with("GET /v1/batch/jobs?page=0&page_size=100&order_by=-created HTTP/1.1"));
            let body = r#"{"data":[{"id":"mistral-batch","status":"RUNNING","metadata":{"clairity_job_key":"job-mistral"},"total_requests":1}]}"#;
            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            list.write_all(response.as_bytes()).await.unwrap();

            let (mut poll, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = poll.read(&mut request).await.unwrap();
            assert!(String::from_utf8_lossy(&request[..n]).starts_with("GET /v1/batch/jobs/mistral-batch HTTP/1.1"));
            let body = r#"{"status":"RUNNING"}"#;
            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            poll.write_all(response.as_bytes()).await.unwrap();
        });
        let backend = OpenAiBackend::with_base_url(
            BackendType::Mistral, "test".into(), "model".into(), 5,
            format!("http://{}/v1/chat/completions", address),
        );
        let batches = backend.list_batches().await.unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].metadata.as_ref().unwrap()["clairity_job_key"], "job-mistral");
        assert!(matches!(backend.poll_batch("mistral-batch").await.unwrap(), BatchStatus::Pending));
        server.await.unwrap();
    }

    #[test]
    fn mistral_batch_page_progress_rejects_repeated_full_pages() {
        let mut seen = std::collections::HashSet::new();
        let first = (0..100).map(|i| format!("batch-{i}")).collect::<Vec<_>>();
        assert!(seen.insert(first.clone()));
        assert!(!seen.insert(first));
        let next = (100..200).map(|i| format!("batch-{i}")).collect::<Vec<_>>();
        assert!(seen.insert(next));
    }

    #[test]
    fn only_openai_advertises_stored_completion_lookup() {
        let openai = OpenAiBackend::new("test".into(), "model".into(), 5);
        let mistral = OpenAiBackend::with_base_url(
            BackendType::Mistral,
            "test".into(),
            "model".into(),
            5,
            "https://api.mistral.ai/v1/chat/completions".into(),
        );
        assert_eq!(
            openai.sync_request_capabilities(),
            super::super::SyncRequestCapabilities {
                lookup_by_request_id: true,
                lookup_by_metadata: true,
                ..Default::default()
            }
        );
        assert_eq!(
            mistral.sync_request_capabilities(),
            super::super::SyncRequestCapabilities::default()
        );
    }

    #[tokio::test]
    async fn mistral_lookup_is_explicitly_unsupported() {
        let backend = OpenAiBackend::with_base_url(
            BackendType::Mistral,
            "test".into(),
            "model".into(),
            5,
            "https://api.mistral.ai/v1/chat/completions".into(),
        );
        let result = backend.lookup_sync_request(super::super::SyncRequestLookupQuery {
            provider_request_id: Some("provider-id"),
            clairity_job_id: None,
            idempotency_key: None,
        }).await;
        assert!(matches!(result, Err(LlmError::UnsupportedBackend(_))));
    }

    #[tokio::test]
    async fn openai_lookup_does_not_claim_idempotency_key_support() {
        let backend = OpenAiBackend::new("test".into(), "model".into(), 5);
        let result = backend.lookup_sync_request(super::super::SyncRequestLookupQuery {
            provider_request_id: None,
            clairity_job_id: None,
            idempotency_key: Some("clairity-key"),
        }).await;
        assert!(matches!(result, Err(LlmError::UnsupportedBackend(_))));
    }

    #[test]
    fn openai_stored_completion_flag_is_not_sent_to_mistral() {
        let openai = OpenAiRequest {
            model: "model".into(),
            messages: vec![],
            max_completion_tokens: 4096,
            prompt_cache_key: None,
            store: Some(true),
            metadata: Some(serde_json::json!({"clairity_job_id": "llm-test"})),
        };
        let openai_json = serde_json::to_value(&openai).unwrap();
        assert_eq!(openai_json.get("store"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(
            openai_json.get("metadata"),
            Some(&serde_json::json!({"clairity_job_id": "llm-test"}))
        );
        let mistral = OpenAiRequest {
            store: None,
            metadata: None,
            ..openai
        };
        let mistral_json = serde_json::to_value(mistral).unwrap();
        assert_eq!(mistral_json.get("store"), None);
        assert_eq!(mistral_json.get("metadata"), None);
    }

    #[tokio::test]
    async fn openai_lookup_retrieves_stored_completion_and_usage() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 2048];
            let n = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..n]);
            assert!(request.starts_with(
                "GET /v1/chat/completions/chatcmpl_test HTTP/1.1"
            ));
            let body = serde_json::json!({
                "id": "chatcmpl_test",
                "choices": [{"message": {"content": "recovered answer"}}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 7}
            }).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(), body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let backend = OpenAiBackend::with_base_url(
            BackendType::OpenAI,
            "test".into(),
            "model".into(),
            5,
            format!("http://{}/v1/chat/completions", address),
        );
        let result = backend.lookup_sync_request(super::super::SyncRequestLookupQuery {
            provider_request_id: Some("chatcmpl_test"),
            clairity_job_id: None,
            idempotency_key: None,
        }).await.unwrap();
        match result {
            super::super::SyncRequestLookup::Completed(result) => {
                assert_eq!(result.text, "recovered answer");
                assert_eq!(result.provider_request_id.as_deref(), Some("chatcmpl_test"));
                assert_eq!(result.usage.unwrap().prompt_tokens, 12);
            }
            _ => panic!("expected completed stored completion"),
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn openai_lookup_treats_not_found_as_unknown_not_not_accepted() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            let body = "{}";
            let response = format!(
                "HTTP/1.1 404 Not Found\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(), body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let backend = OpenAiBackend::with_base_url(
            BackendType::OpenAI,
            "test".into(),
            "model".into(),
            5,
            format!("http://{}/v1/chat/completions", address),
        );
        let result = backend.lookup_sync_request(super::super::SyncRequestLookupQuery {
            provider_request_id: Some("missing"),
            clairity_job_id: None,
            idempotency_key: None,
        }).await.unwrap();
        assert!(matches!(result, super::super::SyncRequestLookup::Unknown));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn openai_metadata_lookup_recovers_unique_stored_completion() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let n = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..n]);
            assert!(request.starts_with("GET /v1/chat/completions?"));
            assert!(request.contains("metadata%5Bclairity_job_id%5D=llm-job-123"));
            assert!(request.contains("model=model"));
            let body = serde_json::json!({
                "data": [{
                    "id": "chatcmpl_recovered",
                    "metadata": {"clairity_job_id": "llm-job-123"},
                    "choices": [{"message": {"content": "metadata recovered answer"}}],
                    "usage": {"prompt_tokens": 20, "completion_tokens": 9}
                }],
                "has_more": false
            }).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(), body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let backend = OpenAiBackend::with_base_url(
            BackendType::OpenAI,
            "test".into(),
            "model".into(),
            5,
            format!("http://{}/v1/chat/completions", address),
        );
        let result = backend.lookup_sync_request(super::super::SyncRequestLookupQuery {
            provider_request_id: None,
            clairity_job_id: Some("llm-job-123"),
            idempotency_key: None,
        }).await.unwrap();
        match result {
            super::super::SyncRequestLookup::Completed(result) => {
                assert_eq!(result.text, "metadata recovered answer");
                assert_eq!(result.provider_request_id.as_deref(), Some("chatcmpl_recovered"));
                assert_eq!(result.usage.unwrap().prompt_tokens, 20);
            }
            _ => panic!("expected unique metadata-matched completion"),
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn openai_metadata_lookup_keeps_multiple_matches_unknown() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let completion = |id: &str| serde_json::json!({
                "id": id,
                "metadata": {"clairity_job_id": "llm-job-duplicate"},
                "choices": [{"message": {"content": "not safe to select"}}]
            });
            let body = serde_json::json!({
                "data": [
                    completion("chatcmpl_first"),
                    completion("chatcmpl_second")
                ],
                "has_more": false
            }).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(), body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let backend = OpenAiBackend::with_base_url(
            BackendType::OpenAI,
            "test".into(),
            "model".into(),
            5,
            format!("http://{}/v1/chat/completions", address),
        );
        let result = backend.lookup_sync_request(super::super::SyncRequestLookupQuery {
            provider_request_id: None,
            clairity_job_id: Some("llm-job-duplicate"),
            idempotency_key: None,
        }).await.unwrap();
        assert!(matches!(result, super::super::SyncRequestLookup::Unknown));
        server.await.unwrap();
    }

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
        assert_eq!(mistral_prompt_cache_key(BackendType::OpenAI, Some(42)), None);
    }
}
