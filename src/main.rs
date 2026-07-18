// Clairity: REST Service for Semantic Document Analysis
//
// This is the main entry point for the Clairity service.
// It initializes the Axum router, loads configuration, and starts the server.

// Several admin-settings `serde_json::json!` object literals (src/api/admin.rs)
// have grown past the default macro recursion limit as settings were added.
#![recursion_limit = "256"]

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
mod semantic;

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

    // Connect to Voyage/Qdrant if configured. Optional and non-fatal, same
    // as MongoDB above: semantic search layers on top of keyword search,
    // it's never required for the app to run. The vector dimension isn't
    // hardcoded to a specific Voyage model - it's learned once at startup
    // by embedding a short probe string with the *document* model (the one
    // that sizes the collection, since every stored vector comes from it),
    // so changing VOYAGE_EMBED_MODEL/VOYAGE_QUERY_MODEL later doesn't
    // require a code change here. The two models must produce
    // same-dimension, comparable vectors (Voyage documents which model
    // families share an embedding space) - if they don't, searches will
    // fail at the Qdrant API level with a dimension mismatch.
    let semantic = if let Some(semantic_config) = &config.semantic {
        let voyage = semantic::VoyageClient::new(
            semantic_config.voyage_api_key.clone(),
            semantic_config.voyage_embed_model.clone(),
            semantic_config.voyage_query_model.clone(),
        );
        match voyage.embed("clairity", semantic::InputType::Document).await {
            Ok(probe_vector) => {
                let qdrant = semantic::QdrantStore::new(
                    semantic_config.qdrant_url.clone(),
                    semantic_config.qdrant_api_key.clone(),
                    semantic_config.qdrant_collection.clone(),
                    probe_vector.len(),
                );
                match qdrant.ensure_collection().await {
                    Ok(()) => {
                        tracing::info!(
                            "Semantic search enabled: Qdrant collection '{}', {}-dimensional vectors - documents via '{}', queries via '{}'",
                            semantic_config.qdrant_collection,
                            probe_vector.len(),
                            semantic_config.voyage_embed_model,
                            semantic_config.voyage_query_model,
                        );
                        Some(semantic::SemanticServices { voyage, qdrant })
                    }
                    Err(e) => {
                        tracing::error!("Failed to set up Qdrant collection: {}. Semantic search disabled.", e);
                        None
                    }
                }
            }
            Err(e) => {
                tracing::error!("Failed to reach Voyage AI: {}. Semantic search disabled.", e);
                None
            }
        }
    } else {
        tracing::info!("Semantic search not configured (VOYAGE_API_KEY/QDRANT_URL/QDRANT_API_KEY unset). Keyword search only.");
        None
    };

    // Build shared state (config + storage + in-memory crawl queue) and the router.
    let state = build_state(config, db, semantic);

    // Restore persisted request counters, if any, so a restart resumes
    // counting instead of dropping back to zero.
    if let Some(db) = &state.db {
        match db.load_stats().await {
            Ok(snapshot) => state.stats.restore(&snapshot),
            Err(e) => tracing::warn!("Failed to load persisted request stats: {}", e),
        }
    }

    // Restore the crawler's pause/resume state - CrawlQueue::new() always
    // starts unpaused, so without this an admin's deliberate pause would
    // silently be undone by every restart/redeploy.
    if let Some(db) = &state.db {
        match db.load_settings().await {
            Ok(settings) if settings.crawler_paused => {
                state.crawl_queue.pause();
                tracing::info!("Crawler restored to paused state (persisted setting)");
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("Failed to load persisted crawler pause state: {}", e),
        }
    }

    let app = create_router(state.clone());

    // Spawn the background crawler bot. It's a no-op unless CRAWLER_ENABLED=true
    // and a database is configured (see crawler::bot::run).
    tokio::spawn(crawler::bot::run(state.clone()));
    // Periodically persist request counters back to the database.
    tokio::spawn(admin::run_stats_flush_loop(state.clone()));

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
