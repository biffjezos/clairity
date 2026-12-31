// Clairity: REST Service for Semantic Document Analysis
//
// This is the main entry point for the Clairity service.
// It initializes the Axum router, loads configuration, and starts the server.

// Several admin-settings `serde_json::json!` object literals (src/api/admin.rs)
// and the `doc! { "$set": {...} }` literal in `Store::save_settings`
// (src/db/mod.rs) have grown past the default macro recursion limit as
// settings were added.
#![recursion_limit = "512"]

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
mod ui;

use api::{build_state, create_router, SharedState};
use config::{AppConfig, ServiceMode, TlsMode};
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

    // Rustls needs exactly one process-wide default `CryptoProvider`
    // installed before anything (reqwest's HTTPS client, an HTTPS
    // listener) can actually use it - normally it auto-detects one when
    // only a single provider is compiled in, but this dependency tree has
    // two (reqwest's rustls-tls feature selects "ring"; axum-server's TLS
    // feature is deliberately built without forcing "aws-lc-rs" - see
    // Cargo.toml - specifically so this explicit install, not feature-flag
    // luck, is what decides it). Installing "ring" here matches what
    // reqwest already assumes. Harmless (and a no-op via `.ok()`) even when
    // this process never actually serves or calls HTTPS.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    // Load configuration
    let config = config::AppConfig::load().expect("Failed to load configuration");
    tracing::info!("Configuration loaded (SERVICE_MODE={:?})", config.service_mode);

    match config.service_mode {
        // `Api` runs exactly the same startup as `All` (DB, semantic,
        // crawler bot, stats flush) - only the router differs (no public
        // search UI mounted) - see `run_api_or_all_mode`.
        ServiceMode::All => run_api_or_all_mode(config, true).await,
        ServiceMode::Api => run_api_or_all_mode(config, false).await,
        ServiceMode::Ui => run_ui_mode(config).await,
    }
}

/// Connect to MongoDB if configured. Storage/search/crawler are disabled
/// (not fatal) if this is unset or the connection fails, so the core
/// /analyze endpoint keeps working without a database.
async fn connect_db(config: &AppConfig) -> Option<db::Store> {
    if let Some(db_config) = &config.db {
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
    }
}

/// Connect to Voyage/Qdrant if configured. Optional and non-fatal, same as
/// `connect_db` above: semantic search layers on top of keyword search,
/// it's never required for the app to run. The vector dimension isn't
/// hardcoded to a specific Voyage model - it's learned once at startup by
/// embedding a short probe string with the *document* model (the one that
/// sizes the collection, since every stored vector comes from it), so
/// changing VOYAGE_EMBED_MODEL/VOYAGE_QUERY_MODEL later doesn't require a
/// code change here. The two models must produce same-dimension, comparable
/// vectors (Voyage documents which model families share an embedding
/// space) - if they don't, searches will fail at the Qdrant API level with
/// a dimension mismatch.
async fn connect_semantic(config: &AppConfig) -> Option<semantic::SemanticServices> {
    let Some(semantic_config) = &config.semantic else {
        tracing::info!("Semantic search not configured (VOYAGE_API_KEY/QDRANT_URL/QDRANT_API_KEY unset). Keyword search only.");
        return None;
    };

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
}

/// Restore state persisted in Mongo across a restart/redeploy - request
/// counters and the crawler's pause/resume flag. No-op when `state.db` is
/// `None`.
async fn restore_persisted_state(state: &SharedState) {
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
}

