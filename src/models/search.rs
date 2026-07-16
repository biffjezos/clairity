//! Search response models for the `/search` endpoint.

use serde::{Deserialize, Serialize};

/// Query parameters accepted by `GET /search`.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchQuery {
    /// The search text, e.g. `?q=how+do+I+avoid+X`.
    pub q: String,
    /// Maximum number of results to return (clamped to [1, 50], default 10).
    #[serde(default)]
    pub limit: Option<i64>,
}

/// A single search result: enough to render a card with type/topic badges.
#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub url: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub r#type: Option<String>,
    pub topic: Option<String>,
}

/// Response body for `GET /search`.
#[derive(Debug, Clone, Serialize)]
pub struct SearchResponse {
    pub status: String,
    pub query: String,
    pub count: usize,
    pub results: Vec<SearchResult>,
}
