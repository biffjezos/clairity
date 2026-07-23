//! The public search UI, split out of `api` so it can be deployed as its
//! own service (`SERVICE_MODE=ui`) that fetches its data over HTTPS from an
//! `Api`-mode deployment instead of talking to Mongo/Qdrant directly - see
//! `config::ServiceMode`. The admin UI is not part of this module; it stays
//! in `api` and is only ever served alongside the JSON API
//! (`ServiceMode::All`/`Api`).

pub mod api_client;
pub mod pages;

use axum::Router;

use crate::api::SharedState;
use pages::{bootstrap_css_handler, bootstrap_js_handler, style_handler, ui_handler};

/// The public search-UI routes only: the landing/search page and its
/// static assets. Deliberately *not* included here:
/// - `/robots.txt` and `/health`, served by both `ServiceMode::Api` and
///   `ServiceMode::Ui` - see `api::common_routes`, which each mode's router
///   assembly (`api::api_router`/`main.rs`'s `Ui` branch) merges in
///   alongside this one, rather than duplicating those two routes here.
/// - `/api/link-check`, whose *implementation* differs by mode (the real
///   queueing handler in `All`/`Api`, a forwarder in `Ui` - see
///   `pages::link_check_forward_handler`) - wired up per-mode in `main.rs`
///   and `api::api_router` instead of living in this shared router.
pub fn ui_router() -> Router<SharedState> {
    Router::new()
        .route("/", axum::routing::get(ui_handler))
        .route("/bot", axum::routing::get(ui_handler))
        .route("/static/style.css", axum::routing::get(style_handler))
        .route("/static/bootstrap.min.css", axum::routing::get(bootstrap_css_handler))
        .route(
            "/static/bootstrap.bundle.min.js",
            axum::routing::get(bootstrap_js_handler),
        )
}
