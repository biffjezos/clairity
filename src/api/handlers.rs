//! HTTP request handlers for the Clairity API.

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use std::sync::atomic::Ordering;

use crate::{
    api::SharedState,
    auth::IssueError,
    db::StoredPage,
    models::{
        AnalysisError, AnalysisRequest, AnalysisResponse, AnalysisResult, DebugInfo,
        DeletePageQuery, PageOverview, PagesQuery, PagesResponse, SearchQuery, SearchResponse,
        SearchResult,
    },
    pipeline,
};

/// Health check handler.
pub async fn health_handler() -> impl IntoResponse {
    (StatusCode::OK, Json(serde_json::json!({"status": "ok"})))
}

/// Handler for the `GET /crawler/status` endpoint: reports whether the
/// crawler is enabled and its current in-memory queue/seen-list sizes, so
/// it's possible to verify the bot is actually doing something instead of
/// guessing from the outside.
pub async fn crawler_status_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let indexed_count = if let Some(db) = &state.db {
        db.count().await.ok()
    } else {
        None
    };

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "crawler_enabled": state.config.crawler.enabled,
            "database_configured": state.db.is_some(),
            "queue_len": state.crawl_queue.queue_len(),
            "seen_len": state.crawl_queue.seen_len(),
            "indexed_count": indexed_count,
            "max_indexed_pages": state.config.crawler.max_indexed_pages,
            "scope": format!("{:?}", state.config.crawler.scope).to_lowercase(),
            "interval_secs": state.config.crawler.interval_secs,
        })),
    )
}

/// Extract the client's IP for the token-issuance rate limit. Prefers
/// `X-Forwarded-For` (Railway and most reverse proxies set this), falling
/// back to a shared "unknown" bucket if it's absent.
fn client_id(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Handler for the `POST /api/token` endpoint: issues a short-lived bearer
/// token for calling `/analyze` and `/search`.
pub async fn token_handler(State(state): State<SharedState>, headers: HeaderMap) -> impl IntoResponse {
    if !state.config.auth.enabled {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(AnalysisResponse::Error(AnalysisError::new(
                "API authentication is not enabled",
                None,
            ))),
        )
            .into_response();
    }

    if let Some(allowed_origin) = &state.config.auth.allowed_origin {
        if let Some(origin) = headers.get(header::ORIGIN) {
            match origin.to_str() {
                Ok(origin_str) if origin_str == allowed_origin => {}
                _ => {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(AnalysisResponse::Error(AnalysisError::new(
                            "Origin not allowed",
                            None,
                        ))),
                    )
                        .into_response()
                }
            }
        }
    }

    let client_id = client_id(&headers);

    match state.auth.issue(
        &client_id,
        state.config.auth.token_ttl_secs,
        state.config.auth.max_tokens_per_ip,
        state.config.auth.quota_window_secs,
    ) {
        Ok((token, expires_in)) => {
            state.stats.tokens_issued.fetch_add(1, Ordering::Relaxed);
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "access_token": token,
                    "token_type": "Bearer",
                    "expires_in": expires_in,
                })),
            )
                .into_response()
        }
        Err(IssueError::RateLimited) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(AnalysisResponse::Error(AnalysisError::new(
                "Too many tokens issued for this client; try again later",
                None,
            ))),
        )
            .into_response(),
    }
}

/// Pull a short, human-scannable quality signal out of a document's own
/// self-reported limitations/warnings, so search results can show it
/// without the caller having to load the full analysis.
fn caveats_from_analysis(analysis: &crate::models::DocumentAnalysis) -> Vec<String> {
    analysis
        .limitations
        .iter()
        .chain(analysis.meta.warnings.iter())
        .take(3)
        .cloned()
        .collect()
}

