//! API layer for the Clairity service.
//!
//! This module sets up the Axum router and HTTP handlers.

pub mod handlers;
pub mod middleware;

use axum::Router;
use std::sync::Arc;

use crate::config::AppConfig;
use crate::db::Store;
use handlers::{analyze_handler, health_handler};

/// Shared application state passed to all handlers.
pub struct AppState {
    pub config: AppConfig,
    /// Storage layer. `None` when MONGODB_URI is not configured; storage,
    /// search, and the crawler are all disabled in that case.
    pub db: Option<Store>,
}

pub type SharedState = Arc<AppState>;

/// Create the Axum router with all routes.
pub fn create_router(config: AppConfig, db: Option<Store>) -> Router {
    let state: SharedState = Arc::new(AppState { config, db });

    Router::new()
        .route("/analyze", axum::routing::post(analyze_handler))
        .route("/health", axum::routing::get(health_handler))
        .with_state(state)
}
