// Clairity: REST Service for Semantic Document Analysis
//
// This is the main entry point for the Clairity service.
// It initializes the Axum router, loads configuration, and starts the server.

mod api;
mod config;
mod llm;
mod models;
mod preprocessing;
mod prompt;

use api::handlers::analyze_handler;
use axum::{Router, routing::post};
use std::net::SocketAddr;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() {
    // Initialize logging
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        ))
        .with(tracing_subscriber::fmt::layer().pretty())
        .init();

    tracing::info!("Starting Clairity service...");

    // Load configuration
    let config = config::AppConfig::load().expect("Failed to load configuration");
    let port = config.port;
    tracing::info!("Configuration loaded");

    // Build the router
    let app = Router::new()
        .route("/analyze", post(analyze_handler))
        .with_state(std::sync::Arc::new(config));

    // Start the server
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("Listening on {}", addr);

    // Use hyper's server directly
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("Failed to bind to address");
    
    axum::serve(listener, app)
        .await
        .expect("Failed to start server");
}