/// Classify interrupted single-request LLM work before background workers start.
/// Queued records are safe candidates for a future retry; running records are
/// ambiguous because the provider may already have accepted the request.
async fn recover_single_llm_jobs(state: &SharedState) {
    let Some(db) = &state.db else { return; };
    match db.recover_interrupted_llm_jobs(crate::pipeline::llm_execution_owner_id()).await {
        Ok(jobs) => {
            let ambiguous = jobs.iter().filter(|job| job.status == "ambiguous").count();
            if ambiguous > 0 {
                if let Some(llm_config) = state.config.llm.as_ref() {
                    match crate::pipeline::reconcile_ambiguous_single_llm_jobs(db, llm_config).await {
                        Ok((completed, not_accepted, still_unknown)) => tracing::info!(
                            "Reconciled ambiguous single-request LLM jobs: {} completed, {} authoritatively not accepted, {} pending/unknown",
                            completed, not_accepted, still_unknown
                        ),
                        Err(e) => tracing::error!("Failed to reconcile ambiguous single-request LLM jobs: {}", e),
                    }
                } else {
                    tracing::warn!("{} ambiguous single-request LLM job(s) remain unknown: no LLM configuration is available", ambiguous);
                }
            }
            let refreshed = match db.load_unresolved_llm_jobs().await {
                Ok(jobs) => jobs,
                Err(e) => {
                    tracing::error!("Failed to reload LLM jobs after reconciliation: {}", e);
                    jobs
                }
            };
            let queued = refreshed.iter().filter(|job| job.status == "queued").count();
            let still_ambiguous = refreshed.iter().filter(|job| job.status == "ambiguous").count();
            if !refreshed.is_empty() {
                tracing::warn!(
                    "Recovered {} unresolved single-request LLM job(s): {} queued (eligible only after safe recovery checks), {} ambiguous (provider outcome remains unresolved; not automatically retried)",
                    refreshed.len(), queued, still_ambiguous
                );
            }
            if queued > 0 {
                if let Some(llm_config) = state.config.llm.as_ref() {
                    match crate::pipeline::resume_queued_single_llm_jobs(db, llm_config).await {
                        Ok(count) if count > 0 => tracing::info!("Successfully resumed {} queued single-request LLM job(s)", count),
                        Ok(_) => {},
                        Err(e) => tracing::error!("Failed to resume queued single-request LLM jobs: {}", e),
                    }
                } else {
                    tracing::warn!("{} queued single-request LLM job(s) cannot be resumed: no LLM configuration is available", queued);
                }
            }
        }
        Err(e) => tracing::error!("Failed to recover interrupted single-request LLM jobs: {}", e),
    }
}

/// `ServiceMode::All`/`Api` startup: identical DB/semantic connection,
/// background crawler bot, and stats-flush loop either way - the only
/// difference is whether the public search UI is mounted (`include_ui`),
/// i.e. whether the router is `create_router` (API + admin + UI) or
/// `api::api_router` alone (API + admin only).
async fn run_api_or_all_mode(config: AppConfig, include_ui: bool) {
    let port = config.port;
    let tls = config.tls.clone();

    let db = connect_db(&config).await;
    let semantic = connect_semantic(&config).await;

    // Build shared state (config + storage + in-memory crawl queue) and the router.
    let state = build_state(config, db, semantic, None);

    restore_persisted_state(&state).await;
    // Recover durable batch submissions for API and crawler jobs before any
    // worker starts. This must not depend on CRAWLER_ENABLED.
    crawler::bot::recover_durable_batch_jobs(&state).await;
    recover_single_llm_jobs(&state).await;

    let app = if include_ui {
        create_router(state.clone())
    } else {
        api::api_router(state.clone()).with_state(state.clone())
    };

    // Spawn the background crawler bot. It's a no-op unless CRAWLER_ENABLED=true
    // and a database is configured (see crawler::bot::run).
    tokio::spawn(crawler::bot::run(state.clone()));
    // Periodically persist request counters back to the database.
    tokio::spawn(admin::run_stats_flush_loop(state.clone()));

    serve(app, port, tls).await;
}

/// `ServiceMode::Ui` startup: none of `All`/`Api`'s DB/semantic/crawler/
/// stats-flush setup - this process never touches Mongo/Qdrant/an LLM
/// directly, it only calls out to an `Api`-mode deployment (see
/// `AppConfig.api_client`, required in this mode - `AppConfig::load`
/// already errors out before reaching here if `API_BASE_URL` is unset).
async fn run_ui_mode(config: AppConfig) {
    let port = config.port;
    let tls = config.tls.clone();

    let api_client_config = config
        .api_client
        .clone()
        .expect("SERVICE_MODE=ui requires API_BASE_URL (AppConfig::load should have already enforced this)");
    let service_api_key = config.auth.service_api_key.clone();
    let api_client = ui::api_client::ApiClient::new(&api_client_config, service_api_key)
        .unwrap_or_else(|e| panic!("Failed to build API client: {}", e));

    tracing::info!("Calling API backend at {}", api_client_config.base_url);

    let state = build_state(config, None, None, Some(api_client));

    // `/api/link-check` is the one route this mode implements differently
    // from `ui::ui_router` itself - a forwarder to the API service's real
    // handler, not the queueing logic itself (this process has no
    // `verify_queue` worth queuing into). `/robots.txt`/`/health` are
    // shared with `All`/`Api` via `api::common_routes`.
    let app = ui::ui_router()
        .route(
            "/api/link-check",
            axum::routing::post(ui::pages::link_check_forward_handler),
        )
        .merge(api::common_routes())
        .with_state(state);

    serve(app, port, tls).await;
}