/// Handler for the `GET /search` endpoint.
pub async fn search_handler(
    State(state): State<SharedState>,
    Query(params): Query<SearchQuery>,
) -> impl IntoResponse {
    state.stats.search_requests.fetch_add(1, Ordering::Relaxed);

    let query = params.q.trim();
    if query.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(AnalysisResponse::Error(crate::models::AnalysisError::new(
                "Query parameter 'q' cannot be empty",
                None,
            ))),
        )
            .into_response();
    }

    let Some(db) = &state.db else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(AnalysisResponse::Error(crate::models::AnalysisError::new(
                "Search is not available: no database configured",
                None,
            ))),
        )
            .into_response();
    };

    let limit = params.limit.unwrap_or(10).clamp(1, 50);

    match pipeline::hybrid_search(db, state.semantic.as_ref(), query, limit as usize).await {
        Ok(pages) => {
            let results: Vec<SearchResult> = pages
                .into_iter()
                .take(limit as usize)
                .map(|page| SearchResult {
                    caveats: caveats_from_analysis(&page.analysis),
                    authors: page.analysis.entities.authors.clone(),
                    url: page.url,
                    title: page.title,
                    summary: page.summary,
                    r#type: page.r#type,
                    topic: page.topic,
                    stance: page.analysis.stance.clone(),
                    confidence: page.analysis.confidence,
                })
                .collect();

            let response = SearchResponse {
                status: "success".to_string(),
                query: query.to_string(),
                count: results.len(),
                results,
            };

            (StatusCode::OK, Json(response)).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(AnalysisResponse::Error(crate::models::AnalysisError::new(
                format!("Search failed: {}", e),
                None,
            ))),
        )
            .into_response(),
    }
}

/// Handler for the `GET /pages` endpoint: a browsable overview of every
/// indexed page, most recently fetched first (no search query needed).
pub async fn pages_handler(
    State(state): State<SharedState>,
    Query(params): Query<PagesQuery>,
) -> impl IntoResponse {
    let Some(db) = &state.db else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(AnalysisResponse::Error(AnalysisError::new(
                "Page overview is not available: no database configured",
                None,
            ))),
        )
            .into_response();
    };

    let limit = params.limit.unwrap_or(20).clamp(1, 100);
    let offset = params.offset.unwrap_or(0);

    match db.list_pages(limit, offset).await {
        Ok(pages) => {
            let pages: Vec<PageOverview> = pages
                .into_iter()
                .map(|page| PageOverview {
                    caveats: caveats_from_analysis(&page.analysis),
                    authors: page.analysis.entities.authors.clone(),
                    url: page.url,
                    title: page.title,
                    summary: page.summary,
                    r#type: page.r#type,
                    topic: page.topic,
                    stance: page.analysis.stance.clone(),
                    confidence: page.analysis.confidence,
                    status: page.status,
                    fetched_at: page.fetched_at,
                })
                .collect();

            let response = PagesResponse {
                status: "success".to_string(),
                count: pages.len(),
                pages,
            };

            (StatusCode::OK, Json(response)).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(AnalysisResponse::Error(AnalysisError::new(
                format!("Failed to list pages: {}", e),
                None,
            ))),
        )
            .into_response(),
    }
}

/// Handler for the `DELETE /pages` endpoint: removes a single indexed page
/// by exact URL. Useful for cleaning up junk that shouldn't have been
/// crawled (e.g. infrastructure-injected links like Cloudflare's `/cdn-cgi/`).
pub async fn delete_page_handler(
    State(state): State<SharedState>,
    Query(params): Query<DeletePageQuery>,
) -> impl IntoResponse {
    let Some(db) = &state.db else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(AnalysisResponse::Error(AnalysisError::new(
                "Cannot delete: no database configured",
                None,
            ))),
        )
            .into_response();
    };

    match db.delete_by_url(&params.url).await {
        Ok(true) => {
            if let Some(semantic) = &state.semantic {
                if let Err(e) = semantic.qdrant.delete_point(&params.url).await {
                    eprintln!("Failed to delete Qdrant point for {}: {}", params.url, e);
                }
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({"status": "success", "deleted": params.url})),
            )
                .into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(AnalysisResponse::Error(AnalysisError::new(
                "No indexed page found with that URL",
                None,
            ))),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(AnalysisResponse::Error(AnalysisError::new(
                format!("Failed to delete page: {}", e),
                None,
            ))),
        )
            .into_response(),
    }
}

