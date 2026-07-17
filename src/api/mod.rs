//! API layer for the Clairity service.
//!
//! This module sets up the Axum router and HTTP handlers.

pub mod admin;
pub mod handlers;
pub mod middleware;
pub mod ui;

use axum::Router;
use std::sync::Arc;

use crate::admin::{EventLog, RequestStats};
use crate::auth::AuthStore;
use crate::config::AppConfig;
use crate::crawler::CrawlQueue;
use crate::db::Store;
use admin::{
    add_exclusion_handler, admin_events_stream_handler, admin_overview_handler,
    delete_all_pages_handler, rebuild_queue_handler, remove_exclusion_handler, seed_handler,
};
use handlers::{
    analyze_handler, crawler_status_handler, delete_page_handler, health_handler, pages_handler,
    search_handler, token_handler,
};
use ui::{bootstrap_css_handler, bootstrap_js_handler, style_handler, ui_handler};

/// Shared application state passed to all handlers and the background crawler.
pub struct AppState {
    pub config: AppConfig,
    /// Storage layer. `None` when MONGODB_URI is not configured; storage,
    /// search, and the crawler are all disabled in that case.
    pub db: Option<Store>,
    /// In-memory crawl queue and seen-list.
    pub crawl_queue: CrawlQueue,
    /// Registered Handlebars templates for the search UI.
    pub templates: handlebars::Handlebars<'static>,
    /// API access token issuance and quota tracking.
    pub auth: AuthStore,
    /// Request/outcome counters for the admin overview.
    pub stats: RequestStats,
    /// Rolling log of pipeline steps, for the live admin view.
    pub events: EventLog,
}

pub type SharedState = Arc<AppState>;

/// Build the shared application state.
pub fn build_state(config: AppConfig, db: Option<Store>) -> SharedState {
    let mut templates = handlebars::Handlebars::new();
    templates
        .register_template_string("index", include_str!("../../templates/index.hbs"))
        .expect("Failed to register index.hbs template");
    templates
        .register_template_string("admin", include_str!("../../templates/admin.hbs"))
        .expect("Failed to register admin.hbs template");

    Arc::new(AppState {
        config,
        db,
        crawl_queue: CrawlQueue::new(),
        templates,
        auth: AuthStore::new(),
        stats: RequestStats::new(),
        events: EventLog::new(),
    })
}

/// Create the Axum router with all routes, backed by the given shared state.
///
/// `/analyze` and `/search` are gated by `middleware::require_api_auth`
/// (a bearer token + quota check, inert unless API_AUTH_ENABLED=true).
/// Everything else - the UI, static assets, health check, and token
/// issuance itself - stays open.
pub fn create_router(state: SharedState) -> Router {
    let protected = Router::new()
        .route("/analyze", axum::routing::post(analyze_handler))
        .route("/search", axum::routing::get(search_handler))
        .route(
            "/pages",
            axum::routing::get(pages_handler).delete(delete_page_handler),
        )
        .route("/crawler/status", axum::routing::get(crawler_status_handler))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::require_api_auth,
        ));

    let admin_area = Router::new()
        .route("/admin", axum::routing::get(admin_overview_handler))
        .route(
            "/admin/events/stream",
            axum::routing::get(admin_events_stream_handler),
        )
        .route("/admin/exclusions", axum::routing::post(add_exclusion_handler))
        .route(
            "/admin/exclusions/delete",
            axum::routing::post(remove_exclusion_handler),
        )
        .route(
            "/admin/crawler/rebuild-queue",
            axum::routing::post(rebuild_queue_handler),
        )
        .route("/admin/seed", axum::routing::post(seed_handler))
        .route(
            "/admin/index/delete-all",
            axum::routing::post(delete_all_pages_handler),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::require_admin_auth,
        ));

    let public = Router::new()
        .route("/", axum::routing::get(ui_handler))
        .route("/static/style.css", axum::routing::get(style_handler))
        .route("/static/bootstrap.min.css", axum::routing::get(bootstrap_css_handler))
        .route(
            "/static/bootstrap.bundle.min.js",
            axum::routing::get(bootstrap_js_handler),
        )
        .route("/health", axum::routing::get(health_handler))
        .route("/token", axum::routing::post(token_handler));

    protected.merge(admin_area).merge(public).with_state(state)
}
