//! API layer for the Clairity service.
//!
//! This module sets up the Axum router and HTTP handlers.

pub mod handlers;
pub mod middleware;

use axum::Router;
use std::sync::Arc;

use crate::config::AppConfig;
use crate::crawler::CrawlQueue;
use crate::db::Store;
use handlers::{analyze_handler, health_handler, search_handler};

/// Shared application state passed to all handlers and the background crawler.
pub struct AppState {
    pub config: AppConfig,
    /// Storage layer. `None` when MONGODB_URI is not configured; storage,
    /// search, and the crawler are all disabled in that case.
    pub db: Option<Store>,
    /// In-memory crawl queue and seen-list.
    pub crawl_queue: CrawlQueue,
}

pub type SharedState = Arc<AppState>;

/// Build the shared application state.
pub fn build_state(config: AppConfig, db: Option<Store>) -> SharedState {
    Arc::new(AppState {
        config,
        db,
        crawl_queue: CrawlQueue::new(),
    })
}

/// Create the Axum router with all routes, backed by the given shared state.
pub fn create_router(state: SharedState) -> Router {
    Router::new()
        .route("/analyze", axum::routing::post(analyze_handler))
        .route("/search", axum::routing::get(search_handler))
        .route("/health", axum::routing::get(health_handler))
        .with_state(state)
}
