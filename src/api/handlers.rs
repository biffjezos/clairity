//! HTTP request handlers for the Clairity API.

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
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
    let settings = if let Some(db) = &state.db {
        db.load_settings().await.unwrap_or_default()
    } else {
        crate::db::Settings::default()
    };
    let (indexed_count, max_indexed_pages) = if let Some(db) = &state.db {
        let max_indexed_pages = if settings.max_indexed_pages > 0 {
            settings.max_indexed_pages
        } else {
            state.config.crawler.max_indexed_pages
        };
        (db.count().await.ok(), max_indexed_pages)
    } else {
        (None, state.config.crawler.max_indexed_pages)
    };

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "crawler_enabled": state.config.crawler.enabled,
            "database_configured": state.db.is_some(),
            "queue_len": state.crawl_queue.queue_len(),
            "seen_len": state.crawl_queue.seen_len(),
            "indexed_count": indexed_count,
            "max_indexed_pages": max_indexed_pages,
            "scope": format!("{:?}", crate::config::effective_scope(&settings, &state.config.crawler)).to_lowercase(),
            "interval_secs": state.config.crawler.interval_secs,
        })),
    )
}

/// Extract the client's IP for per-IP rate limiting - the token-issuance
/// limit here, and the admin login throttle (see
/// `admin::admin_login_handler`), which reuses this rather than
/// duplicating the extraction logic.
///
/// Takes the *last* entry of `X-Forwarded-For`, not the first. The header
/// is a comma-separated hop chain, and a proxy is only ever supposed to
/// *append* to it, not rewrite what's already there - which means the
/// first entry is whatever the original client claimed (nothing stops a
/// request from arriving with `X-Forwarded-For: 1.1.1.1` already set before
/// it ever reaches Railway's edge proxy), while the *last* entry is the one
/// hop appended by that trusted proxy itself, reflecting the actual
/// connecting IP it saw. Trusting the first entry - the previous behavior -
/// let any client trivially defeat the per-IP limit by sending a different
/// fake first hop on every request; the last entry is the one link in the
/// chain a client can't forge.
pub(crate) fn client_id(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next_back())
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

    if !crate::api::middleware::origin_allowed(&headers, &state.config.auth.allowed_origin) {
        return (
            StatusCode::FORBIDDEN,
            Json(AnalysisResponse::Error(AnalysisError::new(
                "Origin not allowed",
                None,
            ))),
        )
            .into_response();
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

    // Only a non-empty query is an actual search. Empty requests (including
    // accidental calls from an unsubmitted search form) must not inflate the
    // admin dashboard's search counter.
    state.stats.search_requests.fetch_add(1, Ordering::Relaxed);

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
    let settings = db.load_settings().await.unwrap_or_default();

    match pipeline::hybrid_search(db, state.semantic.as_ref(), &settings, query, limit as usize).await {
        Ok(scored_pages) => {
            let results: Vec<SearchResult> = scored_pages
                .into_iter()
                .take(limit as usize)
                .map(|scored| scored.page)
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
                    tracing::warn!("Failed to delete Qdrant point for {}: {}", params.url, e);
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
/// clicks through to a result. Doesn't check anything itself - it just
/// queues the URL onto `state.verify_queue`, deduplicated, for the crawler
/// bot's next tick(s) to actually `HEAD`-check and prune if it's confirmed
/// dead (see `pipeline::verify_and_prune_if_dead`). Kept this cheap and
/// synchronous-free deliberately: this is an unauthenticated endpoint
/// reachable by any searcher's browser on every click, so it shouldn't be
/// the thing making an outbound network call, and repeated clicks (or
/// deliberate hammering) on the same URL can't grow the queue past one
/// pending entry for it.
///
/// Always responds `204 No Content` - `sendBeacon` doesn't read it.
pub async fn link_check_handler(
    State(state): State<SharedState>,
    Query(params): Query<crate::models::LinkCheckQuery>,
) -> impl IntoResponse {
    if state.db.is_some() {
        state.verify_queue.enqueue(&params.url);
    }
    StatusCode::NO_CONTENT
}

/// Handler for `GET /api/ui/page-data`: the exact page data the search
/// UI's own `GET /` handler renders (see `ui::pages::ui_handler`), as JSON
/// - what a `SERVICE_MODE=ui` deployment fetches over HTTPS instead of
/// calling `ui::pages::build_page_data` directly, since that process has no
/// `state.db`/`state.semantic` to call it with. Routed inside
/// `api_protected` (see `api::api_router`), so `API_AUTH_ENABLED`/
/// `SERVICE_API_KEY` gate this the same as every other JSON API route.
///
/// `is_admin` is always `false` here - a deliberate, known limitation of
/// the split deployment: the admin session cookie is set on (and only ever
/// checked against) the API host, never the UI host a split-mode visitor
/// actually talks to, so this endpoint has no way to recognize an admin
/// caller at all. In practice that just means `UiResult.admin_score` is
/// never populated for a `SERVICE_MODE=ui` visitor - those badges only ever
/// appear in `SERVICE_MODE=all`, where one process serves both the admin
/// session and the search page.
pub async fn ui_page_data_handler(
    State(state): State<SharedState>,
    Query(params): Query<crate::ui::pages::UiQuery>,
) -> impl IntoResponse {
    let data = crate::ui::pages::build_page_data(&state, &params, false).await;
    (StatusCode::OK, Json(data))
}

/// Handler for the `/analyze` endpoint.
pub async fn analyze_handler(
    State(state): State<SharedState>,
    Json(mut request): Json<AnalysisRequest>,
) -> impl IntoResponse {
    state.stats.analyze_requests.fetch_add(1, Ordering::Relaxed);

    // `/api/analyze` always needs an LLM backend - `config.llm` is only
    // `None` in `ServiceMode::Ui`, and this route isn't even mounted there
    // (see `api::api_router`, only reachable in `All`/`Api`). This guard is
    // just cheap insurance against that assumption ever being wrong (a
    // future routing change, a test that builds the router directly), not
    // something expected to fire in practice.
    let Some(llm_config) = state.config.llm.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(AnalysisResponse::Error(crate::models::AnalysisError::new(
                "Analysis is not available on this instance (SERVICE_MODE does not include an LLM backend)",
                None,
            ))),
        );
    };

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
                    .push(event_subject.as_str(), "fetch failed", Some(e.to_string()));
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

        let non_html_extensions = if let Some(db) = &state.db {
            db.load_settings().await.unwrap_or_default().non_html_extensions
        } else {
            crate::db::Settings::default().non_html_extensions
        };
        match pipeline::process_html_blocking(fetched_html, non_html_extensions).await {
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

    let mut cleaned_document = pipeline::preprocess_document_blocking(
        request.document.clone(),
        Some(request.processing.strip_markup.clone()),
    )
    .await;

    let mut settings = if let Some(db) = &state.db {
        db.load_settings().await.unwrap_or_default()
    } else {
        crate::db::Settings::default()
    };

    let word_count = cleaned_document.text.split_whitespace().count();
    // See `Settings::max_content_words_mode` - "adaptive" has no meaningful
    // "defer and retry" here (unlike the crawler, there's no queue to
    // requeue an on-demand request into), so exceeding the pooled
    // allowance is treated the same as a rejection under "fixed": reject
    // with 413 rather than truncating, since `oversized_document_action`
    // doesn't apply in adaptive mode.
    let max_words_mode = settings.max_content_words_mode.clone();
    let effective_allowance = match max_words_mode.as_str() {
        "off" => 0,
        "adaptive" => {
            let indexed_count = if let Some(db) = &state.db {
                db.count_usable().await.unwrap_or(0)
            } else {
                0
            };
            pipeline::adaptive_allowance(settings.max_content_words, settings.adaptive_word_pool, indexed_count)
        }
        _ => settings.max_content_words,
    };

    if pipeline::exceeds_word_limit(word_count, effective_allowance) {
        if max_words_mode != "adaptive" && settings.oversized_document_action == "truncate" {
            state.events.push(
                event_subject.as_str(),
                "truncated for size",
                Some(format!("{} words -> {}", word_count, effective_allowance)),
            );
            cleaned_document.text =
                pipeline::truncate_to_word_limit(&cleaned_document.text, effective_allowance);
        } else {
            state.events.push(
                event_subject.as_str(),
                "rejected: oversized document",
                Some(format!("{} words > max {}", word_count, effective_allowance)),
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
                    tracing::warn!("Failed to store oversized page {}: {}", url, e);
                }
            }

            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(AnalysisResponse::Error(AnalysisError::new(
                    format!(
                        "Document has {} words, exceeding the current limit of {}. Analysis was skipped rather than run on a partial document - configure this in /admin/crawler.",
                        word_count, effective_allowance
                    ),
                    None,
                ))),
            );
        }
    }

    if max_words_mode == "adaptive" {
        if let Some(db) = &state.db {
            settings.adaptive_word_pool =
                pipeline::update_adaptive_pool(settings.adaptive_word_pool, settings.max_content_words, word_count);
            if let Err(e) = db.save_settings(&settings).await {
                tracing::warn!("Failed to persist adaptive word pool: {}", e);
            }
        }
    }

    state.events.push(event_subject.as_str(), "analyzing", None);
    let analysis_config = crate::models::AnalysisConfig {
        detect_aggregator_pages: matches!(settings.near_duplicate_detection.as_str(), "llm" | "both"),
        document_types: settings.document_types.clone(),
        ..request.analysis.clone()
    };
    let outcome = match pipeline::run_analysis_with_store(
        state.db.as_ref(),
        &llm_config,
        &cleaned_document,
        &analysis_config,
        settings.llm_prompt_caching_enabled,
    )
    .await
    {
        Ok(outcome) => {
            state.stats.record_llm_usage(outcome.usage.as_ref());
            state.stats.words_analyzed.fetch_add(word_count as u64, Ordering::Relaxed);
            outcome
        }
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
                            llm_config.backend_type, llm_config.model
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
            let mut page = StoredPage::from_analysis(
                url.clone(),
                outcome.parsed.clone(),
                internal_links.clone(),
                external_links.clone(),
                &settings,
            );
            page.word_count = Some(word_count);
            page.reasoning_model = Some(llm_config.model.clone());
            if let Some(reason) =
                pipeline::near_duplicate_reason(Some(db), state.semantic.as_ref(), &page, &settings).await
            {
                state.events.push(event_subject.as_str(), "downgraded: near-duplicate", Some(reason));
                page.status = crate::db::STATUS_LINK_ONLY.to_string();
            }
            if let Some(reason) = pipeline::quality_floor_reason(&page, &settings) {
                state.events.push(event_subject.as_str(), "downgraded: below quality floor", Some(reason));
                page.status = crate::db::STATUS_LINK_ONLY.to_string();
            }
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
                                    tracing::warn!("Failed to embed {}: {}", url, e);
                                    state.events.push(event_subject.as_str(), "embedding failed", Some(e));
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to store analysis for {}: {}", url, e);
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
            let report = state.crawl_queue.enqueue_links(
                &internal_links,
                &external_links,
                crate::config::effective_scope(&settings, &state.config.crawler),
                settings.max_queue_size,
                settings.max_queue_domains,
            );
            // Same reasoning as the crawler's own distribute_links: a
            // queue-full drop would otherwise vanish with no trace and no
            // dedup - store a link_only stub for each one instead. Gated by
            // `Settings::store_overflow_stubs` (`true` = today's behavior) -
            // see that field's doc comment for the tradeoff of turning it off.
            if settings.store_overflow_stubs {
                if let Some(db) = &state.db {
                    for dropped_url in &report.dropped_queue_full_urls {
                        if let Err(e) = db.store_link_stub_if_new(dropped_url).await {
                            tracing::warn!("Failed to store link stub for {}: {}", dropped_url, e);
                        }
                    }
                }
            }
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

#[cfg(test)]
mod client_id_tests {
    use super::*;

    fn headers_with_xff(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", value.parse().unwrap());
        headers
    }

    #[test]
    fn takes_the_last_hop_not_the_first() {
        // The last entry is the one appended by the trusted edge proxy; a
        // client sending its own request can put anything it likes in the
        // earlier entries (here, a spoofed "1.1.1.1"), but not append
        // anything *after* the proxy's own hop.
        let headers = headers_with_xff("1.1.1.1, 203.0.113.9");
        assert_eq!(client_id(&headers), "203.0.113.9");
    }

    #[test]
    fn single_hop_is_used_as_is() {
        let headers = headers_with_xff("203.0.113.9");
        assert_eq!(client_id(&headers), "203.0.113.9");
    }

    #[test]
    fn trims_whitespace_around_the_last_hop() {
        let headers = headers_with_xff("1.1.1.1,  203.0.113.9 ");
        assert_eq!(client_id(&headers), "203.0.113.9");
    }

    #[test]
    fn falls_back_to_unknown_when_header_is_absent() {
        let headers = HeaderMap::new();
        assert_eq!(client_id(&headers), "unknown");
    }

    #[test]
    fn falls_back_to_unknown_when_header_is_empty() {
        let headers = headers_with_xff("");
        assert_eq!(client_id(&headers), "unknown");
    }
}
