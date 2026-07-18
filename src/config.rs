//! Configuration for the Clairity service.

use serde::Deserialize;
use std::env;

use crate::llm::{BackendType, LlmConfig};

/// Application configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    /// LLM backend configuration, used for on-demand `/api/analyze` calls.
    pub llm: LlmConfig,
    /// Optional separate, typically cheaper, LLM backend for the background
    /// crawler's bulk indexing calls (e.g. Mistral instead of Anthropic) -
    /// `None` (the default) means the crawler reuses `llm`, same as before
    /// this setting existed. Set via `LLM_INDEX_API_KEY` (and friends) -
    /// see `AppConfig::load`. Only the crawler bot uses this; `/api/analyze`
    /// always uses `llm`, since that's an interactive, on-demand call.
    pub llm_index: Option<LlmConfig>,
    /// Server port.
    #[serde(default = "default_port")]
    pub port: u16,
    /// Log level.
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// Database configuration (optional; storage/search/crawler disabled if unset).
    pub db: Option<DbConfig>,
    /// Semantic search configuration (optional; keyword-only search if unset).
    pub semantic: Option<SemanticConfig>,
    /// Crawler configuration.
    pub crawler: CrawlerConfig,
    /// API authentication (access tokens, origin allow-list, quota) configuration.
    pub auth: AuthConfig,
    /// Admin area credentials. `None` (unset) means the admin area is disabled.
    pub admin: Option<AdminConfig>,
    /// Short git commit SHA identifying this build, shown in the UI footer
    /// and used to cache-bust static assets across deploys. Prefers the
    /// `RAILWAY_GIT_COMMIT_SHA` runtime env var (set automatically by
    /// Railway on every deploy); falls back to the SHA embedded at compile
    /// time by build.rs.
    #[serde(default = "default_git_commit")]
    pub git_commit: String,
}

fn default_git_commit() -> String {
    short_sha(env!("GIT_COMMIT_SHA"))
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(8).collect()
}

/// Static admin credentials, checked at `/admin/login` to issue a session
/// cookie that gates the admin UI (`/admin/*`) and admin action
/// (`/api/admin/*`) routes.
#[derive(Debug, Clone, Deserialize)]
pub struct AdminConfig {
    pub email: String,
    pub token: String,
}

/// API authentication configuration: access tokens, an optional Origin
/// allow-list, and a per-token request quota.
#[derive(Debug, Clone, Deserialize)]
pub struct AuthConfig {
    /// Whether `/analyze` and `/search` require a bearer token at all.
    #[serde(default)]
    pub enabled: bool,
    /// If set, requests carrying an `Origin` header must match this value
    /// exactly (requests without an `Origin` header, i.e. non-browser
    /// clients, are unaffected by this check).
    #[serde(default)]
    pub allowed_origin: Option<String>,
    /// How long an issued token remains valid.
    #[serde(default = "default_token_ttl_secs")]
    pub token_ttl_secs: i64,
    /// Maximum requests a single token may make within `quota_window_secs`.
    #[serde(default = "default_max_requests_per_token")]
    pub max_requests_per_token: u32,
    /// Length of the sliding quota window, in seconds.
    #[serde(default = "default_quota_window_secs")]
    pub quota_window_secs: i64,
    /// Maximum tokens a single client IP may obtain within `quota_window_secs`.
    #[serde(default = "default_max_tokens_per_ip")]
    pub max_tokens_per_ip: u32,
}

fn default_token_ttl_secs() -> i64 {
    3600
}

fn default_max_requests_per_token() -> u32 {
    30
}

fn default_quota_window_secs() -> i64 {
    3600
}

fn default_max_tokens_per_ip() -> u32 {
    5
}

/// MongoDB configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct DbConfig {
    /// MongoDB connection URI.
    pub uri: String,
    /// Database name.
    pub database: String,
}

/// Semantic search configuration: Voyage AI for embeddings, Qdrant for
/// vector storage. `None` unless `VOYAGE_API_KEY`, `QDRANT_URL`, and
/// `QDRANT_API_KEY` are all set - semantic search is a layer on top of
/// keyword search, never required for the app to run (mirrors how `db` is
/// optional).
#[derive(Debug, Clone, Deserialize)]
pub struct SemanticConfig {
    pub voyage_api_key: String,
    /// Model used to embed a page's content when it's indexed
    /// (`VOYAGE_EMBED_MODEL`). Can differ from `voyage_query_model` - e.g.
    /// a higher-quality (pricier) model for the one-time indexing cost, a
    /// cheaper one for the per-search query cost - as long as both are in
    /// the same embedding-space family (Voyage documents which model
    /// families share a space), since a search compares one against the
    /// other directly.
    pub voyage_embed_model: String,
    /// Model used to embed a search query at query time
    /// (`VOYAGE_QUERY_MODEL`).
    pub voyage_query_model: String,
    pub qdrant_url: String,
    pub qdrant_api_key: String,
    pub qdrant_collection: String,
}

