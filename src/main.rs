// Clairity: REST Service for Semantic Document Analysis
//
// This is the main entry point for the Clairity service.
// It initializes the Axum router, loads configuration, and starts the server.

mod admin;
mod api;
mod auth;
mod config;
mod crawler;
mod db;
mod llm;
mod models;
mod pipeline;
mod preprocessing;
mod prompt;

use api::{build_state, create_router};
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
    tracing::info!("Configuration loaded, starting on port {}", port);

    // Connect to MongoDB if configured. Storage/search/crawler are disabled
    // (not fatal) if this is unset or the connection fails, so the core
    // /analyze endpoint keeps working without a database.
    let db = if let Some(db_config) = &config.db {
        match db::Store::connect(db_config).await {
            Ok(store) => {
                tracing::info!("Connected to MongoDB database '{}'", db_config.database);
                Some(store)
            }
            Err(e) => {
                tracing::error!("Failed to connect to MongoDB: {}. Storage/search/crawler disabled.", e);
                None
            }
        }
    } else {
        tracing::warn!("MONGODB_URI not set. Storage/search/crawler disabled.");
        None
    };

    // Build shared state (config + storage + in-memory crawl queue) and the router.
    let state = build_state(config, db);
    let app = create_router(state.clone());

    // Spawn the background crawler bot. It's a no-op unless CRAWLER_ENABLED=true
    // and a database is configured (see crawler::bot::run).
    tokio::spawn(crawler::bot::run(state.clone()));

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
