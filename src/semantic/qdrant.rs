//! Qdrant REST client: stores and searches one vector per indexed page for
//! semantic search. Plain REST calls (no official SDK dependency), matching
//! the project's existing pattern for LLM backends
//! (`src/llm/anthropic.rs`, `src/llm/openai.rs`).

use serde::{Deserialize, Serialize};

/// Deterministic point ID for a URL, so re-indexing the same URL always
/// overwrites the same Qdrant point instead of creating a duplicate.
/// FNV-1a: simple, stable across runs and Rust versions, no extra
/// dependency (unlike deriving a UUID, which would need one).
fn point_id(url: &str) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET;
    for byte in url.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[derive(Debug, Serialize)]
struct VectorParams {
    size: usize,
    distance: &'static str,
}

#[derive(Debug, Serialize)]
struct CreateCollectionRequest {
    vectors: VectorParams,
}

#[derive(Debug, Serialize)]
struct Point<'a> {
    id: u64,
    vector: Vec<f32>,
    payload: PointPayload<'a>,
}

#[derive(Debug, Serialize)]
struct PointPayload<'a> {
    url: &'a str,
}

#[derive(Debug, Serialize)]
struct UpsertPointsRequest<'a> {
    points: Vec<Point<'a>>,
}

#[derive(Debug, Serialize)]
struct DeletePointsRequest {
    points: Vec<u64>,
}

/// Request body for the modern Query API (`/points/query`), which
/// replaces the older `/points/search` (still documented, but returns an
/// empty body on at least some Qdrant Cloud clusters - the field is named
/// `query`, not `vector`, unlike the old endpoint).
#[derive(Debug, Serialize)]
struct QueryRequest {
    query: Vec<f32>,
    limit: u64,
    with_payload: bool,
}

/// The Query API nests results one level deeper than the old `/points/search`
/// did: `{"result": {"points": [...]}}`, not `{"result": [...]}` - matches
/// Qdrant's own client SDKs doing `query_points(...).points`.
#[derive(Debug, Deserialize)]
struct QueryResponse {
    result: QueryResult,
}

#[derive(Debug, Deserialize)]
struct QueryResult {
    points: Vec<ScoredPoint>,
}

#[derive(Debug, Deserialize)]
struct ScoredPoint {
    score: f32,
    /// Defensive: `Option` (with a default for a fully-missing key) rather
    /// than a required field, in case Qdrant ever returns `null` or omits
    /// this for a given point - a single such point would otherwise fail
    /// deserialization for the *entire* response, silently losing every
    /// other result in the batch along with it.
    #[serde(default)]
    payload: Option<ScoredPointPayload>,
}

#[derive(Debug, Deserialize)]
struct ScoredPointPayload {
    url: Option<String>,
}

/// Request body for the point-retrieval API (`POST /points`) - fetches
/// specific points by ID, unlike `/points/query`'s nearest-neighbor search.
#[derive(Debug, Serialize)]
struct RetrievePointsRequest {
    ids: Vec<u64>,
    with_vector: bool,
    with_payload: bool,
}

/// Unlike the Query API's `{"result": {"points": [...]}}`, point retrieval
/// returns a flat `{"result": [...]}`.
#[derive(Debug, Deserialize)]
struct RetrieveResponse {
    result: Vec<RetrievedPoint>,
}

#[derive(Debug, Deserialize)]
struct RetrievedPoint {
    #[serde(default)]
    vector: Option<Vec<f32>>,
    #[serde(default)]
    payload: Option<ScoredPointPayload>,
}

/// Client for a single Qdrant collection holding one vector per indexed
/// page (a title+summary+claims embedding - see `pipeline::embed_and_index`),
/// compared by cosine similarity.
#[derive(Clone)]
pub struct QdrantStore {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    collection: String,
    vector_size: usize,
}