/// Crawl scope: which links the crawler bot is allowed to follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CrawlScope {
    Internal,
    External,
    Both,
}

impl std::str::FromStr for CrawlScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "internal" => Ok(Self::Internal),
            "external" => Ok(Self::External),
            "both" => Ok(Self::Both),
            _ => Err(format!("Invalid CRAWL_SCOPE value: {}", s)),
        }
    }
}

/// Crawler configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct CrawlerConfig {
    /// Whether the background crawler bot is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Maximum number of pages to index before the crawler stops.
    #[serde(default = "default_max_indexed_pages")]
    pub max_indexed_pages: u64,
    /// Which links the crawler is allowed to follow.
    #[serde(default = "default_crawl_scope")]
    pub scope: CrawlScope,
    /// Seconds between crawl ticks.
    #[serde(default = "default_crawl_interval")]
    pub interval_secs: u64,
    /// Minimum word count a fetched page's extracted content must have to
    /// be worth an LLM call. Pages below this (typically overview/listing/
    /// category pages with mostly navigation links) are skipped - their
    /// links are still enqueued, but no analysis is performed or stored.
    #[serde(default = "default_min_content_words")]
    pub min_content_words: usize,
}

fn default_max_indexed_pages() -> u64 {
    500
}

fn default_crawl_scope() -> CrawlScope {
    CrawlScope::Internal
}

fn default_crawl_interval() -> u64 {
    60
}

fn default_min_content_words() -> usize {
    100
}

