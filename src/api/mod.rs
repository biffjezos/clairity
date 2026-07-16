//! API layer for the Clairity service.
//!
//! This module sets up the Axum router and HTTP handlers.

pub mod handlers;
pub mod middleware;

use axum::Router;
use std::sync::Arc;

use crate::config::AppConfig;
use handlers::{analyze_handler, health_handler};

/// Create the Axum router with all routes.
pub fn create_router(config: AppConfig) -> Router {
    Router::new()
        .route("/analyze", axum::routing::post(analyze_handler))
        .route("/health", axum::routing::get(health_handler))
        .with_state(Arc::new(config))
}
