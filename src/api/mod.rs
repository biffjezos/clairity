//! API layer for the Clairity service.
//!
//! This module sets up the Axum router and HTTP handlers. The public
//! search UI lives in `crate::ui` instead (moved out so it can run as its
//! own service, see `config::ServiceMode`) - this module keeps the JSON API
//! and the admin UI, which always stay together.

pub mod admin;
pub mod handlers;
pub mod middleware;

use axum::Router;

use std::sync::Arc;

use crate::admin::{AdminSessions, EventLog, RequestStats};
use crate::auth::AuthStore;
use crate::config::AppConfig;
use crate::crawler::robots::RobotsCache;
use crate::crawler::sitemap::SitemapCache;
use crate::crawler::batch::BatchQueue;
use crate::crawler::{CrawlQueue, PriorityQueue, VerifyQueue};
use crate::db::Store;
use crate::ui::api_client::ApiClient;
use admin::{
    add_exclusion_handler, admin_corpus_duplicates_handler, admin_corpus_handler,
    admin_corpus_query_handler,
    admin_crawler_handler, admin_events_stream_handler, admin_handbook_handler, admin_llm_handler,
    admin_login_handler,
    admin_login_page_handler, admin_logout_handler, admin_overview_handler,
    admin_overview_stats_handler, admin_search_handler, admin_settings_handler, admin_settings_ui_handler,
    backfill_embeddings_handler, delete_all_pages_handler, delete_domain_handler,
    delete_link_only_handler, delete_low_quality_handler, delete_stale_handler, delete_url_pattern_handler,
    pause_crawler_handler, rebuild_queue_handler, remove_exclusion_handler,
    reset_stats_handler, resolve_ambiguous_llm_job_handler, resume_crawler_handler, seed_handler, update_crawler_settings_handler,
    update_llm_settings_handler, update_search_settings_handler, update_ui_settings_handler,
};
use handlers::{
    analyze_handler, crawler_status_handler, delete_page_handler, health_handler,
    link_check_handler, pages_handler, search_handler, token_handler, ui_page_data_handler,
};

/// Shared application state passed to all handlers and the background crawler.
pub struct AppState {
    pub config: AppConfig,
    /// Storage layer. `None` when MONGODB_URI is not configured; storage,
    /// search, and the crawler are all disabled in that case.
    pub db: Option<Store>,
    /// Voyage embeddings + Qdrant vector storage. `None` unless
    /// VOYAGE_API_KEY/QDRANT_URL/QDRANT_API_KEY are all set - search falls
    /// back to keyword-only in that case (see `pipeline::hybrid_search`).
    pub semantic: Option<crate::semantic::SemanticServices>,
    /// In-memory crawl queue and seen-list.
    pub crawl_queue: CrawlQueue,
    /// Deduplicated queue of URLs awaiting a liveness check, fed by
    /// `POST /api/link-check` and drained a few at a time by the crawler
    /// bot's tick (see `pipeline::verify_and_prune_if_dead`).
    pub verify_queue: VerifyQueue,
    /// Deduplicated queue of URLs an admin has prioritized (see
    /// `Settings::priority_seed_mode`), always drained by the crawler bot
    /// before the regular queue, whenever it's non-empty.
    pub priority_queue: PriorityQueue,
    /// Buffer of pages awaiting LLM batch submission, plus in-flight batch
    /// jobs awaiting results - see `Settings.batch_processing_enabled`.
    pub batch_queue: BatchQueue,
    /// Per-domain robots.txt cache, consulted by the crawler bot when
    /// `Settings::respect_robots_txt` is enabled.
    pub robots: RobotsCache,
    /// Per-domain sitemap.xml cache, consulted by the crawler bot when
    /// `Settings::crawl_link_mode` isn't `"off"`.
    pub sitemap: SitemapCache,
    /// Registered Handlebars templates for the search UI.
    pub templates: handlebars::Handlebars<'static>,
    /// API access token issuance and quota tracking.
    pub auth: AuthStore,
    /// Request/outcome counters for the admin overview.
    pub stats: RequestStats,
    /// Rolling log of pipeline steps, for the live admin view.
    pub events: EventLog,
    /// Valid admin login sessions (see `/admin/login`).
    pub admin_sessions: AdminSessions,
    /// HTTP client to the API service, when this process is
    /// `SERVICE_MODE=ui` - `None` in `All`/`Api`, which serve data directly
    /// instead of fetching it over HTTP. See `ui::pages::ui_handler`, which
    /// branches on this to decide where a page's data comes from.
    pub api_client: Option<ApiClient>,
}

