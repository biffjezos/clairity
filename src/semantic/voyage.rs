//! Voyage AI embeddings client. Converts text into a vector for semantic
//! search - a separate, much cheaper/faster call than an LLM analysis call.
//! This never touches Claude/OpenAI; it doesn't summarize or judge
//! anything, it just produces a list of numbers representing meaning.

use serde::{Deserialize, Serialize};

/// Whether text is being embedded to be stored (a document) or to search
/// with (a query) - Voyage tunes the embedding differently for each, so
/// the two need to be told apart even though the API call shape is the same.
#[derive(Debug, Clone, Copy)]
pub enum InputType {
    Document,
    Query,
}

impl InputType {
    fn as_str(self) -> &'static str {
        match self {
            InputType::Document => "document",
            InputType::Query => "query",
        }
    }
}

#[derive(Debug, Serialize)]
struct EmbedRequest<'a> {
    input: Vec<&'a str>,
    model: &'a str,
    input_type: &'a str,
}

#[derive(Debug, Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedData>,
}

#[derive(Debug, Deserialize)]
struct EmbedData {
    embedding: Vec<f32>,
}

/// Client for Voyage AI's embeddings API. Can use a different model for
/// indexing (`embed_model`) than for search (`query_model`) - e.g. a
/// higher-quality model for the one-time indexing cost, a cheaper/faster
/// one for the per-search query cost - as long as both are in the same
/// embedding-space family, since a search compares one against the other
/// directly. Using the same model for both (the common case) is just the
/// degenerate case of this.
#[derive(Clone)]
pub struct VoyageClient {
    client: reqwest::Client,
    api_key: String,
    embed_model: String,
    query_model: String,
}

impl VoyageClient {
    pub fn new(api_key: String, embed_model: String, query_model: String) -> Self {
        Self {
            // A bare `Client::new()` has no timeout at all - a hung Voyage
            // request would otherwise block whatever called `embed`
            // (indexing a crawled page, or a live search request) forever.
            // 30s comfortably covers a real embedding call (a single short
            // text, nowhere near an LLM analysis call's latency) while
            // still failing a truly stuck connection in bounded time.
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("VoyageClient: static timeout-only client configuration is always valid"),
            api_key,
            embed_model,
            query_model,
        }
    }

    /// Embed a single piece of text, returning its vector. Which model is
    /// used depends on `input_type`: `Document` uses `embed_model`,
    /// `Query` uses `query_model`.
    pub async fn embed(&self, text: &str, input_type: InputType) -> Result<Vec<f32>, String> {
        let model = match input_type {
            InputType::Document => &self.embed_model,
            InputType::Query => &self.query_model,
        };
        let request = EmbedRequest {
            input: vec![text],
            model,
            input_type: input_type.as_str(),
        };

        let response = self
            .client
            .post("https://api.voyageai.com/v1/embeddings")
            .bearer_auth(&self.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| format!("Voyage request failed: {}", e))?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(format!("Voyage HTTP {}: {}", status, body));
        }

        let mut parsed: EmbedResponse = response
            .json()
            .await
            .map_err(|e| format!("Failed to parse Voyage response: {}", e))?;

        parsed
            .data
            .pop()
            .map(|d| d.embedding)
            .ok_or_else(|| "Voyage response had no embedding data".to_string())
    }
}
