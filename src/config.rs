//! Configuration for the Clairity service.

use serde::Deserialize;
use std::env;

use crate::llm::{BackendType, LlmConfig};

/// Which half (or both) of the service this process runs, set via
/// `SERVICE_MODE` - the split that lets the public search UI run as its own
/// deployment, talking to a separate API deployment over HTTPS, while the
/// default (`All`) keeps everything in one process exactly as before this
/// existed.
///
/// The admin UI (`/admin/*`, `/api/admin/*`) always stays with the API
/// service - it's part of `Api`/`All`, never `Ui` - since it needs direct
/// access to the database/crawler/stats that only the API side has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceMode {
    /// Everything in one process: the JSON API, the admin UI, and the
    /// public search UI. The only mode that existed before `SERVICE_MODE`
    /// was introduced, and still the default.
    All,
    /// JSON API + admin UI only, no public search UI. Requires the same
    /// configuration `All` does (LLM, optionally Mongo/semantic/crawler).
    Api,
    /// Public search UI only, calling an `Api`-mode deployment over HTTPS
    /// for its data (see `AppConfig.api_client`). Does not require
    /// `LLM_API_KEY`, `MONGODB_URI`, or any of the other API-side
    /// configuration - none of it is used in this mode.
    Ui,
}

impl std::str::FromStr for ServiceMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "all" => Ok(Self::All),
            "api" => Ok(Self::Api),
            "ui" => Ok(Self::Ui),
            _ => Err(format!(
                "Invalid SERVICE_MODE value: {} (expected all, api, or ui)",
                s
            )),
        }
    }
}

impl Default for ServiceMode {
    fn default() -> Self {
        Self::All
    }
}

#[cfg(test)]
mod service_mode_tests {
    use super::*;

    #[test]
    fn parses_all_three_values_case_insensitively() {
        assert_eq!("all".parse::<ServiceMode>(), Ok(ServiceMode::All));
        assert_eq!("ALL".parse::<ServiceMode>(), Ok(ServiceMode::All));
        assert_eq!("api".parse::<ServiceMode>(), Ok(ServiceMode::Api));
        assert_eq!("Api".parse::<ServiceMode>(), Ok(ServiceMode::Api));
        assert_eq!("ui".parse::<ServiceMode>(), Ok(ServiceMode::Ui));
        assert_eq!("UI".parse::<ServiceMode>(), Ok(ServiceMode::Ui));
    }

    #[test]
    fn invalid_value_is_a_config_error() {
        assert!("nope".parse::<ServiceMode>().is_err());
    }

    #[test]
    fn default_is_all() {
        assert_eq!(ServiceMode::default(), ServiceMode::All);
    }
}

/// Configuration for the UI service's HTTP client to reach the API service
/// (`SERVICE_MODE=ui` only) - see `ui::api_client::ApiClient`.
#[derive(Debug, Clone, Deserialize)]
pub struct ApiClientConfig {
    /// `API_BASE_URL`, trailing slash stripped - e.g.
    /// `https://api.example.com` or `https://localhost:8443` for local
    /// development against a self-signed cert (see `TLS_SELF_SIGNED`).
    pub base_url: String,
    /// Optional extra root CA (`API_CA_CERT_PATH`) the UI's HTTP client
    /// trusts, in addition to the platform's normal trust store - needed to
    /// talk to the API service's self-signed dev cert without disabling
    /// certificate verification entirely (which this never offers an option
    /// to do).
    pub ca_cert_path: Option<String>,
}

/// Application configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    /// Which half of the service this process runs - see `ServiceMode`.
    #[serde(default)]
    pub service_mode: ServiceMode,
    /// LLM backend configuration, used for on-demand `/api/analyze` calls.
    /// `None` only in `ServiceMode::Ui` (that mode never calls an LLM
    /// directly - it fetches everything from the API service instead);
    /// required (a load error if missing) in `All`/`Api`.
    pub llm: Option<LlmConfig>,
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
    /// How the UI service reaches the API service - `Some` only in
    /// `ServiceMode::Ui`, built from `API_BASE_URL`/`API_CA_CERT_PATH`.
    /// `None` in `All`/`Api`, since those modes serve data directly rather
    /// than fetching it over HTTP.
    pub api_client: Option<ApiClientConfig>,
    /// TLS listener configuration, resolved from `TLS_CERT_PATH`/
    /// `TLS_KEY_PATH`/`TLS_SELF_SIGNED` - see `TlsMode::resolve`. Plain HTTP
    /// (Railway's usual path, where edge TLS already terminates HTTPS) unless
    /// one of those is set.
    #[serde(skip)]
    pub tls: TlsMode,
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
    /// Optional shared secret (`SERVICE_API_KEY`) a sibling UI-mode service
    /// presents as its bearer token instead of a normal issued access token
    /// - see `api::middleware::require_api_auth`. A match bypasses the
    /// per-token quota entirely (it's the trusted sibling service making
    /// requests on behalf of many searchers, not a single external caller),
    /// and is checked before the `AuthStore` lookup. `None` (unset) means
    /// this bypass is simply never offered - normal token auth is unaffected
    /// either way.
    #[serde(default)]
    pub service_api_key: Option<String>,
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