impl QdrantStore {
    pub fn new(base_url: String, api_key: String, collection: String, vector_size: usize) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            collection,
            vector_size,
        }
    }

    fn collection_url(&self) -> String {
        format!("{}/collections/{}", self.base_url, self.collection)
    }

    /// Create the collection if it doesn't already exist. Checks first via
    /// a plain `GET` on the collection - a per-collection read, which an
    /// API key scoped to just this collection can do - and only calls the
    /// create endpoint if that says it's missing. Creating a collection is
    /// a cluster-management operation in Qdrant's permission model
    /// (requires "global" access on Qdrant Cloud); routine startup on an
    /// already-existing collection shouldn't need that broader scope just
    /// because the naive approach (always try to create, treat a 409 as
    /// success) happens to also work for an unscoped key.
    pub async fn ensure_collection(&self) -> Result<(), String> {
        let get_response = self
            .client
            .get(self.collection_url())
            .header("api-key", &self.api_key)
            .send()
            .await
            .map_err(|e| format!("Qdrant get-collection request failed: {}", e))?;
        if get_response.status().is_success() {
            return Ok(());
        }

        let request = CreateCollectionRequest {
            vectors: VectorParams {
                size: self.vector_size,
                distance: "Cosine",
            },
        };
        let response = self
            .client
            .put(self.collection_url())
            .header("api-key", &self.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| format!("Qdrant create-collection request failed: {}", e))?;

        let status = response.status();
        if status.is_success() || status == reqwest::StatusCode::CONFLICT {
            return Ok(());
        }
        let body = response.text().await.unwrap_or_default();
        Err(format!("Qdrant create-collection HTTP {}: {}", status, body))
    }

    /// Insert or overwrite a page's vector, keyed by URL.
    pub async fn upsert_point(&self, url: &str, vector: Vec<f32>) -> Result<(), String> {
        let request = UpsertPointsRequest {
            points: vec![Point {
                id: point_id(url),
                vector,
                payload: PointPayload { url },
            }],
        };
        let response = self
            .client
            .put(format!("{}/points?wait=true", self.collection_url()))
            .header("api-key", &self.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| format!("Qdrant upsert request failed: {}", e))?;

        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        Err(format!("Qdrant upsert HTTP {}: {}", status, body))
    }

    /// Remove a page's vector by URL. A no-op (not an error) if it was
    /// never indexed.
    pub async fn delete_point(&self, url: &str) -> Result<(), String> {
        let request = DeletePointsRequest {
            points: vec![point_id(url)],
        };
        let response = self
            .client
            .post(format!("{}/points/delete?wait=true", self.collection_url()))
            .header("api-key", &self.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| format!("Qdrant delete request failed: {}", e))?;

        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        Err(format!("Qdrant delete HTTP {}: {}", status, body))
    }

    /// Remove several pages' vectors by URL in one request. Used by the
    /// corpus-sanitize bulk-delete actions to keep Qdrant in sync with
    /// MongoDB without one round trip per deleted page. A no-op if `urls`
    /// is empty or none of them were ever indexed.
    pub async fn delete_points(&self, urls: &[String]) -> Result<(), String> {
        if urls.is_empty() {
            return Ok(());
        }
        let request = DeletePointsRequest {
            points: urls.iter().map(|url| point_id(url)).collect(),
        };
        let response = self
            .client
            .post(format!("{}/points/delete?wait=true", self.collection_url()))
            .header("api-key", &self.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| format!("Qdrant batch delete request failed: {}", e))?;

        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        Err(format!("Qdrant batch delete HTTP {}: {}", status, body))
    }

    /// Delete every point in the collection, wiping every vector - used by
    /// the admin "wipe index" action to keep Qdrant in sync with MongoDB.
    /// Deliberately NOT delete-then-recreate-the-collection: that's a
    /// cluster-management operation requiring "global" API key access on
    /// Qdrant Cloud (same reasoning as `ensure_collection`'s doc comment),
    /// which a collection-scoped key can't do - seen in production as a 403
    /// "Global access is required". Deleting by an empty filter (Qdrant
    /// treats a filter with no conditions as matching every point) is a
    /// per-collection points operation instead, so a collection-scoped key
    /// can do it, and the collection itself never needs recreating.
    pub async fn delete_all(&self) -> Result<(), String> {
        let response = self
            .client
            .post(format!("{}/points/delete?wait=true", self.collection_url()))
            .header("api-key", &self.api_key)
            .json(&serde_json::json!({ "filter": {} }))
            .send()
            .await
            .map_err(|e| format!("Qdrant delete-all-points request failed: {}", e))?;

        if response.status().is_success() {
            return Ok(());
        }
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        Err(format!("Qdrant delete-all-points HTTP {}: {}", status, body))
    }

    /// Nearest-neighbor search: returns `(url, similarity)` pairs, most
    /// similar first.
    pub async fn search(&self, vector: Vec<f32>, limit: u64) -> Result<Vec<(String, f32)>, String> {
        let request = QueryRequest {
            query: vector,
            limit,
            with_payload: true,
        };
        let response = self
            .client
            .post(format!("{}/points/query", self.collection_url()))
            .header("api-key", &self.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| format!("Qdrant search request failed: {}", e))?;

        let status = response.status();
        // Captured before `.text()` consumes the response - between these
        // and the raw body below, this is everything a manual `curl -i`
        // against the same endpoint would show, without needing one.
        let header = |name: reqwest::header::HeaderName| {
            response
                .headers()
                .get(&name)
                .map(|v| String::from_utf8_lossy(v.as_bytes()).to_string())
        };
        let content_length = header(reqwest::header::CONTENT_LENGTH);
        let content_type = header(reqwest::header::CONTENT_TYPE);
        let content_encoding = header(reqwest::header::CONTENT_ENCODING);

        // Read the body as text first (rather than `response.json()`
        // directly) so a parse failure can still report exactly what came
        // back - that's the difference between "something's wrong" and
        // knowing what to fix.
        let body = response
            .text()
            .await
            .map_err(|e| format!("Failed to read Qdrant search response body: {}", e))?;

        if !status.is_success() {
            return Err(format!("Qdrant search HTTP {}: {}", status, body));
        }

        let parsed: QueryResponse = serde_json::from_str(&body).map_err(|e| {
            format!(
                "Failed to parse Qdrant search response: {} - HTTP status: {} - content-length: {:?} - content-type: {:?} - content-encoding: {:?} - body: {:?}",
                e, status, content_length, content_type, content_encoding, body
            )
        })?;

        Ok(parsed
            .result
            .points
            .into_iter()
            .filter_map(|point| {
                let url = point.payload?.url?;
                Some((url, point.score))
            })
            .collect())
    }

    /// Batch-retrieve the stored vector for each of `urls` that has one -
    /// silently omits any URL never embedded (never an error on its own).
    /// Used by the near-duplicate corpus scan
    /// (`pipeline::find_near_duplicate_clusters`), which needs each
    /// already-indexed page's own vector to search its nearest neighbor
    /// against.
    pub async fn get_vectors(
        &self,
        urls: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<f32>>, String> {
        if urls.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let request = RetrievePointsRequest {
            ids: urls.iter().map(|url| point_id(url)).collect(),
            with_vector: true,
            with_payload: true,
        };
        let response = self
            .client
            .post(format!("{}/points", self.collection_url()))
            .header("api-key", &self.api_key)
            .json(&request)
            .send()
            .await
            .map_err(|e| format!("Qdrant retrieve request failed: {}", e))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| format!("Failed to read Qdrant retrieve response body: {}", e))?;
        if !status.is_success() {
            return Err(format!("Qdrant retrieve HTTP {}: {}", status, body));
        }

        let parsed: RetrieveResponse = serde_json::from_str(&body)
            .map_err(|e| format!("Failed to parse Qdrant retrieve response: {} - body: {:?}", e, body))?;

        Ok(parsed
            .result
            .into_iter()
            .filter_map(|point| {
                let url = point.payload?.url?;
                let vector = point.vector?;
                Some((url, vector))
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_id_is_deterministic() {
        assert_eq!(point_id("https://example.com/a"), point_id("https://example.com/a"));
    }

    #[test]
    fn point_id_differs_for_different_urls() {
        assert_ne!(point_id("https://example.com/a"), point_id("https://example.com/b"));
    }
}
