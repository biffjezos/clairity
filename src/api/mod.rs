//! API layer for the Clairity service.
//!
//! This module sets up the Axum router and HTTP handlers.

pub mod handlers;
pub mod middleware;
pub mod ui;

use axum::Router;
use std::sync::Arc;

use crate::config::AppConfig;
use crate::crawler::CrawlQueue;
use crate::db::Store;
use handlers::{analyze_handler, health_handler, search_handler};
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
}

pub type SharedState = Arc<AppState>;

/// Build the shared application state.
pub fn build_state(config: AppConfig, db: Option<Store>) -> SharedState {
    let mut templates = handlebars::Handlebars::new();
    templates
        .register_template_string("index", include_str!("../../templates/index.hbs"))
        .expect("Failed to register index.hbs template");

    Arc::new(AppState {
        config,
        db,
        crawl_queue: CrawlQueue::new(),
        templates,
    })
}

/// Create the Axum router with all routes, backed by the given shared state.
pub fn create_router(state: SharedState) -> Router {
    Router::new()
        .route("/", axum::routing::get(ui_handler))
        .route("/static/style.css", axum::routing::get(style_handler))
        .route("/static/bootstrap.min.css", axum::routing::get(bootstrap_css_handler))
        .route(
            "/static/bootstrap.bundle.min.js",
            axum::routing::get(bootstrap_js_handler),
        )
        .route("/analyze", axum::routing::post(analyze_handler))
        .route("/search", axum::routing::get(search_handler))
        .route("/health", axum::routing::get(health_handler))
        .with_state(state)
}
