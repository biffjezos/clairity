//! MongoDB storage layer for indexed pages.
//!
//! Stores the URL and structured LLM analysis for each page that has been
//! analyzed, doubling as a cache (avoid re-analyzing a URL) and a search index.

use chrono::{DateTime, Utc};
use futures::stream::TryStreamExt;
use mongodb::bson::doc;
use mongodb::options::{ClientOptions, IndexOptions};
use mongodb::{Client, Collection, IndexModel};
use serde::{Deserialize, Serialize};

use crate::config::DbConfig;
use crate::models::DocumentAnalysis;

/// A page stored in the index: source URL plus its structured analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPage {
    pub url: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub r#type: Option<String>,
    pub topic: Option<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub answers: Vec<String>,
    #[serde(default)]
    pub claims: Vec<String>,
    pub analysis: DocumentAnalysis,
    /// Links to other pages on the same host, discovered on this page.
    #[serde(default)]
    pub internal_links: Vec<String>,
    /// Links to other hosts, discovered on this page.
    #[serde(default)]
    pub external_links: Vec<String>,
    pub fetched_at: DateTime<Utc>,
    pub status: String,
}

impl StoredPage {
    /// Build a stored page from a URL, its analysis result, and the links
    /// discovered on the page.
    pub fn from_analysis(
        url: String,
        analysis: DocumentAnalysis,
        internal_links: Vec<String>,
        external_links: Vec<String>,
    ) -> Self {
        Self {
            url,
            title: analysis.title.clone(),
            summary: analysis.summary.clone(),
            r#type: analysis.r#type.clone(),
            topic: analysis.topic.clone(),
            questions: analysis.questions.clone(),
            answers: analysis.answers.clone(),
            claims: analysis.claims.clone(),
            analysis,
            internal_links,
            external_links,
            fetched_at: Utc::now(),
            status: "indexed".to_string(),
        }
    }
}

/// MongoDB-backed store for indexed pages.
#[derive(Clone)]
pub struct Store {
    pages: Collection<StoredPage>,
}

impl Store {
    /// Connect to MongoDB and ensure required indexes exist.
    pub async fn connect(config: &DbConfig) -> Result<Self, String> {
        let mut options = ClientOptions::parse(&config.uri)
            .await
            .map_err(|e| format!("Failed to parse MongoDB URI: {}", e))?;
        options.app_name = Some("clairity".to_string());

        let client = Client::with_options(options)
            .map_err(|e| format!("Failed to create MongoDB client: {}", e))?;

        let database = client.database(&config.database);
        let pages: Collection<StoredPage> = database.collection("pages");

        let store = Self { pages };
        store.ensure_indexes().await?;
        Ok(store)
    }

    /// Create the unique URL index and the text search index if they don't exist.
    async fn ensure_indexes(&self) -> Result<(), String> {
        let unique_url_index = IndexModel::builder()
            .keys(doc! { "url": 1 })
            .options(IndexOptions::builder().unique(true).build())
            .build();

        let text_index = IndexModel::builder()
            .keys(doc! {
                "title": "text",
                "summary": "text",
                "questions": "text",
                "answers": "text",
                "claims": "text",
            })
            .build();

        self.pages
            .create_index(unique_url_index)
            .await
            .map_err(|e| format!("Failed to create url index: {}", e))?;
        self.pages
            .create_index(text_index)
            .await
            .map_err(|e| format!("Failed to create text index: {}", e))?;

        Ok(())
    }

    /// Insert or update a page, keyed by URL.
    pub async fn upsert(&self, page: &StoredPage) -> Result<(), String> {
        let filter = doc! { "url": &page.url };
        let update_doc = mongodb::bson::to_document(page)
            .map_err(|e| format!("Failed to serialize page: {}", e))?;
        self.pages
            .update_one(filter, doc! { "$set": update_doc })
            .upsert(true)
            .await
            .map_err(|e| format!("Failed to upsert page: {}", e))?;
        Ok(())
    }

    /// Look up a page by URL. Used both as a cache and by the crawler's seen-check.
    pub async fn find_by_url(&self, url: &str) -> Result<Option<StoredPage>, String> {
        self.pages
            .find_one(doc! { "url": url })
            .await
            .map_err(|e| format!("Failed to query page: {}", e))
    }

    /// Delete a page by URL. Returns whether a page was actually removed.
    pub async fn delete_by_url(&self, url: &str) -> Result<bool, String> {
        let result = self
            .pages
            .delete_one(doc! { "url": url })
            .await
            .map_err(|e| format!("Failed to delete page: {}", e))?;
        Ok(result.deleted_count > 0)
    }

    /// List indexed pages, most recently fetched first. Unlike `search`,
    /// this doesn't require a text query - it's a plain overview/browse.
    pub async fn list_pages(&self, limit: i64, skip: u64) -> Result<Vec<StoredPage>, String> {
        let mut cursor = self
            .pages
            .find(doc! {})
            .sort(doc! { "fetched_at": -1 })
            .skip(skip)
            .limit(limit)
            .await
            .map_err(|e| format!("Failed to list pages: {}", e))?;

        let mut results = Vec::new();
        while let Some(page) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read pages: {}", e))?
        {
            results.push(page);
        }
        Ok(results)
    }

    /// Count how many pages are currently indexed.
    pub async fn count(&self) -> Result<u64, String> {
        self.pages
            .count_documents(doc! {})
            .await
            .map_err(|e| format!("Failed to count pages: {}", e))
    }

    /// Full-text search over indexed pages, ranked by relevance.
    pub async fn search(&self, query: &str, limit: i64) -> Result<Vec<StoredPage>, String> {
        let filter = doc! { "$text": { "$search": query } };
        // A projection containing only the $meta score field puts MongoDB
        // into inclusion mode, silently dropping every other field (title,
        // summary, etc.) from the results. Every field StoredPage needs
        // must be listed explicitly alongside it.
        let projection = doc! {
            "score": { "$meta": "textScore" },
            "url": 1,
            "title": 1,
            "summary": 1,
            "type": 1,
            "topic": 1,
            "questions": 1,
            "answers": 1,
            "claims": 1,
            "analysis": 1,
            "internal_links": 1,
            "external_links": 1,
            "fetched_at": 1,
            "status": 1,
        };
        let sort = doc! { "score": { "$meta": "textScore" } };

        let mut cursor = self
            .pages
            .find(filter)
            .projection(projection)
            .sort(sort)
            .limit(limit)
            .await
            .map_err(|e| format!("Failed to search pages: {}", e))?;

        let mut results = Vec::new();
        while let Some(page) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read search results: {}", e))?
        {
            results.push(page);
        }
        Ok(results)
    }
}
