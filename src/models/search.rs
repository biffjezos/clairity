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

/// Query parameters accepted by `GET /pages`.
#[derive(Debug, Clone, Deserialize)]
pub struct PagesQuery {
    /// Maximum number of pages to return (clamped to [1, 100], default 20).
    #[serde(default)]
    pub limit: Option<i64>,
    /// Number of pages to skip, for pagination (default 0).
    #[serde(default)]
    pub offset: Option<u64>,
}

/// A single entry in the `GET /pages` overview.
#[derive(Debug, Clone, Serialize)]
pub struct PageOverview {
    pub url: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub r#type: Option<String>,
    pub topic: Option<String>,
    pub status: String,
    pub fetched_at: chrono::DateTime<chrono::Utc>,
}

/// Response body for `GET /pages`.
#[derive(Debug, Clone, Serialize)]
pub struct PagesResponse {
    pub status: String,
    pub count: usize,
    pub pages: Vec<PageOverview>,
}

/// Query parameters accepted by `DELETE /pages`.
#[derive(Debug, Clone, Deserialize)]
pub struct DeletePageQuery {
    /// The exact URL of the page to remove from the index.
    pub url: String,
}
