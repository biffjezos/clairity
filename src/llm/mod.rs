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
    /// User-supplied OpenAI Chat Completions-compatible endpoint.
    Custom,
}

impl FromStr for BackendType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "openai" => Ok(Self::OpenAI),
            "anthropic" => Ok(Self::Anthropic),
            "mistral" => Ok(Self::Mistral),
            "custom" => Ok(Self::Custom),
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
            BackendType::Custom => "custom",
        }
    }
}

/// One document's prompt, submitted as part of a batch (see
/// `LlmBackend::submit_batch`). `custom_id` is chosen by the caller (the
/// crawler uses the page's canonical URL) and echoed back on the matching
/// `BatchResult`, since a batch job's results aren't guaranteed to come
/// back in submission order.
pub struct BatchRequest {
    pub custom_id: String,
    pub prompt: String,
    /// See `LlmBackend::analyze`'s `cache_boundary` parameter - `None`
    /// means send `prompt` uncached, same as before this existed.
    pub cache_boundary: Option<usize>,
}

/// Where a submitted batch job currently stands - see
/// `LlmBackend::poll_batch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchStatus {
    /// Still processing - not ready to fetch results yet.
    Pending,
    /// Finished - `LlmBackend::fetch_batch_results` can be called now.
    Completed,
    /// The job itself failed (not to be confused with an individual
    /// request within it failing - that's represented per-`BatchResult`
    /// instead, so one bad document doesn't take down the whole batch).
    Failed(String),
}

/// A provider-side batch visible through its account-level listing API.
/// Metadata is optional because Anthropic's listing endpoint does not expose
/// caller metadata or request custom IDs (those are available only in the
/// results for completed batches).
#[derive(Debug, Clone, Deserialize)]
pub struct ProviderBatch {
    pub id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub request_counts: Option<serde_json::Value>,
    #[serde(default)]
    pub total_requests: Option<usize>,
}

/// One request's outcome from a completed batch job - see
/// `LlmBackend::fetch_batch_results`. `response` is `Err` for a request
/// that itself failed (bad content, provider-side error on that one item)
/// without the whole batch job failing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchResult {
    pub custom_id: String,
    pub response: Result<String, String>,
    /// `None` when `response` is `Err`, or when the provider's batch result
    /// line didn't include usage (shouldn't normally happen, but parsed
    /// defensively - see each backend's `fetch_batch_results`).
    pub usage: Option<TokenUsage>,
}

/// Token counts a backend reported for one `analyze` call (or one
/// `BatchResult`) - accumulated into `admin::RequestStats` so actual LLM
/// spend (and prompt-caching's effect on it) is visible on `/admin`, not
/// just inferred. Every backend reports `prompt_tokens`/`completion_tokens`
/// in some form; `cached_tokens` is 0 unless `Settings.
/// llm_prompt_caching_enabled` is on and this particular call was a cache
/// hit.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
}

/// What `LlmBackend::analyze` returns on success - the raw response text
/// plus whatever token-usage numbers the provider reported alongside it.
pub struct AnalyzeResult {
    pub text: String,
    pub usage: Option<TokenUsage>,
    /// Provider completion/message identifier, when the provider returns one.
    /// This is not assumed to be retrievable unless the backend advertises it.
    pub provider_request_id: Option<String>,
}

/// Provider guarantees available for recovering an interrupted synchronous request.
///
/// These are deliberately independent: a provider may accept an idempotency key
/// without offering a lookup endpoint, or offer lookup only when its request ID
/// was received and durably recorded. A false value means Clairity must not
/// assume that capability exists for this backend/model/API configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncRequestCapabilities {
    /// The provider contract guarantees that repeating a request with the same
    /// key will not create a second billable operation.
    pub idempotency_key: bool,
    /// The provider can retrieve the final outcome using a provider request ID.
    pub lookup_by_request_id: bool,
    /// The provider can retrieve the outcome using caller-supplied metadata.
    pub lookup_by_metadata: bool,
    /// The provider can retrieve the outcome using the caller's idempotency key.
    pub lookup_by_idempotency_key: bool,
}

/// Query used to reconcile a synchronous request after an interrupted dispatch.
///
/// At least one identifier must be supplied. A backend must reject queries for
/// identifiers or lookup modes it does not explicitly support.
#[derive(Debug, Clone, Copy, Default)]
pub struct SyncRequestLookupQuery<'a> {
    pub provider_request_id: Option<&'a str>,
    /// Durable Clairity job ID embedded in provider-visible request metadata.
    pub clairity_job_id: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
}

/// Provider's authoritative knowledge of an interrupted synchronous request.
///
/// NotAccepted may be returned only when the provider can establish that the
/// request was not accepted. Unknown is not permission to retry: it means the
/// outcome cannot currently be established. Pending means accepted but not
/// complete. Completed carries the original response and usage.
pub enum SyncRequestLookup {
    Completed(AnalyzeResult),
    NotAccepted,
    Pending,
    Unknown,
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
    /// * `cache_boundary` - Byte offset in `prompt` (see
    ///   `prompt::PromptBuilder::cache_boundary`) marking the end of the
    ///   static, cacheable prefix, when `Settings.llm_prompt_caching_enabled`
    ///   is on. `None` sends `prompt` uncached. What a backend does with
    ///   this varies: Anthropic marks that exact prefix with `cache_control`,
    ///   Mistral just checks whether it's `Some` and sends a fixed
    ///   `prompt_cache_key` instead (its caching is prefix-matched on its
    ///   end, not block-marked), and OpenAI ignores it entirely (its
    ///   caching is fully automatic, no opt-in at all).
    ///
    /// # Returns
    /// The raw LLM response (JSON or TOML string) plus token usage, if the
    /// provider reported it.
    async fn analyze(
        &self,
        prompt: &str,
        document: &Document,
        config: &AnalysisConfig,
        cache_boundary: Option<usize>,
    ) -> Result<AnalyzeResult, LlmError>;