pub type SharedState = Arc<AppState>;

/// Build the shared application state.
///
/// `api_client` is `Some` only when `main.rs` builds the slim `Ui`-mode
/// state (see `config::ServiceMode`) - `None` for `All`/`Api`, which never
/// need one.
pub fn build_state(
    config: AppConfig,
    db: Option<Store>,
    semantic: Option<crate::semantic::SemanticServices>,
    api_client: Option<ApiClient>,
) -> SharedState {
    let mut templates = handlebars::Handlebars::new();
    templates
        .register_template_string("index", include_str!("../../templates/index.hbs"))
        .expect("Failed to register index.hbs template");
        templates
        .register_template_string("bot", include_str!("../../templates/bot.hbs"))
        .expect("Failed to register index.hbs template");
    templates
        .register_template_string("admin", include_str!("../../templates/admin.hbs"))
        .expect("Failed to register admin.hbs template");
    templates
        .register_template_string(
            "admin_settings",
            include_str!("../../templates/admin_settings.hbs"),
        )
        .expect("Failed to register admin_settings.hbs template");
    templates
        .register_template_string(
            "admin_login",
            include_str!("../../templates/admin_login.hbs"),
        )
        .expect("Failed to register admin_login.hbs template");
    templates
        .register_template_string(
            "admin_corpus",
            include_str!("../../templates/admin_corpus.hbs"),
        )
        .expect("Failed to register admin_corpus.hbs template");
    templates
        .register_template_string(
            "admin_corpus_duplicates",
            include_str!("../../templates/admin_corpus_duplicates.hbs"),
        )
        .expect("Failed to register admin_corpus_duplicates.hbs template");
    templates
        .register_template_string(
            "admin_corpus_query",
            include_str!("../../templates/admin_corpus_query.hbs"),
        )
        .expect("Failed to register admin_corpus_query.hbs template");
    templates
        .register_template_string(
            "admin_crawler",
            include_str!("../../templates/admin_crawler.hbs"),
        )
        .expect("Failed to register admin_crawler.hbs template");
    templates
        .register_template_string("admin_llm", include_str!("../../templates/admin_llm.hbs"))
        .expect("Failed to register admin_llm.hbs template");
    templates
        .register_template_string(
            "admin_search",
            include_str!("../../templates/admin_search.hbs"),
        )
        .expect("Failed to register admin_search.hbs template");
    templates
        .register_template_string(
            "admin_handbook",
            include_str!("../../templates/admin_handbook.hbs"),
        )
        .expect("Failed to register admin_handbook.hbs template");
    templates
        .register_template_string(
            "admin_settings_ui",
            include_str!("../../templates/admin_settings_ui.hbs"),
        )
        .expect("Failed to register admin_settings_ui.hbs template");

    Arc::new(AppState {
        config,
        db,
        semantic,
        crawl_queue: CrawlQueue::new(),
        verify_queue: VerifyQueue::new(),
        priority_queue: PriorityQueue::new(),
        batch_queue: BatchQueue::new(),
        robots: RobotsCache::new(crate::pipeline::USER_AGENT),
        sitemap: SitemapCache::new(crate::pipeline::USER_AGENT),
        templates,
        auth: AuthStore::new(),
        stats: RequestStats::new(),
        events: EventLog::new(),
        admin_sessions: AdminSessions::new(),
        api_client,
    })
}

#[cfg(test)]
mod tests {
    /// Every `.hbs` file registered in `build_state` above, by the same
    /// name it's registered under - kept as an explicit list (rather than
    /// globbing the `templates/` directory) so a template that's
    /// unintentionally left unregistered fails loudly here instead of only
    /// at first real use.
    const ALL_TEMPLATES: &[(&str, &str)] = &[
        ("index", include_str!("../../templates/index.hbs")),
        ("admin", include_str!("../../templates/admin.hbs")),
        ("admin_settings", include_str!("../../templates/admin_settings.hbs")),
        ("admin_login", include_str!("../../templates/admin_login.hbs")),
        ("admin_corpus", include_str!("../../templates/admin_corpus.hbs")),
        (
            "admin_corpus_duplicates",
            include_str!("../../templates/admin_corpus_duplicates.hbs"),
        ),
        ("admin_corpus_query", include_str!("../../templates/admin_corpus_query.hbs")),
        ("admin_crawler", include_str!("../../templates/admin_crawler.hbs")),
        ("admin_llm", include_str!("../../templates/admin_llm.hbs")),
        ("admin_search", include_str!("../../templates/admin_search.hbs")),
        ("admin_handbook", include_str!("../../templates/admin_handbook.hbs")),
        ("admin_settings_ui", include_str!("../../templates/admin_settings_ui.hbs")),
    ];