/// Where the TLS listener config (`TLS_CERT_PATH`/`TLS_KEY_PATH`/
/// `TLS_SELF_SIGNED`) resolves to. Kept separate from the env-reading in
/// `TlsMode::resolve` so the resolution *logic* - which combination of env
/// vars wins - is unit-testable without touching the filesystem or actually
/// binding a listener (see `main.rs` for the code that does the binding).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TlsMode {
    /// No TLS at this process - plain HTTP. The default, and the right
    /// choice on Railway, where the platform's edge already terminates
    /// HTTPS before traffic reaches this process.
    #[default]
    PlainHttp,
    /// Serve HTTPS using an operator-provided certificate/key pair.
    Tls { cert_path: String, key_path: String },
    /// Serve HTTPS using a generated-on-first-run, dev-only self-signed
    /// certificate (see `main.rs`'s TLS startup code for where it's
    /// generated/cached under `tls-dev/`). Never appropriate in production -
    /// nothing trusts it but a client explicitly configured to (see
    /// `API_CA_CERT_PATH`).
    SelfSigned,
}

impl TlsMode {
    /// Resolve which `TlsMode` applies from the three relevant env vars.
    /// `TLS_CERT_PATH`/`TLS_KEY_PATH` (both present) wins over
    /// `TLS_SELF_SIGNED=true`, which wins over the plain-HTTP default - an
    /// operator-provided cert is always more intentional than the
    /// self-signed fallback, so it takes priority if both happen to be set.
    pub fn resolve(
        cert_path: Option<String>,
        key_path: Option<String>,
        self_signed: bool,
    ) -> Self {
        match (cert_path, key_path) {
            (Some(cert_path), Some(key_path)) => Self::Tls { cert_path, key_path },
            _ if self_signed => Self::SelfSigned,
            _ => Self::PlainHttp,
        }
    }

    /// Resolve directly from the process environment (`TLS_CERT_PATH`,
    /// `TLS_KEY_PATH`, `TLS_SELF_SIGNED`) - the entry point `AppConfig::load`
    /// actually calls; `resolve` above is what's unit-tested.
    fn from_env() -> Self {
        let self_signed = env::var("TLS_SELF_SIGNED")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);
        Self::resolve(
            env::var("TLS_CERT_PATH").ok(),
            env::var("TLS_KEY_PATH").ok(),
            self_signed,
        )
    }
}

#[cfg(test)]
mod tls_mode_tests {
    use super::*;

    #[test]
    fn defaults_to_plain_http() {
        assert_eq!(TlsMode::resolve(None, None, false), TlsMode::PlainHttp);
    }

    #[test]
    fn self_signed_when_flag_set_and_no_cert_paths() {
        assert_eq!(TlsMode::resolve(None, None, true), TlsMode::SelfSigned);
    }

    #[test]
    fn explicit_cert_and_key_win() {
        assert_eq!(
            TlsMode::resolve(Some("cert.pem".to_string()), Some("key.pem".to_string()), false),
            TlsMode::Tls {
                cert_path: "cert.pem".to_string(),
                key_path: "key.pem".to_string(),
            }
        );
    }

    #[test]
    fn explicit_cert_and_key_win_over_self_signed_flag() {
        // Both set at once: an operator-provided cert is always the more
        // deliberate choice, so it takes priority rather than erroring or
        // picking arbitrarily.
        assert_eq!(
            TlsMode::resolve(Some("cert.pem".to_string()), Some("key.pem".to_string()), true),
            TlsMode::Tls {
                cert_path: "cert.pem".to_string(),
                key_path: "key.pem".to_string(),
            }
        );
    }