/// Handler for the `POST /api/link-check` endpoint: fired (via
/// `navigator.sendBeacon`, see `templates/index.hbs`) when a searcher
/// clicks through to a result. Confirms with a `HEAD` request whether the
/// target is actually still there, and if it's confirmed gone, removes it
/// from the index and scrubs it from every other page's link lists so it
/// stops being rediscovered and re-queued by the crawler.
///
/// Always responds `204 No Content` regardless of outcome -
/// `sendBeacon` doesn't read the response, and there's no reason to leak
/// whether a given URL was indexed to an unauthenticated caller.
///
/// Only ever checks a URL already present in the index - never an
/// arbitrary caller-supplied one - so this can't be used to make the
/// server issue HEAD requests to attacker-chosen targets.
pub async fn link_check_handler(
    State(state): State<SharedState>,
    Query(params): Query<crate::models::LinkCheckQuery>,
) -> impl IntoResponse {
    let Some(db) = &state.db else {
        return StatusCode::NO_CONTENT;
    };

    if !matches!(db.find_by_url(&params.url).await, Ok(Some(_))) {
        return StatusCode::NO_CONTENT;
    }

    if pipeline::is_reachable(&params.url).await {
        return StatusCode::NO_CONTENT;
    }

    if let Err(e) = db.delete_by_url(&params.url).await {
        eprintln!("Link-check: failed to delete {}: {}", params.url, e);
    }
    if let Err(e) = db.scrub_links_to(&params.url).await {
        eprintln!("Link-check: failed to scrub links to {}: {}", params.url, e);
    }
    if let Some(semantic) = &state.semantic {
        if let Err(e) = semantic.qdrant.delete_point(&params.url).await {
            eprintln!("Link-check: failed to delete Qdrant point for {}: {}", params.url, e);
        }
    }
    state.crawl_queue.mark_seen(&params.url);
    state.events.push(&params.url, "removed: dead link (confirmed via HEAD)", None);

    StatusCode::NO_CONTENT
}