    /// Registration alone only catches malformed Handlebars syntax
    /// (mismatched `{{#if}}`/`{{/if}}`, bad mustache tags) - it's the same
    /// check `build_state` does at startup via `.expect(...)`, except a
    /// syntax error there is a runtime panic on first boot rather than a
    /// test failure here. Missing variables aren't caught (Handlebars
    /// renders those as empty by default), so this isn't a substitute for
    /// exercising each handler's actual render call - just a fast,
    /// DB-free guard against the class of mistake most likely from a
    /// hand-edited template: an unclosed or mismatched block.
    #[test]
    fn every_template_registers_and_renders_with_an_empty_context() {
        let mut templates = handlebars::Handlebars::new();
        for (name, source) in ALL_TEMPLATES {
            templates
                .register_template_string(name, source)
                .unwrap_or_else(|e| panic!("template {:?} failed to register: {}", name, e));
        }
        for (name, _) in ALL_TEMPLATES {
            templates
                .render(name, &serde_json::json!({}))
                .unwrap_or_else(|e| panic!("template {:?} failed to render with an empty context: {}", name, e));
        }
    }
}

/// Routes served by every service topology regardless of `SERVICE_MODE`:
/// `/robots.txt` and `/health`. Factored out so `api_router` (`All`/`Api`)
/// and `main.rs`'s `Ui`-mode router assembly can each merge these in without
/// duplicating the route definitions - see `config::ServiceMode`.
pub fn common_routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/robots.txt",
            axum::routing::get(|| async { include_str!("../../robots.txt") }),
        )
        .route("/health", axum::routing::get(health_handler))
}