    #[test]
    fn only_one_of_cert_or_key_path_falls_back_to_plain_http() {
        // A partial config (e.g. a typo'd env var name) shouldn't silently
        // enable self-signed mode instead - it should look like nothing was
        // configured, the same as neither being set.
        assert_eq!(
            TlsMode::resolve(Some("cert.pem".to_string()), None, false),
            TlsMode::PlainHttp
        );
        assert_eq!(
            TlsMode::resolve(None, Some("key.pem".to_string()), false),
            TlsMode::PlainHttp
        );
    }

    #[test]
    fn only_one_of_cert_or_key_path_falls_back_to_self_signed_if_flag_set() {
        assert_eq!(
            TlsMode::resolve(Some("cert.pem".to_string()), None, true),
            TlsMode::SelfSigned
        );
    }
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

/// The crawl scope actually in effect right now: `Settings.crawl_scope_override`
/// when it's one of `"internal"`/`"external"`/`"both"`, otherwise
/// `config.scope` (the `CRAWL_SCOPE` env var, fixed at deploy time and
/// otherwise unreachable without a redeploy). Any other override value
/// (empty - the default - or unrecognized) falls back to `config.scope` too,
/// same "unrecognized falls back to the default" convention every other
/// free-string setting in `Settings` already uses (see e.g.
/// `oversized_document_action`). Used at every site that reads the
/// crawler's scope (the crawler bot's link distribution, `rebuild_queue_from_index`,
/// `/analyze`'s own enqueue, and `crawler_status_handler`'s report of it) so
/// a live override actually takes effect everywhere scope is consulted,
/// rather than only some of the places that used to read
/// `AppConfig.crawler.scope` directly.
pub fn effective_scope(settings: &crate::db::Settings, config: &CrawlerConfig) -> CrawlScope {
    match settings.crawl_scope_override.as_str() {
        "internal" => CrawlScope::Internal,
        "external" => CrawlScope::External,
        "both" => CrawlScope::Both,
        _ => config.scope,
    }
}

#[cfg(test)]
mod effective_scope_tests {
    use super::*;

    fn config_with_scope(scope: CrawlScope) -> CrawlerConfig {
        CrawlerConfig {
            enabled: false,
            max_indexed_pages: 500,
            scope,
            interval_secs: 60,
            min_content_words: 100,
        }
    }

    #[test]
    fn empty_override_falls_back_to_config_scope() {
        let settings = crate::db::Settings::default();
        let config = config_with_scope(CrawlScope::External);
        assert_eq!(effective_scope(&settings, &config), CrawlScope::External);
    }

    #[test]
    fn unrecognized_override_falls_back_to_config_scope() {
        let settings = crate::db::Settings {
            crawl_scope_override: "garbage".to_string(),
            ..Default::default()
        };
        let config = config_with_scope(CrawlScope::Internal);
        assert_eq!(effective_scope(&settings, &config), CrawlScope::Internal);
    }

    #[test]
    fn override_wins_over_config_scope() {
        let settings = crate::db::Settings {
            crawl_scope_override: "both".to_string(),
            ..Default::default()
        };
        let config = config_with_scope(CrawlScope::Internal);
        assert_eq!(effective_scope(&settings, &config), CrawlScope::Both);
    }

    #[test]
    fn override_is_case_sensitive_to_the_stored_lowercase_form() {
        // Settings::load_settings lowercases whatever's stored before this
        // ever sees it - confirm the match itself only recognizes the
        // lowercase forms, so a value that somehow bypassed that
        // normalization falls back safely instead of matching nothing
        // silently different from what an admin intended.
        let settings = crate::db::Settings {
            crawl_scope_override: "External".to_string(),
            ..Default::default()
        };
        let config = config_with_scope(CrawlScope::Internal);
        assert_eq!(effective_scope(&settings, &config), CrawlScope::Internal);
    }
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
        BackendType::Custom => "default".to_string(),
    }
}