/// Handler for the `/analyze` endpoint.
pub async fn analyze_handler(
    State(state): State<SharedState>,
    Json(mut request): Json<AnalysisRequest>,
) -> impl IntoResponse {
    state.stats.analyze_requests.fetch_add(1, Ordering::Relaxed);

    // Normalize the URL before it's used as an identity key anywhere
    // (cache lookup, storage, crawl-queue seen-marking) - otherwise
    // cosmetic differences like a duplicate trailing slash produce
    // duplicate index entries for the same page.
    if let Some(url) = &request.document.url {
        if let Ok(parsed) = url::Url::parse(url) {
            request.document.url = Some(
                crate::preprocessing::links::normalize_url(&parsed).to_string(),
            );
        }
    }

    let event_subject = request
        .document
        .url
        .clone()
        .unwrap_or_else(|| "(inline text)".to_string());
    state.events.push(event_subject.as_str(), "received request", None);

    // If this URL was already analyzed and stored, serve it from the cache
    // instead of paying for another LLM call.
    if !request.debug {
        if let (Some(url), Some(db)) = (&request.document.url, &state.db) {
            if let Ok(Some(cached)) = db.find_by_url(url).await {
                state.events.push(event_subject.as_str(), "served from cache", None);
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
        state.events.push(event_subject.as_str(), "fetching page", None);
        let fetched_html = match pipeline::fetch_html(url).await {
            Ok(f) => f,
            Err(e) => {
                state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
                state
                    .events
                    .push(event_subject.as_str(), "fetch failed", Some(e.clone()));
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
        };
        state.events.push(
            event_subject.as_str(),
            "fetched page",
            Some(format!(
                "{} words",
                fetched_html.html.split_whitespace().count()
            )),
        );

        match pipeline::process_html(&fetched_html) {
            Ok(fetched) => {
                state.events.push(
                    event_subject.as_str(),
                    "extracted content",
                    Some(format!("{} words", fetched.content.split_whitespace().count())),
                );
                request.document.text = fetched.content;
                if request.document.format.is_none() {
                    request.document.format = Some("html".to_string());
                }
                // Use the post-redirect, normalized URL as the identity key
                // from here on, so a requested URL that redirects to an
                // already-canonical page doesn't create a second index entry.
                request.document.url = Some(fetched.final_url.clone());
                discovered_links = Some(fetched.links);
            }
            Err(e) => {
                state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
                state.events.push(
                    event_subject.as_str(),
                    "content extraction failed",
                    Some(e.clone()),
                );
                return (
                    StatusCode::BAD_REQUEST,
                    Json(AnalysisResponse::Error(
                        crate::models::AnalysisError::new(
                            format!("Failed to extract content: {}", e),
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

    let mut cleaned_document = pipeline::preprocess_document(
        &request.document,
        Some(request.processing.strip_markup.clone()),
    );

    let settings = if let Some(db) = &state.db {
        db.load_settings().await.unwrap_or_default()
    } else {
        crate::db::Settings::default()
    };

    let word_count = cleaned_document.text.split_whitespace().count();
    if pipeline::exceeds_word_limit(word_count, settings.max_content_words) {
        if settings.oversized_document_action == "truncate" {
            state.events.push(
                event_subject.as_str(),
                "truncated for size",
                Some(format!("{} words -> {}", word_count, settings.max_content_words)),
            );
            cleaned_document.text =
                pipeline::truncate_to_word_limit(&cleaned_document.text, settings.max_content_words);
        } else {
            state.events.push(
                event_subject.as_str(),
                "rejected: oversized document",
                Some(format!("{} words > max {}", word_count, settings.max_content_words)),
            );

            // Still store a link_only stub keyed by URL (if there is one),
            // so a repeat request for the same oversized URL is served
            // from that record instead of re-fetching and re-rejecting it
            // every time - same reasoning as the crawler's own handling.
            if let (Some(url), Some(db)) = (&request.document.url, &state.db) {
                let (internal_links, external_links) = discovered_links
                    .as_ref()
                    .map(|links| (links.internal.clone(), links.external.clone()))
                    .unwrap_or_default();
                let page = StoredPage::from_analysis(
                    url.clone(),
                    crate::models::DocumentAnalysis::default(),
                    internal_links,
                    external_links,
                    &settings,
                );
                if let Err(e) = db.upsert(&page).await {
                    eprintln!("Failed to store oversized page {}: {}", url, e);
                }
            }

            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(AnalysisResponse::Error(AnalysisError::new(
                    format!(
                        "Document has {} words, exceeding the configured limit of {}. Analysis was skipped rather than run on a partial document - configure this in /admin/settings.",
                        word_count, settings.max_content_words
                    ),
                    None,
                ))),
            );
        }
    }

    state.events.push(event_subject.as_str(), "analyzing", None);
    let outcome = match pipeline::run_analysis(&state.config.llm, &cleaned_document, &request.analysis)
        .await
    {
        Ok(outcome) => outcome,
        Err(e) => {
            state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
            state
                .events
                .push(event_subject.as_str(), "analysis failed", Some(e.clone()));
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

    if let Some(parse_error) = &outcome.parse_error {
        state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
        state
            .events
            .push(event_subject.as_str(), "received analysis: parse failed", Some(parse_error.clone()));
    } else {
        state
            .events
            .push(event_subject.as_str(), "received analysis", None);
    }

    let (internal_links, external_links) = discovered_links
        .map(|links| (links.internal, links.external))
        .unwrap_or_default();

    // Persist successful analyses of URL documents so they can be served from
    // the cache and found via search.
    if outcome.parse_error.is_none() {
        if let (Some(url), Some(db)) = (&request.document.url, &state.db) {
            let settings = db.load_settings().await.unwrap_or_default();
            let page = StoredPage::from_analysis(
                url.clone(),
                outcome.parsed.clone(),
                internal_links.clone(),
                external_links.clone(),
                &settings,
            );
            match db.upsert(&page).await {
                Ok(()) => {
                    state.stats.pages_indexed.fetch_add(1, Ordering::Relaxed);
                    state.events.push(event_subject.as_str(), "stored in db", None);

                    if page.status == crate::db::STATUS_INDEXED {
                        if let Some(semantic) = &state.semantic {
                            match pipeline::embed_and_index(semantic, &page).await {
                                Ok(()) => state.events.push(
                                    event_subject.as_str(),
                                    "embedded for semantic search",
                                    None,
                                ),
                                Err(e) => {
                                    eprintln!("Failed to embed {}: {}", url, e);
                                    state.events.push(event_subject.as_str(), "embedding failed", Some(e));
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Failed to store analysis for {}: {}", url, e);
                    state
                        .events
                        .push(event_subject.as_str(), "store failed", Some(e));
                }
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