/// Build the JSON API + admin UI router - everything that stays on the API
/// service regardless of `SERVICE_MODE` (`All` merges this with
/// `ui::ui_router` in `create_router` below; `Api` serves this alone, see
/// `main.rs`).
///
/// Routes are split across a few path spaces:
/// - `/api/*`: the plain, user-facing analysis API (`/api/analyze`,
///   `/api/search`, `/api/pages`, `/api/crawler/status`, `/api/token`,
///   `/api/ui/page-data`), gated by `middleware::require_api_auth` (a bearer
///   token + quota check, inert unless API_AUTH_ENABLED=true) except
///   `/api/token` itself, which issues those tokens and so can't require
///   one, and `/api/link-check`, fired directly from the search page by an
///   anonymous searcher's browser.
/// - `/admin/*`: the admin UI - human-browsable HTML pages (overview,
///   settings, login).
/// - `/api/admin/*`: the admin actions those pages submit to (form posts,
///   the live event SSE stream) - not meant to be visited directly.
///   Both admin path spaces (other than `/admin/login` and `/admin/logout`
///   themselves) are gated by the same `middleware::require_admin_auth`
///   (a session cookie obtained by logging in with ADMIN_EMAIL/ADMIN_TOKEN).
///   The admin UI always stays here, never in `ui::ui_router` - see
///   `config::ServiceMode`'s doc comment for why.
/// - `common_routes()` (`/robots.txt`, `/health`).
pub fn api_router(state: SharedState) -> Router<SharedState> {
    let api_protected = Router::new()
        .route("/api/analyze", axum::routing::post(analyze_handler))
        .route("/api/search", axum::routing::get(search_handler))
        .route(
            "/api/pages",
            axum::routing::get(pages_handler).delete(delete_page_handler),
        )
        .route(
            "/api/crawler/status",
            axum::routing::get(crawler_status_handler),
        )
        .route(
            "/api/ui/page-data",
            axum::routing::get(ui_page_data_handler),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::require_api_auth,
        ));

    let api_public = Router::new().route("/api/token", axum::routing::post(token_handler));

    let admin_ui = Router::new()
        .route("/admin", axum::routing::get(admin_overview_handler))
        .route("/admin/settings", axum::routing::get(admin_settings_handler))
        .route("/admin/crawler", axum::routing::get(admin_crawler_handler))
        .route("/admin/llm", axum::routing::get(admin_llm_handler))
        .route("/admin/search", axum::routing::get(admin_search_handler))
        .route("/admin/corpus", axum::routing::get(admin_corpus_handler))
        .route("/admin/corpus/duplicates", axum::routing::get(admin_corpus_duplicates_handler))
        .route("/admin/corpus/query", axum::routing::get(admin_corpus_query_handler))
        .route("/admin/settings/ui", axum::routing::get(admin_settings_ui_handler))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::require_admin_auth,
        ));

    let admin_actions = Router::new()
        .route(
            "/api/admin/crawler-settings",
            axum::routing::post(update_crawler_settings_handler),
        )
        .route(
            "/api/admin/llm-settings",
            axum::routing::post(update_llm_settings_handler),
        )
        .route(
            "/api/admin/search-settings",
            axum::routing::post(update_search_settings_handler),
        )
        .route(
            "/api/admin/ui-settings",
            axum::routing::post(update_ui_settings_handler),
        )
        .route(
            "/api/admin/events/stream",
            axum::routing::get(admin_events_stream_handler),
        )
        .route(
            "/api/admin/overview-stats",
            axum::routing::get(admin_overview_stats_handler),
        )
        .route(
            "/api/admin/exclusions",
            axum::routing::post(add_exclusion_handler),
        )
        .route(
            "/api/admin/exclusions/delete",
            axum::routing::post(remove_exclusion_handler),
        )
        .route(
            "/api/admin/crawler/rebuild-queue",
            axum::routing::post(rebuild_queue_handler),
        )
        .route(
            "/api/admin/stats/reset",
            axum::routing::post(reset_stats_handler),
        )
        .route(
            "/api/admin/crawler/pause",
            axum::routing::post(pause_crawler_handler),
        )
        .route(
            "/api/admin/crawler/resume",
            axum::routing::post(resume_crawler_handler),
        )
        .route("/api/admin/seed", axum::routing::post(seed_handler))
        .route(
            "/api/admin/llm-jobs/resolve-ambiguous",
            axum::routing::post(resolve_ambiguous_llm_job_handler),
        )
        .route(
            "/api/admin/index/delete-all",
            axum::routing::post(delete_all_pages_handler),
        )
        .route(
            "/api/admin/index/backfill-embeddings",
            axum::routing::post(backfill_embeddings_handler),
        )
        .route(
            "/api/admin/corpus/delete-domain",
            axum::routing::post(delete_domain_handler),
        )
        .route(
            "/api/admin/corpus/delete-url-pattern",
            axum::routing::post(delete_url_pattern_handler),
        )
        .route(
            "/api/admin/corpus/delete-low-quality",
            axum::routing::post(delete_low_quality_handler),
        )
        .route(
            "/api/admin/corpus/delete-stale",
            axum::routing::post(delete_stale_handler),
        )
        .route(
            "/api/admin/corpus/delete-link-only",
            axum::routing::post(delete_link_only_handler),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::require_admin_auth,
        ));

    let admin_public = Router::new()
        // Fired by a searcher's browser (navigator.sendBeacon) when they
        // click through to a result - not part of the authenticated JSON
        // API, so it stays outside api_protected/require_api_auth. This is
        // the real, queueing implementation - the `Ui`-mode forwarder (see
        // `ui::pages::link_check_forward_handler`) is wired up separately
        // in `main.rs`, since it needs a route table of its own.
        .route("/api/link-check", axum::routing::post(link_check_handler))
        // Not behind require_admin_auth - this is how a session is
        // obtained in the first place (and logout, which just needs to
        // clear whatever cookie is presented, valid or not).
        .route(
            "/admin/login",
            axum::routing::get(admin_login_page_handler).post(admin_login_handler),
        )
        .route("/admin/logout", axum::routing::get(admin_logout_handler))
        // The handbook is reference documentation for every admin setting,
        // not admin-only data (it renders nothing but static text and the
        // build's git_commit) - kept under the /admin/ path for continuity
        // with every (?) link that already points at it, but deliberately
        // public so it's useful to anyone curious about how ranking/
        // crawling actually works, not just a logged-in admin.
        .route("/admin/handbook", axum::routing::get(admin_handbook_handler));

    api_protected
        .merge(api_public)
        .merge(admin_ui)
        .merge(admin_actions)
        .merge(admin_public)
        .merge(common_routes())
}

/// The `All`-mode router: `api_router` (JSON API + admin UI) merged with
/// `ui::ui_router` (the public search UI) - this is exactly what
/// `create_router` built before the two were split apart, so `SERVICE_MODE`
/// left unset (or set to `all`) behaves identically to before it existed.
/// `Api`/`Ui` mode each serve one side alone instead - see `main.rs`.
pub fn create_router(state: SharedState) -> Router {
    api_router(state.clone())
        .merge(crate::ui::ui_router())
        .with_state(state)
}