    /// Analyze while attaching provider-visible correlation metadata when supported.
    /// The default preserves existing backend behavior.
    async fn analyze_with_metadata(
        &self,
        prompt: &str,
        document: &Document,
        config: &AnalysisConfig,
        cache_boundary: Option<usize>,
        metadata: Option<&serde_json::Value>,
    ) -> Result<AnalyzeResult, LlmError> {
        let _ = metadata;
        self.analyze(prompt, document, config, cache_boundary).await
    }

    /// Report only synchronous-request recovery guarantees verified for this
    /// provider integration. The conservative default advertises no support.
    fn sync_request_capabilities(&self) -> SyncRequestCapabilities {
        SyncRequestCapabilities::default()
    }

    /// Look up a previously dispatched synchronous request. Backends must
    /// return NotAccepted only with authoritative provider evidence; an
    /// unsupported lookup must return UnsupportedBackend, and inconclusive
    /// results must be Unknown rather than treated as safe to retry.
    async fn lookup_sync_request(
        &self,
        query: SyncRequestLookupQuery<'_>,
    ) -> Result<SyncRequestLookup, LlmError> {
        let _ = query;
        Err(LlmError::UnsupportedBackend(format!(
            "{:?} does not support synchronous request lookup",
            self.backend_type()
        )))
    }

    /// Get the backend type.
    fn backend_type(&self) -> BackendType;

    /// Get the model name.
    fn model(&self) -> &str;

    /// Submit a batch of prompts for asynchronous processing (see
    /// `Settings.batch_processing_enabled`). Returns a provider-assigned
    /// batch job ID to pass to `poll_batch`/`fetch_batch_results`. Default:
    /// unsupported - only backends that override this actually support
    /// batching (currently Anthropic and the OpenAI-compatible backend,
    /// which covers Mistral).
    async fn submit_batch(&self, requests: &[BatchRequest]) -> Result<String, LlmError> {
        let _ = requests;
        Err(LlmError::UnsupportedBackend(format!(
            "{:?} does not support batch processing",
            self.backend_type()
        )))
    }

    /// Submit a batch with provider-visible correlation metadata when supported.
    /// Backends without metadata support retain the conservative default.
    async fn submit_batch_with_metadata(
        &self,
        requests: &[BatchRequest],
        metadata: &serde_json::Value,
    ) -> Result<String, LlmError> {
        let _ = metadata;
        self.submit_batch(requests).await
    }

    /// Check a submitted batch job's status.
    async fn poll_batch(&self, batch_id: &str) -> Result<BatchStatus, LlmError> {
        let _ = batch_id;
        Err(LlmError::UnsupportedBackend(format!(
            "{:?} does not support batch processing",
            self.backend_type()
        )))
    }

    /// List provider-side batches for conservative recovery of submissions
    /// whose provider ID was not persisted before a process restart.
    async fn list_batches(&self) -> Result<Vec<ProviderBatch>, LlmError> {
        Err(LlmError::UnsupportedBackend(format!(
            "{:?} does not support batch listing",
            self.backend_type()
        )))
    }

    /// Fetch results for a batch job `poll_batch` already reported
    /// `Completed` for. One `BatchResult` per request originally submitted
    /// via `submit_batch`, matched back by `custom_id` - not necessarily in
    /// submission order.
    async fn fetch_batch_results(&self, batch_id: &str) -> Result<Vec<BatchResult>, LlmError> {
        let _ = batch_id;
        Err(LlmError::UnsupportedBackend(format!(
            "{:?} does not support batch processing",
            self.backend_type()
        )))
    }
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
        BackendType::Custom => {
            let origin = std::env::var("LLM_BACKEND_BASE_URL").map_err(|_| {
                LlmError::backend("LLM_BACKEND_BASE_URL is required when LLM_BACKEND=custom")
            })?;
            let origin = origin.trim().trim_end_matches('/');
            let parsed = reqwest::Url::parse(origin).map_err(|e| {
                LlmError::backend(format!("Invalid LLM_BACKEND_BASE_URL: {}", e))
            })?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.host_str().is_none()
                || parsed.path() != "/"
                || parsed.query().is_some()
                || parsed.fragment().is_some()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(LlmError::backend(
                    "LLM_BACKEND_BASE_URL must be an HTTP(S) origin only (for example https://llm.example.com), without a path, query, or fragment"
                ));
            }
            let endpoint = format!("{}/v1/chat/completions", origin);
            let backend = openai::OpenAiBackend::with_base_url(
                BackendType::Custom,
                config.api_key.clone(),
                config.model.clone(),
                config.timeout,
                endpoint,
            );
            Ok(Box::new(backend))
        }
    }
}


#[cfg(test)]
mod custom_backend_tests {
    use super::*;

    #[test]
    fn parses_custom_backend_name_case_insensitively() {
        assert_eq!("custom".parse::<BackendType>(), Ok(BackendType::Custom));
        assert_eq!("CUSTOM".parse::<BackendType>(), Ok(BackendType::Custom));
    }

    #[test]
    fn custom_backend_serializes_as_lowercase() {
        assert_eq!(
            serde_json::to_string(&BackendType::Custom).unwrap(),
            "\"custom\""
        );
    }
}