impl AppConfig {
    /// Load configuration from environment variables.
    pub fn load() -> Result<Self, String> {
        // Try to load from .env file first
        dotenvy::dotenv().ok();

        let service_mode = env::var("SERVICE_MODE")
            .unwrap_or_else(|_| "all".to_string())
            .parse::<ServiceMode>()?;

        // The LLM backend is required in `All`/`Api` (both call it directly,
        // either interactively via /api/analyze or in bulk via the
        // crawler), but deliberately *not read at all* in `Ui` - that mode
        // never touches an LLM, and requiring LLM_API_KEY there would defeat
        // the point of being able to run the UI service with none of the
        // API-side secrets.
        let llm = if service_mode == ServiceMode::Ui {
            None
        } else {
            // Never silently fall back to OpenAI: on deployments using a
            // custom provider, a missing/mis-scoped Railway variable must
            // fail startup rather than send provider inventory requests to
            // api.openai.com.
            let backend_type = env::var("LLM_BACKEND")
                .map_err(|_| "LLM_BACKEND environment variable not set".to_string())?
                .parse::<BackendType>()
                .map_err(|_| "Invalid LLM_BACKEND value".to_string())?;

            let api_key = env::var("LLM_API_KEY")
                .map_err(|_| "LLM_API_KEY environment variable not set".to_string())?;

            if backend_type == BackendType::Custom {
                let origin = env::var("LLM_BACKEND_BASE_URL").map_err(|_| {
                    "LLM_BACKEND_BASE_URL environment variable not set (required when LLM_BACKEND=custom)".to_string()
                })?;
                let origin = origin.trim().trim_end_matches('/');
                let parsed = reqwest::Url::parse(origin)
                    .map_err(|e| format!("Invalid LLM_BACKEND_BASE_URL: {}", e))?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || parsed.host_str().is_none()
                    || parsed.path() != "/"
                    || parsed.query().is_some()
                    || parsed.fragment().is_some()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                {
                    return Err("LLM_BACKEND_BASE_URL must be an HTTP(S) origin only (for example https://llm.example.com), without a path, query, or fragment".to_string());
                }
            }

            let model = if backend_type == BackendType::Custom {
                env::var("LLM_MODEL").map_err(|_| {
                    "LLM_MODEL environment variable not set (required when LLM_BACKEND=custom)".to_string()
                })?
            } else {
                env::var("LLM_MODEL").unwrap_or_else(|_| default_model_for(backend_type))
            };

            let timeout = env::var("LLM_TIMEOUT")
                .unwrap_or_else(|_| "30".to_string())
                .parse::<u64>()
                .map_err(|_| "Invalid LLM_TIMEOUT value".to_string())?;

            Some(LlmConfig {
                backend_type,
                api_key,
                model,
                timeout,
            })
        };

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
            service_api_key: env::var("SERVICE_API_KEY").ok(),
        };

        // Optional separate backend for the crawler's bulk indexing calls,
        // e.g. a cheaper model than the one used for interactive
        // /api/analyze calls. All-or-nothing on LLM_INDEX_API_KEY, same
        // pattern as `db`/`semantic` above - unset means the crawler just
        // reuses `llm`, identical to behavior before this setting existed.
        // A custom primary backend is an explicit deployment-wide choice.
        // Do not let the optional crawler-only LLM_INDEX_* override silently
        // route crawler work (including batch reconciliation) to OpenAI or
        // another provider. The crawler must use the same custom backend.
        let llm_index = if llm.as_ref().is_some_and(|config| config.backend_type == BackendType::Custom) {
            None
        } else {
            match env::var("LLM_INDEX_API_KEY").ok() {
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
            }
        };

        // Admin area is only enabled when BOTH credentials are set.
        let admin = match (env::var("ADMIN_EMAIL").ok(), env::var("ADMIN_TOKEN").ok()) {
            (Some(email), Some(token)) => Some(AdminConfig { email, token }),
            _ => None,
        };

        // Only built (and required) in `Ui` mode - `All`/`Api` serve data
        // directly and never need to call out to another Clairity instance.
        let api_client = if service_mode == ServiceMode::Ui {
            let base_url = env::var("API_BASE_URL")
                .map_err(|_| "API_BASE_URL environment variable not set (required when SERVICE_MODE=ui)".to_string())?
                .trim_end_matches('/')
                .to_string();
            Some(ApiClientConfig {
                base_url,
                ca_cert_path: env::var("API_CA_CERT_PATH").ok(),
            })
        } else {
            None
        };

        let tls = TlsMode::from_env();

        let git_commit = env::var("RAILWAY_GIT_COMMIT_SHA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| short_sha(&s))
            .unwrap_or_else(default_git_commit);

        Ok(Self {
            service_mode,
            llm,
            llm_index,
            port,
            log_level,
            db,
            semantic,
            crawler,
            auth,
            admin,
            api_client,
            tls,
            git_commit,
        })
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            service_mode: ServiceMode::All,
            llm: Some(LlmConfig {
                backend_type: BackendType::OpenAI,
                api_key: "".to_string(),
                model: "gpt-4".to_string(),
                timeout: 30,
            }),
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
                service_api_key: None,
            },
            admin: None,
            api_client: None,
            tls: TlsMode::PlainHttp,
            git_commit: default_git_commit(),
        }
    }
}
