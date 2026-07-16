//! HTTP request handlers for the Clairity API.

use axum::{
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    Json,
};

use crate::{
    api::SharedState,
    db::StoredPage,
    models::{AnalysisRequest, AnalysisResponse, AnalysisResult, DebugInfo},
    pipeline,
};

/// Health check handler.
pub async fn health_handler() -> impl IntoResponse {
    (StatusCode::OK, Json(serde_json::json!({"status": "ok"})))
}

/// Handler for the `/analyze` endpoint.
pub async fn analyze_handler(
    State(state): State<SharedState>,
    Json(mut request): Json<AnalysisRequest>,
) -> impl IntoResponse {
    // If this URL was already analyzed and stored, serve it from the cache
    // instead of paying for another LLM call.
    if !request.debug {
        if let (Some(url), Some(db)) = (&request.document.url, &state.db) {
            if let Ok(Some(cached)) = db.find_by_url(url).await {
                let result = AnalysisResult {
                    status: "success".to_string(),
                    result: cached.analysis,
                    debug: None,
                };
                return (StatusCode::OK, Json(AnalysisResponse::Success(Box::new(result))));
            }
        }
    }

    // Fetch content from URL if provided
    let mut discovered_links: Option<crate::preprocessing::links::LinkSet> = None;
    if let Some(url) = &request.document.url {
        match pipeline::fetch_url_content(url).await {
            Ok(fetched) => {
                request.document.text = fetched.content;
                if request.document.format.is_none() {
                    request.document.format = Some("html".to_string());
                }
                discovered_links = Some(fetched.links);
            }
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(AnalysisResponse::Error(
                        crate::models::AnalysisError::new(
                            format!("Failed to fetch URL: {}", e),
                            None,
                        ),
                    )),
                );
            }
        }
    }

    // Validate the request
    if request.document.text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(AnalysisResponse::Error(
                crate::models::AnalysisError::new(
                    "Document text cannot be empty",
                    None,
                ),
            )),
        );
    }

    let outcome = match pipeline::run_analysis(
        &state.config.llm,
        &request.document,
        &request.analysis,
        Some(request.processing.strip_markup.clone()),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AnalysisResponse::Error(
                    crate::models::AnalysisError::new(
                        e,
                        Some(format!(
                            "Backend: {:?}, Model: {}",
                            state.config.llm.backend_type, state.config.llm.model
                        )),
                    ),
                )),
            );
        }
    };

    let (internal_links, external_links) = discovered_links
        .map(|links| (links.internal, links.external))
        .unwrap_or_default();

    // Persist successful analyses of URL documents so they can be served from
    // the cache and found via search.
    if outcome.parse_error.is_none() {
        if let (Some(url), Some(db)) = (&request.document.url, &state.db) {
            let page = StoredPage::from_analysis(
                url.clone(),
                outcome.parsed.clone(),
                internal_links.clone(),
                external_links.clone(),
            );
            if let Err(e) = db.upsert(&page).await {
                eprintln!("Failed to store analysis for {}: {}", url, e);
            }
        }
    }

    // Feed discovered links into the crawl queue and mark this page as seen,
    // so the background crawler bot can pick them up later.
    if state.config.crawler.enabled {
        if let Some(url) = &request.document.url {
            state.crawl_queue.mark_seen(url);
            state.crawl_queue.enqueue_links(
                &internal_links,
                &external_links,
                state.config.crawler.scope,
            );
        }
    }

    let debug_info = if request.debug {
        Some(DebugInfo {
            llm_response: outcome.raw_response.clone(),
            parse_success: outcome.parse_error.is_none(),
            parse_error: outcome.parse_error.clone(),
        })
    } else {
        None
    };

    let result = AnalysisResult {
        status: "success".to_string(),
        result: outcome.parsed,
        debug: debug_info,
    };

    (StatusCode::OK, Json(AnalysisResponse::Success(Box::new(result))))
}