fn default_port() -> u16 {
    3000
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_model_for(backend_type: BackendType) -> String {
    match backend_type {
        BackendType::OpenAI => "gpt-4".to_string(),
        BackendType::Anthropic => "claude-3-sonnet-20240229".to_string(),
        BackendType::Mistral => "mistral-small-latest".to_string(),
    }
}

impl AppConfig {
    /// Load configuration from environment variables.
    pub fn load() -> Result<Self, String> {
        // Try to load from .env file first
        dotenvy::dotenv().ok();

        let backend_type = env::var("LLM_BACKEND")
            .unwrap_or_else(|_| "openai".to_string())
            .parse::<BackendType>()
            .map_err(|_| "Invalid LLM_BACKEND value".to_string())?;

        let api_key = env::var("LLM_API_KEY")
            .map_err(|_| "LLM_API_KEY environment variable not set".to_string())?;

        let model = env::var("LLM_MODEL").unwrap_or_else(|_| default_model_for(backend_type));

        let timeout = env::var("LLM_TIMEOUT")
            .unwrap_or_else(|_| "30".to_string())
            .parse::<u64>()
            .map_err(|_| "Invalid LLM_TIMEOUT value".to_string())?;

        let port = env::var("PORT")
            .unwrap_or_else(|_| "3000".to_string())
            .parse::<u16>()
            .map_err(|_| "Invalid PORT value".to_string())?;

        let log_level = env::var("RUST_LOG")
            .unwrap_or_else(|_| "info".to_string());

        // Database is optional: storage/search/crawler features are disabled if unset,
        // but the core /analyze endpoint keeps working without it.
        let db = env::var("MONGODB_URI").ok().map(|uri| DbConfig {
            uri,
            database: env::var("MONGODB_DATABASE").unwrap_or_else(|_| "clairity".to_string()),
        });

        // Semantic search is optional and all-or-nothing: it only turns on
        // once every credential it needs is present, same as `db` above.
        let semantic = match (
            env::var("VOYAGE_API_KEY").ok(),
            env::var("QDRANT_URL").ok(),
            env::var("QDRANT_API_KEY").ok(),
        ) {
            (Some(voyage_api_key), Some(qdrant_url), Some(qdrant_api_key)) => Some(SemanticConfig {
                voyage_api_key,
                voyage_embed_model: env::var("VOYAGE_EMBED_MODEL")
                    .unwrap_or_else(|_| "voyage-4-lite".to_string()),
                voyage_query_model: env::var("VOYAGE_QUERY_MODEL")
                    .unwrap_or_else(|_| "voyage-4-lite".to_string()),
                qdrant_url,
                qdrant_api_key,
                qdrant_collection: env::var("QDRANT_COLLECTION")
                    .unwrap_or_else(|_| "clairity_pages".to_string()),
            }),
            _ => None,
        };

        let crawler = CrawlerConfig {
            enabled: env::var("CRAWLER_ENABLED")
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false),
            max_indexed_pages: env::var("MAX_INDEXED_PAGES")
                .unwrap_or_else(|_| "500".to_string())
                .parse::<u64>()
                .map_err(|_| "Invalid MAX_INDEXED_PAGES value".to_string())?,
            scope: env::var("CRAWL_SCOPE")
                .unwrap_or_else(|_| "internal".to_string())
                .parse::<CrawlScope>()?,
            interval_secs: env::var("CRAWL_INTERVAL_SECS")
                .unwrap_or_else(|_| "60".to_string())
                .parse::<u64>()
                .map_err(|_| "Invalid CRAWL_INTERVAL_SECS value".to_string())?,
            min_content_words: env::var("MIN_CONTENT_WORDS")
                .unwrap_or_else(|_| "100".to_string())
                .parse::<usize>()
                .map_err(|_| "Invalid MIN_CONTENT_WORDS value".to_string())?,
        };

        let auth = AuthConfig {
            enabled: env::var("API_AUTH_ENABLED")
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false),
            allowed_origin: env::var("ALLOWED_ORIGIN").ok(),
            token_ttl_secs: env::var("TOKEN_TTL_SECS")
                .unwrap_or_else(|_| "3600".to_string())
                .parse::<i64>()
                .map_err(|_| "Invalid TOKEN_TTL_SECS value".to_string())?,
            max_requests_per_token: env::var("MAX_REQUESTS_PER_TOKEN")
                .unwrap_or_else(|_| "30".to_string())
                .parse::<u32>()
                .map_err(|_| "Invalid MAX_REQUESTS_PER_TOKEN value".to_string())?,
            quota_window_secs: env::var("QUOTA_WINDOW_SECS")
                .unwrap_or_else(|_| "3600".to_string())
                .parse::<i64>()
                .map_err(|_| "Invalid QUOTA_WINDOW_SECS value".to_string())?,
            max_tokens_per_ip: env::var("MAX_TOKENS_PER_IP")
                .unwrap_or_else(|_| "5".to_string())
                .parse::<u32>()
                .map_err(|_| "Invalid MAX_TOKENS_PER_IP value".to_string())?,
        };

        // Optional separate backend for the crawler's bulk indexing calls,
        // e.g. a cheaper model than the one used for interactive
        // /api/analyze calls. All-or-nothing on LLM_INDEX_API_KEY, same
        // pattern as `db`/`semantic` above - unset means the crawler just
        // reuses `llm`, identical to behavior before this setting existed.
        let llm_index = match env::var("LLM_INDEX_API_KEY").ok() {
            Some(api_key) => {
                let backend_type = env::var("LLM_INDEX_BACKEND")
                    .unwrap_or_else(|_| "mistral".to_string())
                    .parse::<BackendType>()
                    .map_err(|_| "Invalid LLM_INDEX_BACKEND value".to_string())?;
                let model = env::var("LLM_INDEX_MODEL").unwrap_or_else(|_| default_model_for(backend_type));
                let timeout = env::var("LLM_INDEX_TIMEOUT")
                    .unwrap_or_else(|_| "30".to_string())
                    .parse::<u64>()
                    .map_err(|_| "Invalid LLM_INDEX_TIMEOUT value".to_string())?;
                Some(LlmConfig {
                    backend_type,
                    api_key,
                    model,
                    timeout,
                })
            }
            None => None,
        };

        // Admin area is only enabled when BOTH credentials are set.
        let admin = match (env::var("ADMIN_EMAIL").ok(), env::var("ADMIN_TOKEN").ok()) {
            (Some(email), Some(token)) => Some(AdminConfig { email, token }),
            _ => None,
        };

        let git_commit = env::var("RAILWAY_GIT_COMMIT_SHA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| short_sha(&s))
            .unwrap_or_else(default_git_commit);

        Ok(Self {
            llm: LlmConfig {
                backend_type,
                api_key,
                model,
                timeout,
            },
            llm_index,
            port,
            log_level,
            db,
            semantic,
            crawler,
            auth,
            admin,
            git_commit,
        })
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            llm: LlmConfig {
                backend_type: BackendType::OpenAI,
                api_key: "".to_string(),
                model: "gpt-4".to_string(),
                timeout: 30,
            },
            llm_index: None,
            port: 3000,
            log_level: "info".to_string(),
            db: None,
            semantic: None,
            crawler: CrawlerConfig {
                enabled: false,
                max_indexed_pages: default_max_indexed_pages(),
                scope: default_crawl_scope(),
                interval_secs: default_crawl_interval(),
                min_content_words: default_min_content_words(),
            },
            auth: AuthConfig {
                enabled: false,
                allowed_origin: None,
                token_ttl_secs: default_token_ttl_secs(),
                max_requests_per_token: default_max_requests_per_token(),
                quota_window_secs: default_quota_window_secs(),
                max_tokens_per_ip: default_max_tokens_per_ip(),
            },
            admin: None,
            git_commit: default_git_commit(),
        }
    }
}