/// Serve `app` on `0.0.0.0:{port}`, over plain HTTP or HTTPS depending on
/// `tls` (see `config::TlsMode`). Both branches ultimately drive the same
/// `axum::Router`; only the listener differs.
async fn serve(app: axum::Router, port: u16, tls: TlsMode) {
    let addr = SocketAddr::from(([0, 0, 0, 0], port));

    match tls {
        TlsMode::PlainHttp => {
            tracing::info!("Listening on {} (HTTP)", addr);
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .expect("Failed to bind to address");
            axum::serve(listener, app).await.expect("Failed to start server");
        }
        TlsMode::Tls { cert_path, key_path } => {
            tracing::info!("Listening on {} (HTTPS, cert: {})", addr, cert_path);
            let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert_path, &key_path)
                .await
                .unwrap_or_else(|e| {
                    panic!("Failed to load TLS_CERT_PATH/TLS_KEY_PATH ({}, {}): {}", cert_path, key_path, e)
                });
            axum_server::bind_rustls(addr, tls_config)
                .serve(app.into_make_service())
                .await
                .expect("Failed to start HTTPS server");
        }
        TlsMode::SelfSigned => {
            let (cert_path, key_path) = ensure_self_signed_cert()
                .unwrap_or_else(|e| panic!("Failed to prepare self-signed certificate: {}", e));
            tracing::warn!(
                "TLS_SELF_SIGNED=true: serving HTTPS with a generated, dev-only self-signed \
                 certificate ({}) - never use this in production, nothing trusts it but a \
                 client explicitly configured to (see API_CA_CERT_PATH).",
                cert_path
            );
            let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert_path, &key_path)
                .await
                .expect("Failed to load the self-signed certificate this process just wrote");
            tracing::info!("Listening on {} (HTTPS, self-signed)", addr);
            axum_server::bind_rustls(addr, tls_config)
                .serve(app.into_make_service())
                .await
                .expect("Failed to start HTTPS server");
        }
    }
}

/// The directory `TlsMode::SelfSigned`'s certificate/key are generated
/// into and re-read from on every subsequent startup - relative to the
/// process's working directory, same as `robots.txt`/`assets/` are already
/// read at build time. Never committed (see `.gitignore`).
const SELF_SIGNED_TLS_DIR: &str = "tls-dev";

/// Load `TlsMode::SelfSigned`'s certificate/key from `SELF_SIGNED_TLS_DIR`,
/// generating and caching them there on first run. Reusing the same files
/// across restarts (rather than regenerating every time) means a
/// `SERVICE_MODE=ui` deployment's `API_CA_CERT_PATH` - pinned to this exact
/// certificate - keeps working across the API service's restarts, instead
/// of every restart silently invalidating it.
fn ensure_self_signed_cert() -> Result<(String, String), String> {
    let dir = std::path::Path::new(SELF_SIGNED_TLS_DIR);
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");

    if cert_path.exists() && key_path.exists() {
        tracing::info!("Reusing existing self-signed certificate at {}", dir.display());
        return Ok((path_to_string(&cert_path), path_to_string(&key_path)));
    }

    tracing::info!("Generating a new self-signed certificate at {}", dir.display());
    std::fs::create_dir_all(dir).map_err(|e| format!("Failed to create {}: {}", dir.display(), e))?;

    let subject_alt_names = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(subject_alt_names)
        .map_err(|e| format!("Failed to generate self-signed certificate: {}", e))?;

    std::fs::write(&cert_path, cert.pem())
        .map_err(|e| format!("Failed to write {}: {}", cert_path.display(), e))?;
    std::fs::write(&key_path, signing_key.serialize_pem())
        .map_err(|e| format!("Failed to write {}: {}", key_path.display(), e))?;

    // The private key is sensitive (if not especially so, given this is a
    // dev-only cert nothing production-trusts) - restrict it to the owner,
    // same as e.g. an SSH private key would be.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Failed to set permissions on {}: {}", key_path.display(), e))?;
    }

    Ok((path_to_string(&cert_path), path_to_string(&key_path)))
}

fn path_to_string(path: &std::path::Path) -> String {
    path.to_string_lossy().to_string()
}
