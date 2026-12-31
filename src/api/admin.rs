//! Admin area: an operational overview page and a live server-sent-events
//! feed of what the analysis pipeline is doing. Gated by
//! `middleware::require_admin_auth` (a session cookie obtained via
//! `/admin/login`) at the router level - handlers here don't re-check auth
//! themselves, except the login/logout handlers, which are what auth is
//! checked against.

use std::convert::Infallible;

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        Html, IntoResponse, Redirect,
    },
    Form,
};
use serde::Deserialize;
use tokio_stream::{wrappers::BroadcastStream, Stream, StreamExt};

use crate::api::handlers::client_id;
use crate::api::SharedState;
use crate::auth::constant_time_eq;
use crate::pipeline;
use mongodb::bson::doc;

/// `GET /admin/login`: render the login form. 404s if the admin area isn't
/// configured, same as every other admin route.
pub async fn admin_login_page_handler(State(state): State<SharedState>) -> impl IntoResponse {
    if state.config.admin.is_none() {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }

    render_login_page(&state, false)
}

/// Form body for `/admin/login`.
#[derive(Debug, Deserialize)]
pub struct LoginForm {
    pub email: String,
    pub token: String,
}

/// `POST /admin/login`: check credentials against ADMIN_EMAIL/ADMIN_TOKEN;
/// on success, issue a session and set it as a cookie, then redirect to
/// `/admin`. On failure, re-render the login form with an error - a plain
/// page reload, not a stuck browser-native auth prompt.
///
/// Throttled per client IP (see `AdminSessions::is_login_throttled`) before
/// any credential check happens - `/admin/login` has no other gate in front
/// of it (it's the login page itself), so without this it's an open,
/// unauthenticated brute-force target for the admin token.
pub async fn admin_login_handler(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> impl IntoResponse {
    let Some(admin) = &state.config.admin else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };

    let client = client_id(&headers);
    if state.admin_sessions.is_login_throttled(&client) {
        return render_login_page_with_status(&state, true, StatusCode::TOO_MANY_REQUESTS);
    }

    // Both sides are always compared - `&`, not `&&` - even though nothing
    // here is lazily evaluated either way (both booleans are already fully
    // computed before this line runs): kept as `&` so a future edit can't
    // accidentally reintroduce a short-circuiting `&&` between them without
    // it standing out as the odd one out.
    let email_ok = constant_time_eq(&form.email, &admin.email);
    let token_ok = constant_time_eq(&form.token, &admin.token);
    if email_ok & token_ok {
        let session_token = state.admin_sessions.issue();
        let cookie = format!(
            "{}={}; Path=/; HttpOnly; SameSite=Lax; Secure; Max-Age=86400",
            crate::admin::SESSION_COOKIE,
            session_token
        );
        // NOTE: don't wrap this in an explicit StatusCode - doing so
        // overrides Redirect::to's own 303 status with whatever's given,
        // silently turning the redirect into a 200 with an empty body (a
        // blank page, no navigation) while still carrying a Location
        // header the browser then ignores because it's not a 3xx response.
        return ([(header::SET_COOKIE, cookie)], Redirect::to("/admin")).into_response();
    }

    state.admin_sessions.record_login_failure(&client);
    render_login_page(&state, true)
}

/// `GET /admin/logout`: invalidate the session (if any) and clear the
/// cookie. Not gated by `require_admin_auth` - logging out shouldn't
/// require being logged in, and clearing an already-invalid cookie is
/// harmless.
pub async fn admin_logout_handler(State(state): State<SharedState>, headers: HeaderMap) -> impl IntoResponse {
    if let Some(token) = crate::admin::session_token_from_cookie(&headers) {
        state.admin_sessions.revoke(&token);
    }
    let cookie = format!(
        "{}=; Path=/; HttpOnly; SameSite=Lax; Secure; Max-Age=0",
        crate::admin::SESSION_COOKIE
    );
    (
        [(header::SET_COOKIE, cookie)],
        Redirect::to("/admin/login"),
    )
}

fn render_login_page(state: &SharedState, error: bool) -> axum::response::Response {
    let status = if error { StatusCode::UNAUTHORIZED } else { StatusCode::OK };
    render_login_page_with_status(state, error, status)
}

/// Same as `render_login_page`, but with an explicit status - lets
/// `admin_login_handler` render the same error form with a `429` when the
/// login throttle trips, instead of the `401` a bad credential guess gets.
fn render_login_page_with_status(state: &SharedState, error: bool, status: StatusCode) -> axum::response::Response {
    let data = serde_json::json!({
        "error": error,
        "git_commit": state.config.git_commit,
    });
    match state.templates.render("admin_login", &data) {
        Ok(html) => (status, Html(html)).into_response(),
        Err(e) => {
            tracing::error!("Admin login template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// `GET /admin`: a snapshot of database/crawler state, request counters,
/// recently indexed pages, and recent pipeline events.
/// The numeric/status fields on `/admin` that change on every crawl tick -
/// counts, queue lengths, pause state - as opposed to `recent_pages`/
/// `recent_events`/`git_commit`, which are either page-load-only or already
/// have their own live update mechanism (the event-log SSE stream). Shared
/// by the initial page render (`admin_overview_handler`) and the polling
/// JSON endpoint (`admin_overview_stats_handler`) so the two can't drift -
/// the whole reason the polling endpoint exists is that this handler's own
/// numbers used to go stale the moment the page stopped being reloaded.
async fn overview_stats_json(state: &SharedState) -> serde_json::Value {
    let stats = state.stats.snapshot();

    let (
        db_configured,
        total_document_count,
        usable_document_count,
        count_usable_only,
        max_indexed_pages,
        min_content_words,
        batch_processing_enabled,
        llm_max_budget_usd,
        spent_so_far,
        llm_daily_budget_usd,
        daily_spent_so_far,
        crawler_scope,
    ) = if let Some(db) = &state.db {
        let total = db.count().await.unwrap_or(0);
        let usable = db.count_usable().await.unwrap_or(0);
        let settings = db.load_settings().await.unwrap_or_default();
        let crawler_scope = crate::config::effective_scope(&settings, &state.config.crawler);
        let max_indexed_pages = if settings.max_indexed_pages > 0 {
            settings.max_indexed_pages
        } else {
            state.config.crawler.max_indexed_pages
        };
        let min_content_words = if settings.min_content_words > 0 {
            settings.min_content_words
        } else {
            state.config.crawler.min_content_words
        };
        let spent_so_far = stats.llm_cost_usd_since(
            settings.llm_budget_baseline_prompt_tokens,
            settings.llm_budget_baseline_completion_tokens,
            settings.llm_budget_baseline_cached_tokens,
            settings.llm_price_per_million_input_tokens,
            settings.llm_price_per_million_output_tokens,
        );
        // Read-only display of today's spend, computed the same way
        // `crawler::bot::run_one_tick` does (see `Settings::daily_budget_gate`) -
        // this handler never mutates/persists the baseline itself (that only
        // happens on an actual crawler tick), so a stale (not-yet-rolled)
        // baseline here just means "today's spend since whenever it last
        // rolled," same live-computed-not-stored spirit as `spent_so_far`.
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let daily_spent_so_far = settings.daily_budget_gate(&stats, &today).day_spend_usd;
        (
            true,
            Some(total),
            Some(usable),
            settings.count_usable_only,
            max_indexed_pages,
            min_content_words,
            settings.batch_processing_enabled,
            settings.llm_max_budget_usd,
            spent_so_far,
            settings.llm_daily_budget_usd,
            daily_spent_so_far,
            crawler_scope,
        )
    } else {
        (
            false,
            None,
            None,
            false,
            state.config.crawler.max_indexed_pages,
            state.config.crawler.min_content_words,
            false,
            0.0,
            0.0,
            0.0,
            0.0,
            state.config.crawler.scope,
        )
    };

    serde_json::json!({
        "db_configured": db_configured,
        "total_document_count": total_document_count,
        "usable_document_count": usable_document_count,
        "count_usable_only": count_usable_only,
        "crawler_enabled": state.config.crawler.enabled,
        // Deliberately just `is_paused()`, not OR'd with `is_at_index_limit()` -
        // this field alone decides which button the template shows
        // (Pause vs. Resume). Conflating the two meant that whenever the
        // crawler was blocked by the index cap (a transient, self-clearing
        // condition, not an admin's deliberate choice), the template only
        // ever rendered "Resume crawler" - the "Pause crawler" button
        // never appeared at all, so there was no way to actually engage
        // the real pause flag. The two conditions are surfaced as separate
        // fields; `admin.hbs` already combines them correctly for the
        // status *text* (checks `crawler_at_index_limit` first).
        "crawler_paused": state.crawl_queue.is_paused(),
        "crawler_at_index_limit": state.crawl_queue.is_at_index_limit(),
        // Same idea as `crawler_at_index_limit`, for the LLM budget cap -
        // see `crawler::bot::run_one_tick`.
        "crawler_at_budget_limit": state.crawl_queue.is_at_budget_limit(),
        // Same idea again, for the *daily* LLM budget cap (see
        // `Settings::llm_daily_budget_usd`) - distinct from
        // `crawler_at_budget_limit` above since it self-clears at the next
        // UTC day rather than needing an admin to raise the lifetime cap.
        "crawler_at_daily_budget_limit": state.crawl_queue.is_at_daily_budget_limit(),
        "llm_max_budget_usd": llm_max_budget_usd,
        "llm_spent_so_far": format!("{:.4}", spent_so_far),
        "llm_daily_budget_usd": llm_daily_budget_usd,
        "llm_daily_spent_so_far": format!("{:.4}", daily_spent_so_far),
        // Live effective scope (see `Settings.crawl_scope_override`/
        // `config::effective_scope`) - not the raw `CRAWL_SCOPE` env var,
        // so this stays honest after a live override, unlike
        // `admin_settings_handler`'s deliberately-raw `env_crawl_scope`.
        "crawler_scope": format!("{:?}", crawler_scope).to_lowercase(),
        "queue_len": state.crawl_queue.queue_len(),
        "seen_len": state.crawl_queue.seen_len(),
        "verify_queue_len": state.verify_queue.len(),
        "priority_queue_len": state.priority_queue.len(),
        "batch_pending_len": state.batch_queue.pending_len(),
        "batch_in_flight_len": state.batch_queue.in_flight_batch_ids().len(),
        "batch_processing_enabled": batch_processing_enabled,
        "batch_in_flight_page_count": state.batch_queue.in_flight_page_count(),
        "max_indexed_pages": max_indexed_pages,
        "interval_secs": state.config.crawler.interval_secs,
        "min_content_words": min_content_words,
        "api_auth_enabled": state.config.auth.enabled,
        "stats": stats,
    })
}

pub async fn admin_overview_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let mut data = overview_stats_json(&state).await;

    let recent_pages: Vec<serde_json::Value> = if let Some(db) = &state.db {
        db.list_pages(10, 0).await.unwrap_or_default()
    } else {
        Vec::new()
    }
    .iter()
    .map(|p| {
        serde_json::json!({
            "url": p.url,
            "title": p.title.clone().unwrap_or_else(|| "Untitled".to_string()),
            "fetched_at": p.fetched_at.to_rfc3339(),
            "status": p.status,
        })
    })
    .collect();

    let recent_events: Vec<serde_json::Value> = state
        .events
        .recent(50)
        .iter()
        .map(|e| {
            serde_json::json!({
                "timestamp": e.timestamp.to_rfc3339(),
                "url": e.url,
                "step": e.step,
                "detail": e.detail,
            })
        })
        .collect();

    let merged = data.as_object_mut().expect("overview_stats_json always returns an object");
    merged.insert("recent_pages".to_string(), serde_json::json!(recent_pages));
    merged.insert("recent_events".to_string(), serde_json::json!(recent_events));
    merged.insert("git_commit".to_string(), serde_json::json!(state.config.git_commit));

    match state.templates.render("admin", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Admin template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// `GET /api/admin/overview-stats`: the same numeric/status fields as
/// `/admin`'s initial render, as plain JSON - polled client-side (see
/// `admin.hbs`) so the overview cards update in place without a full page
/// reload. Deliberately excludes `recent_pages`/`recent_events` (the event
/// log already has its own live mechanism via the SSE stream, and repeating
/// a Mongo `list_pages` query every poll interval for a section that isn't
/// being live-updated would be wasted work).
pub async fn admin_overview_stats_handler(State(state): State<SharedState>) -> impl IntoResponse {
    axum::Json(overview_stats_json(&state).await)
}

/// `GET /api/admin/events/stream`: a live server-sent-events feed of pipeline
/// events as they happen (fetching, analyzing, storing, skips, failures).
pub async fn admin_events_stream_handler(
    State(state): State<SharedState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.events.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|result| match result {
        Ok(event) => serde_json::to_string(&event)
            .ok()
            .map(|json| Ok(Event::default().data(json))),
        // A lagged receiver means events were dropped client-side; the
        // client will pick back up with the next event, no need to error.
        Err(_) => None,
    });

    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Form body for an explicit operator decision on an ambiguous synchronous LLM job.
#[derive(Debug, Deserialize)]
pub struct ResolveAmbiguousLlmJobForm {
    pub job_id: String,
    /// "retry" or "dismiss"; retry also requires the explicit risk acknowledgement.
    pub decision: String,
    #[serde(default)]
    pub confirm_duplicate_billing: String,
}

/// Resolve an ambiguous job when provider lookup cannot establish its outcome.
/// Retry is deliberately explicit because it may duplicate a billable request.
pub async fn resolve_ambiguous_llm_job_handler(
    State(state): State<SharedState>,
    Form(form): Form<ResolveAmbiguousLlmJobForm>,
) -> impl IntoResponse {
    let Some(db) = &state.db else {
        return (StatusCode::SERVICE_UNAVAILABLE, "MongoDB is not configured").into_response();
    };
    let acknowledged = form.confirm_duplicate_billing == "yes";
    match db.resolve_ambiguous_llm_job_by_operator(
        form.job_id.trim(),
        form.decision.trim(),
        acknowledged,
    ).await {
        Ok(()) => {
            state.events.push(
                "(admin)",
                "ambiguous LLM job resolved by operator",
                Some(format!("job_id={}, decision={}", form.job_id.trim(), form.decision.trim())),
            );
            Redirect::to("/admin/llm").into_response()
        }
        Err(error) => {
            tracing::warn!("Operator LLM job resolution rejected: {}", error);
            (StatusCode::BAD_REQUEST, error).into_response()
        }
    }
}

/// Form body for adding/removing an exclusion pattern.
#[derive(Debug, Deserialize)]
pub struct ExclusionForm {
    pub pattern: String,
}

/// Form body for seeding the crawl queue with admin-provided URLs.
#[derive(Debug, Deserialize)]
pub struct SeedForm {
    pub urls: String,
    /// Which of the two submit buttons was clicked: "force" re-indexes
    /// already-indexed URLs from scratch, anything else (the default,
    /// "skip") leaves them alone.
    #[serde(default)]
    pub mode: String,
}

/// `POST /api/admin/seed`: parse one or more URLs (one per line, or
/// comma-separated) out of a textarea, and queue whichever aren't excluded.
/// Doesn't call the LLM itself - it just seeds the crawl queue (or the
/// priority queue - see `Settings::priority_seed_mode`); the background
/// crawler bot (already running on its own timer, see CRAWLER_ENABLED)
/// picks queued URLs up on its next ticks.
///
/// In "skip" mode (default), a URL already present in the index is left
/// alone. In "force" mode, an already-indexed URL is deleted first (so the
/// crawler's own already-indexed check doesn't just skip it again) and its
/// in-memory seen-state is cleared, so it gets fetched and analyzed fresh.
pub async fn seed_handler(
    State(state): State<SharedState>,
    Form(form): Form<SeedForm>,
) -> impl IntoResponse {
    let force = form.mode == "force";

    let candidates: Vec<String> = form
        .urls
        .split(|c: char| c == '\n' || c == '\r' || c == ',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();

    let exclusions = if let Some(db) = &state.db {
        db.list_exclusions().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let settings = if let Some(db) = &state.db {
        db.load_settings().await.unwrap_or_default()
    } else {
        crate::db::Settings::default()
    };
    let prioritized = settings.priority_seed_mode != "off";

    let mut to_queue = Vec::new();
    for candidate in &candidates {
        let Ok(parsed) = url::Url::parse(candidate) else {
            continue;
        };
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            continue;
        }
        let normalized = crate::preprocessing::links::normalize_url(&parsed).to_string();

        if crate::crawler::is_excluded(&normalized, &exclusions) {
            continue;
        }
        if let Some(db) = &state.db {
            if matches!(db.find_by_url(&normalized).await, Ok(Some(_))) {
                if !force {
                    continue; // Already indexed - nothing new to do.
                }
                if let Err(e) = db.delete_by_url(&normalized).await {
                    tracing::warn!("Failed to delete {} for forced re-index: {}", normalized, e);
                }
            }
        }
        to_queue.push(normalized);
    }

    let (queued, dropped_queue_full) = if prioritized {
        // force_seed's own seen-clearing is specific to how it re-adds to
        // CrawlQueue's own todo list - replicate just the clearing part
        // here, since PriorityQueue::enqueue doesn't do it itself (it's a
        // substitute for this path, not a wrapper around it).
        if force {
            for url in &to_queue {
                state.crawl_queue.clear_seen(url);
            }
        }
        let added = to_queue
            .iter()
            .filter(|url| {
                state
                    .priority_queue
                    .enqueue(url, &state.crawl_queue, settings.max_queue_size, &settings.non_html_extensions)
            })
            .count();
        (added, to_queue.len() - added)
    } else if force {
        let report = state.crawl_queue.force_seed(&to_queue, settings.max_queue_size, &settings.non_html_extensions);
        (report.added, report.dropped_queue_full)
    } else {
        let report = state.crawl_queue.seed(&to_queue, settings.max_queue_size, &settings.non_html_extensions);
        (report.added, report.dropped_queue_full)
    };

    let mut detail = format!(
        "{} queued, {} skipped (excluded or invalid{}) of {} submitted",
        queued,
        candidates.len() - queued - dropped_queue_full,
        if force { "" } else { ", or already indexed" },
        candidates.len()
    );
    if dropped_queue_full > 0 {
        detail.push_str(&format!(
            ", {} dropped (queue full at max_queue_size={})",
            dropped_queue_full, settings.max_queue_size
        ));
    }
    state.events.push(
        "(admin)",
        match (prioritized, force) {
            (true, _) => "seeded priority queue",
            (false, true) => "seeded queue (force re-index)",
            (false, false) => "seeded queue",
        },
        Some(detail),
    );

    Redirect::to("/admin/settings")
}

/// `POST /api/admin/exclusions`: add a crawl exclusion pattern (a substring
/// match against candidate URLs - domain, path segment, or anything else
/// an admin recognizes as junk not worth crawling). Redirects back to
/// `/admin/crawler` (POST-redirect-GET, so refreshing the result page
/// doesn't resubmit the form) - that's where the exclusions form and list
/// actually live (see `admin_crawler.hbs`), not `/admin/settings`; the
/// redirect target here had gone stale since the settings pages were split
/// into `/admin/crawler`/`/admin/search`/etc., silently landing an admin on
/// a page with no exclusion list to confirm the add against.
///
/// Also purges every already-queued/already-buffered URL matching the new
/// pattern from the regular queue, the priority queue, and the batch
/// buffer's not-yet-submitted pages - previously a fresh exclusion only
/// blocked *future* enqueues, so a domain with a large backlog already
/// sitting in any of those three (e.g. one discovered and queued from many
/// other pages' links before the exclusion existed) kept getting fetched
/// and processed for as long as that backlog took to drain, making the
/// exclusion look like it was doing nothing. `crawl_one`'s own fetch-time
/// exclusion check already stopped anything reaching it from actually being
/// analyzed, but that's cold comfort when the live log is still full of
/// "fetched page" for a domain you just told it to stop touching.
pub async fn add_exclusion_handler(
    State(state): State<SharedState>,
    Form(form): Form<ExclusionForm>,
) -> impl IntoResponse {
    let pattern = form.pattern.trim();
    if !pattern.is_empty() {
        if let Some(db) = &state.db {
            if let Err(e) = db.add_exclusion(pattern).await {
                tracing::warn!("Failed to add exclusion pattern: {}", e);
            }
        }
        let removed_queue = state.crawl_queue.remove_matching(pattern);
        let removed_priority = state.priority_queue.remove_matching(pattern);
        let removed_batch = state.batch_queue.remove_pending_matching(pattern);
        let total_removed = removed_queue + removed_priority + removed_batch;
        if total_removed > 0 {
            state.events.push(
                "(admin)",
                "exclusion added: purged already-queued matches",
                Some(format!(
                    "pattern={:?}, {} from regular queue, {} from priority queue, {} from batch buffer",
                    pattern, removed_queue, removed_priority, removed_batch
                )),
            );
        }
    }
    Redirect::to("/admin/crawler")
}

/// `POST /api/admin/exclusions/delete`: remove a crawl exclusion pattern.
/// Same stale-redirect-target fix as `add_exclusion_handler` above.
pub async fn remove_exclusion_handler(
    State(state): State<SharedState>,
    Form(form): Form<ExclusionForm>,
) -> impl IntoResponse {
    if let Some(db) = &state.db {
        if let Err(e) = db.remove_exclusion(&form.pattern).await {
            tracing::warn!("Failed to remove exclusion pattern: {}", e);
        }
    }
    Redirect::to("/admin/crawler")
}

/// `POST /api/admin/index/delete-all`: wipe every indexed page and reset the
/// in-memory crawl queue/seen-list. A full, irreversible reset - the
/// template guards it with a JS confirm() since there's no undo.
pub async fn delete_all_pages_handler(State(state): State<SharedState>) -> impl IntoResponse {
    if let Some(db) = &state.db {
        match db.delete_all_pages().await {
            Ok(count) => {
                state.crawl_queue.clear();
                state.priority_queue.clear();
                state.events.push(
                    "(admin)",
                    "index wiped",
                    Some(format!("{} pages deleted", count)),
                );
            }
            Err(e) => {
                tracing::warn!("Failed to delete all pages: {}", e);
                state.events.push("(admin)", "index wipe failed", Some(e));
            }
        }
    }
    if let Some(semantic) = &state.semantic {
        if let Err(e) = semantic.qdrant.delete_all().await {
            tracing::warn!("Failed to wipe Qdrant collection: {}", e);
            state.events.push("(admin)", "Qdrant wipe failed", Some(e));
        }
    }
    Redirect::to("/admin")
}

/// `GET /admin/corpus`: composition stats (domain, language, quality-score
/// distribution, staleness) over the whole stored corpus, plus the
/// bulk-cleanup actions below. Meant for steering what a slowly, expensively
/// grown corpus actually contains, not just how big it is.
pub async fn admin_corpus_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let Some(db) = &state.db else {
        let data = serde_json::json!({
            "db_configured": false,
            "git_commit": state.config.git_commit,
        });
        return match state.templates.render("admin_corpus", &data) {
            Ok(html) => Html(html).into_response(),
            Err(e) => {
                tracing::error!("Admin corpus template render failed: {}", e);
                (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
            }
        };
    };

    const TOP_LANGUAGES: usize = 15;
    const STALE_DAYS: i64 = 30;

    let stats = db
        .corpus_stats(TOP_LANGUAGES, STALE_DAYS)
        .await
        .unwrap_or(crate::db::CorpusStats {
            total: 0,
            indexed: 0,
            link_only: 0,
            by_domain: Vec::new(),
            by_language: Vec::new(),
            by_type: Vec::new(),
            by_topic: Vec::new(),
            quality_buckets: Vec::new(),
            stale_count: 0,
            word_count_stats: None,
        });
    let settings = db.load_settings().await.unwrap_or_default();

    let data = serde_json::json!({
        "db_configured": true,
        "total": stats.total,
        "indexed": stats.indexed,
        "link_only": stats.link_only,
        "by_domain": stats.by_domain,
        "domain_count": stats.by_domain.len(),
        "by_language": stats.by_language.iter().map(|(lang, count)| serde_json::json!({
            "language": lang,
            "count": count,
        })).collect::<Vec<_>>(),
        "by_type": stats.by_type.iter().map(|(name, count)| serde_json::json!({
            "name": name,
            "count": count,
        })).collect::<Vec<_>>(),
        "by_topic": stats.by_topic.iter().map(|(name, count)| serde_json::json!({
            "name": name,
            "count": count,
        })).collect::<Vec<_>>(),
        "quality_buckets": stats.quality_buckets.iter().map(|(range, count)| serde_json::json!({
            "range": range,
            "count": count,
        })).collect::<Vec<_>>(),
        "stale_days": STALE_DAYS,
        "stale_count": stats.stale_count,
        "word_count_stats": stats.word_count_stats.as_ref().map(|w| serde_json::json!({
            "sample_size": w.sample_size,
            "average": format!("{:.0}", w.average),
            "median": format!("{:.0}", w.median),
            "min": w.min,
            "max": w.max,
        })),
        "current_max_content_words": settings.max_content_words,
        "current_max_content_words_mode": &settings.max_content_words_mode,
        "current_adaptive_word_pool": format!("{:.0}", settings.adaptive_word_pool),
        "git_commit": state.config.git_commit,
    });

    match state.templates.render("admin_corpus", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Admin corpus template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// `GET /admin/corpus/duplicates`: scan the already-indexed corpus for
/// near-duplicate pairs (see `pipeline::find_near_duplicate_clusters`) -
/// runs synchronously on each visit (not cached), so this can be slow on a
/// large corpus; it's a manually-triggered maintenance page, not something
/// linked from elsewhere expecting a fast response.
pub async fn admin_corpus_duplicates_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let Some(db) = &state.db else {
        let data = serde_json::json!({
            "db_configured": false,
            "git_commit": state.config.git_commit,
        });
        return match state.templates.render("admin_corpus_duplicates", &data) {
            Ok(html) => Html(html).into_response(),
            Err(e) => {
                tracing::error!("Admin corpus duplicates template render failed: {}", e);
                (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
            }
        };
    };

    let settings = db.load_settings().await.unwrap_or_default();
    let (pairs, scan_error) =
        match pipeline::find_near_duplicate_clusters(db, state.semantic.as_ref(), settings.near_duplicate_similarity_threshold)
            .await
        {
            Ok(pairs) => (pairs, None),
            Err(e) => (Vec::new(), Some(e)),
        };

    let data = serde_json::json!({
        "db_configured": true,
        "semantic_configured": state.semantic.is_some(),
        "threshold": settings.near_duplicate_similarity_threshold,
        "pair_count": pairs.len(),
        "pairs": pairs.iter().map(|p| serde_json::json!({
            "url_a": p.url_a,
            "url_b": p.url_b,
            "similarity": format!("{:.4}", p.similarity),
        })).collect::<Vec<_>>(),
        "scan_error": scan_error,
        "git_commit": state.config.git_commit,
    });

    match state.templates.render("admin_corpus_duplicates", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Admin corpus duplicates template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// How a `QueryField`'s value is compared - determines both which operator
/// choices `admin_corpus_query.hbs` renders for it and how
/// `build_corpus_query_filter` turns a submitted value into a Mongo
/// criterion. All three are deliberately loose/permissive rather than exact
/// - see each field's usage below.
#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryFieldKind {
    /// Case-insensitive substring match (`$regex`), not equality - "contains"
    /// rather than "equals" per the admin's request. Works the same way
    /// against an array-of-string Mongo field (`entities.authors`, `claims`,
    /// ...) as a plain string one: Mongo's `$regex` on an array field
    /// matches if *any* element matches, which is exactly "contains" applied
    /// to a list.
    Str,
    /// A single admin-chosen operator (`<`, `=`, `>`) plus a numeric value -
    /// `$lt`/`$eq`/`$gt` against the field.
    Num,
    /// A three-state true/false/either toggle - "either" means this field is
    /// left out of the filter entirely, not "match both", so leaving every
    /// bool field untouched doesn't accidentally exclude documents where
    /// it's unset (`None`/absent).
    Bool,
}

/// One queryable document field: its Mongo dot-path, a display label, and
/// how it's compared (see `QueryFieldKind`). Deliberately a curated subset
/// of `StoredPage`/`DocumentAnalysis`'s full field set, not every single
/// field - covers what an admin would plausibly want to filter the corpus
/// by. `key` doubles as the HTML form field name prefix (see
/// `admin_corpus_query_handler`), so it must stay unique and stable; a
/// renamed `key` would silently stop matching old bookmarked/shared query
/// URLs since they're plain query-string parameters keyed by this string.
struct QueryField {
    key: &'static str,
    label: &'static str,
    kind: QueryFieldKind,
}

const QUERY_FIELDS: &[QueryField] = &[
    QueryField { key: "url", label: "URL", kind: QueryFieldKind::Str },
    QueryField { key: "title", label: "Title", kind: QueryFieldKind::Str },
    QueryField { key: "summary", label: "Summary", kind: QueryFieldKind::Str },
    QueryField { key: "status", label: "Status", kind: QueryFieldKind::Str },
    QueryField { key: "type", label: "Type", kind: QueryFieldKind::Str },
    QueryField { key: "topic", label: "Topic", kind: QueryFieldKind::Str },
    QueryField { key: "word_count", label: "Word count", kind: QueryFieldKind::Num },
    QueryField { key: "reasoning_model", label: "Reasoning model", kind: QueryFieldKind::Str },
    QueryField { key: "questions", label: "Questions", kind: QueryFieldKind::Str },
    QueryField { key: "answers", label: "Answers", kind: QueryFieldKind::Str },
    QueryField { key: "claims", label: "Claims", kind: QueryFieldKind::Str },
    QueryField { key: "analysis.language", label: "Language", kind: QueryFieldKind::Str },
    QueryField { key: "analysis.education_level", label: "Education level", kind: QueryFieldKind::Str },
    QueryField { key: "analysis.stance", label: "Stance", kind: QueryFieldKind::Str },
    QueryField { key: "analysis.promotional", label: "Promotional", kind: QueryFieldKind::Num },
    QueryField { key: "analysis.is_social_media", label: "Social media", kind: QueryFieldKind::Num },
    QueryField { key: "analysis.confidence", label: "Confidence", kind: QueryFieldKind::Num },
    QueryField { key: "analysis.citation_count", label: "Citation count", kind: QueryFieldKind::Num },
    QueryField { key: "analysis.is_overview_page", label: "Overview page", kind: QueryFieldKind::Bool },
    QueryField { key: "analysis.is_paywalled", label: "Paywalled", kind: QueryFieldKind::Bool },
    QueryField { key: "analysis.is_aggregator", label: "Aggregator", kind: QueryFieldKind::Bool },
    QueryField { key: "analysis.limitations", label: "Limitations", kind: QueryFieldKind::Str },
    QueryField { key: "analysis.meta.warnings", label: "Warnings", kind: QueryFieldKind::Str },
    QueryField { key: "analysis.entities.authors", label: "Authors", kind: QueryFieldKind::Str },
    QueryField {
        key: "analysis.quality.answer_quality",
        label: "Quality: answer",
        kind: QueryFieldKind::Num,
    },
    QueryField {
        key: "analysis.quality.evidence_quality",
        label: "Quality: evidence",
        kind: QueryFieldKind::Num,
    },
    QueryField {
        key: "analysis.quality.solving_quality",
        label: "Quality: solving",
        kind: QueryFieldKind::Num,
    },
    QueryField {
        key: "analysis.quality.unanswered_penalty",
        label: "Quality: unanswered penalty",
        kind: QueryFieldKind::Num,
    },
    QueryField {
        key: "analysis.quality.unsupported_claims_penalty",
        label: "Quality: unsupported claims penalty",
        kind: QueryFieldKind::Num,
    },
];

/// Build a Mongo filter document from `params` (raw submitted query-string
/// values, keyed by each `QueryField::key` - see `admin_corpus_query_handler`)
/// - one criterion per field that actually has a value, AND'ed together.
/// A field left entirely blank contributes nothing, so submitting the form
/// with everything empty matches the whole corpus (bounded by the caller's
/// `limit`), same as browsing `/admin/corpus` itself.
fn build_corpus_query_filter(
    params: &std::collections::HashMap<String, String>,
) -> mongodb::bson::Document {
    let mut criteria = Vec::new();
    for field in QUERY_FIELDS {
        match field.kind {
            QueryFieldKind::Str => {
                let value = params.get(field.key).map(|s| s.trim()).unwrap_or("");
                if !value.is_empty() {
                    criteria.push(doc! {
                        (field.key): { "$regex": value, "$options": "i" }
                    });
                }
            }
            QueryFieldKind::Num => {
                let op_key = format!("{}_op", field.key);
                let val_key = format!("{}_val", field.key);
                let raw_val = params.get(&val_key).map(|s| s.trim()).unwrap_or("");
                if let Ok(num) = raw_val.parse::<f64>() {
                    let mongo_op = match params.get(&op_key).map(String::as_str) {
                        Some("lt") => "$lt",
                        Some("gt") => "$gt",
                        _ => "$eq",
                    };
                    criteria.push(doc! { (field.key): { (mongo_op): num } });
                }
            }
            QueryFieldKind::Bool => {
                match params.get(field.key).map(String::as_str) {
                    Some("true") => criteria.push(doc! { (field.key): true }),
                    Some("false") => criteria.push(doc! { (field.key): false }),
                    _ => {}
                }
            }
        }
    }
    if criteria.is_empty() {
        doc! {}
    } else {
        doc! { "$and": criteria }
    }
}

const CORPUS_QUERY_RESULT_LIMIT: i64 = 200;

/// `GET /admin/corpus/query`: ad hoc AND-combined filtering over every
/// queryable document field (see `QUERY_FIELDS`) - the admin equivalent of a
/// database query builder, since there was previously no way to ask "show
/// me pages where promotional > 0.7 and title contains X" without a direct
/// Mongo shell. Every submitted filter value lives in the query string
/// (`GET`, not `POST`), so a filtered view is bookmarkable/shareable, same
/// as a search results page.
pub async fn admin_corpus_query_handler(
    State(state): State<SharedState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let field_rows: Vec<serde_json::Value> = QUERY_FIELDS
        .iter()
        .map(|field| {
            let is_str = field.kind == QueryFieldKind::Str;
            let is_num = field.kind == QueryFieldKind::Num;
            let is_bool = field.kind == QueryFieldKind::Bool;
            serde_json::json!({
                "key": field.key,
                "label": field.label,
                "is_str": is_str,
                "is_num": is_num,
                "is_bool": is_bool,
                "str_value": if is_str { params.get(field.key).cloned().unwrap_or_default() } else { String::new() },
                "num_op": if is_num { params.get(&format!("{}_op", field.key)).cloned().unwrap_or_else(|| "eq".to_string()) } else { String::new() },
                "num_op_is_lt": params.get(&format!("{}_op", field.key)).map(String::as_str) == Some("lt"),
                "num_op_is_gt": params.get(&format!("{}_op", field.key)).map(String::as_str) == Some("gt"),
                "num_value": if is_num { params.get(&format!("{}_val", field.key)).cloned().unwrap_or_default() } else { String::new() },
                "bool_value": if is_bool { params.get(field.key).cloned().unwrap_or_default() } else { String::new() },
                "bool_is_true": params.get(field.key).map(String::as_str) == Some("true"),
                "bool_is_false": params.get(field.key).map(String::as_str) == Some("false"),
            })
        })
        .collect();

    let has_any_filter = QUERY_FIELDS.iter().any(|field| match field.kind {
        QueryFieldKind::Str => params.get(field.key).is_some_and(|v| !v.trim().is_empty()),
        QueryFieldKind::Num => params
            .get(&format!("{}_val", field.key))
            .is_some_and(|v| !v.trim().is_empty()),
        QueryFieldKind::Bool => params.get(field.key).is_some_and(|v| v == "true" || v == "false"),
    });

    let Some(db) = &state.db else {
        let data = serde_json::json!({
            "db_configured": false,
            "field_rows": field_rows,
            "git_commit": state.config.git_commit,
        });
        return match state.templates.render("admin_corpus_query", &data) {
            Ok(html) => Html(html).into_response(),
            Err(e) => {
                tracing::error!("Admin corpus query template render failed: {}", e);
                (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
            }
        };
    };

    let (results, query_error) = if has_any_filter {
        let filter = build_corpus_query_filter(&params);
        match db.query_pages(filter, CORPUS_QUERY_RESULT_LIMIT).await {
            Ok(pages) => (pages, None),
            Err(e) => (Vec::new(), Some(e)),
        }
    } else {
        (Vec::new(), None)
    };

    let result_rows: Vec<serde_json::Value> = results
        .iter()
        .map(|page| {
            serde_json::json!({
                "url": page.url,
                "title": page.title.clone().unwrap_or_else(|| "(untitled)".to_string()),
                "status": page.status,
                "type": page.r#type,
                "topic": page.topic,
                "word_count": page.word_count,
                "promotional": page.analysis.promotional,
                "quality_total": format!("{:.2}", page.analysis.quality.total()),
            })
        })
        .collect();

    let data = serde_json::json!({
        "db_configured": true,
        "field_rows": field_rows,
        "has_any_filter": has_any_filter,
        "result_count": result_rows.len(),
        "result_limit": CORPUS_QUERY_RESULT_LIMIT,
        "hit_limit": result_rows.len() as i64 == CORPUS_QUERY_RESULT_LIMIT,
        "results": result_rows,
        "query_error": query_error,
        "git_commit": state.config.git_commit,
    });

    match state.templates.render("admin_corpus_query", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Admin corpus query template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// Remove `urls` from Qdrant too, if semantic search is configured - the
/// same cleanup `delete_page_handler`/`delete_all_pages_handler` already do
/// for a single page or the whole index, applied to a bulk deletion.
/// `Store::delete_by_domain`/`delete_below_quality`/`delete_stale` only
/// touch MongoDB - they don't know about Qdrant - so every caller of them
/// needs this. Best-effort: logged, not fatal, if it fails (Mongo is still
/// the source of truth for what search actually returns - see
/// `pipeline::hybrid_search`'s handling of a candidate URL that Mongo no
/// longer has).
async fn scrub_qdrant(state: &SharedState, urls: &[String]) {
    let Some(semantic) = &state.semantic else { return };
    if let Err(e) = semantic.qdrant.delete_points(urls).await {
        tracing::warn!("Failed to remove {} Qdrant point(s): {}", urls.len(), e);
        state.events.push(
            "(admin)",
            "corpus: Qdrant cleanup failed",
            Some(format!("{} point(s) — {}", urls.len(), e)),
        );
    }
}

/// Form body for `POST /api/admin/corpus/delete-domain`.
#[derive(Debug, Deserialize)]
pub struct DeleteDomainForm {
    pub domain: String,
}

/// `POST /api/admin/corpus/delete-domain`: delete every page (indexed or
/// link-only) whose URL host matches `domain`. Used to prune a domain that
/// turned out to be low-value - e.g. mostly link-only stub pages pulled in
/// while following links, never worth indexing themselves.
pub async fn delete_domain_handler(
    State(state): State<SharedState>,
    Form(form): Form<DeleteDomainForm>,
) -> impl IntoResponse {
    let domain = form.domain.trim();
    if let (Some(db), false) = (&state.db, domain.is_empty()) {
        match db.delete_by_domain(domain).await {
            Ok(urls) => {
                let purged = state.crawl_queue.remove_domain(domain);
                state.events.push(
                    "(admin)",
                    "corpus: domain deleted",
                    Some(format!(
                        "{} — {} pages, {} pending queue entr{} purged",
                        domain,
                        urls.len(),
                        purged,
                        if purged == 1 { "y" } else { "ies" }
                    )),
                );
                scrub_qdrant(&state, &urls).await;
            }
            Err(e) => {
                tracing::warn!("Failed to delete domain {}: {}", domain, e);
                state.events.push("(admin)", "corpus: domain delete failed", Some(e));
            }
        }
    }
    Redirect::to("/admin/corpus")
}

/// Form body for `POST /api/admin/corpus/delete-url-pattern`.
#[derive(Debug, Deserialize)]
pub struct DeleteUrlPatternForm {
    pub pattern: String,
}

/// `POST /api/admin/corpus/delete-url-pattern`: delete every page (indexed
/// or link-only) whose URL contains `pattern` as a substring - a narrower
/// tool than delete-by-domain, for pruning a specific path/section (e.g.
/// an aggregator/listicle path that keeps producing near-duplicate,
/// low-value entries) without touching the rest of that domain. Also adds
/// `pattern` to the crawl exclusions, so the same junk can't come right
/// back on the next tick - a bare delete without this would only be
/// final until the crawler rediscovered the same path again.
pub async fn delete_url_pattern_handler(
    State(state): State<SharedState>,
    Form(form): Form<DeleteUrlPatternForm>,
) -> impl IntoResponse {
    let pattern = form.pattern.trim();
    if let (Some(db), false) = (&state.db, pattern.is_empty()) {
        match db.delete_by_url_pattern(pattern).await {
            Ok(urls) => {
                let purged = state.crawl_queue.remove_matching(pattern);
                if let Err(e) = db.add_exclusion(pattern).await {
                    tracing::warn!("Failed to add exclusion pattern {}: {}", pattern, e);
                }
                state.events.push(
                    "(admin)",
                    "corpus: URL pattern deleted",
                    Some(format!(
                        "{} — {} pages, {} pending queue entr{} purged, added as a crawl exclusion",
                        pattern,
                        urls.len(),
                        purged,
                        if purged == 1 { "y" } else { "ies" }
                    )),
                );
                scrub_qdrant(&state, &urls).await;
            }
            Err(e) => {
                tracing::warn!("Failed to delete URL pattern {}: {}", pattern, e);
                state.events.push("(admin)", "corpus: URL pattern delete failed", Some(e));
            }
        }
    }
    Redirect::to("/admin/corpus")
}

/// Form body for `POST /api/admin/corpus/delete-low-quality`.
#[derive(Debug, Deserialize)]
pub struct DeleteLowQualityForm {
    pub threshold: f64,
}

/// `POST /api/admin/corpus/delete-low-quality`: delete every indexed page
/// whose quality score (see `Quality::total`) is below `threshold`.
pub async fn delete_low_quality_handler(
    State(state): State<SharedState>,
    Form(form): Form<DeleteLowQualityForm>,
) -> impl IntoResponse {
    if let Some(db) = &state.db {
        match db.delete_below_quality(form.threshold).await {
            Ok(urls) => {
                let purged = state.crawl_queue.remove_urls(&urls);
                state.events.push(
                    "(admin)",
                    "corpus: low-quality pages deleted",
                    Some(format!(
                        "below {} — {} pages, {} pending queue entr{} purged",
                        form.threshold,
                        urls.len(),
                        purged,
                        if purged == 1 { "y" } else { "ies" }
                    )),
                );
                scrub_qdrant(&state, &urls).await;
            }
            Err(e) => {
                tracing::warn!("Failed to delete low-quality pages: {}", e);
                state
                    .events
                    .push("(admin)", "corpus: low-quality delete failed", Some(e));
            }
        }
    }
    Redirect::to("/admin/corpus")
}

/// Form body for `POST /api/admin/corpus/delete-stale`.
#[derive(Debug, Deserialize)]
pub struct DeleteStaleForm {
    pub days: i64,
}

/// `POST /api/admin/corpus/delete-stale`: delete every page not re-fetched
/// in over `days` days.
pub async fn delete_stale_handler(
    State(state): State<SharedState>,
    Form(form): Form<DeleteStaleForm>,
) -> impl IntoResponse {
    if let Some(db) = &state.db {
        match db.delete_stale(form.days).await {
            Ok(urls) => {
                let purged = state.crawl_queue.remove_urls(&urls);
                state.events.push(
                    "(admin)",
                    "corpus: stale pages deleted",
                    Some(format!(
                        "older than {}d — {} pages, {} pending queue entr{} purged",
                        form.days,
                        urls.len(),
                        purged,
                        if purged == 1 { "y" } else { "ies" }
                    )),
                );
                scrub_qdrant(&state, &urls).await;
            }
            Err(e) => {
                tracing::warn!("Failed to delete stale pages: {}", e);
                state.events.push("(admin)", "corpus: stale delete failed", Some(e));
            }
        }
    }
    Redirect::to("/admin/corpus")
}

/// `POST /api/admin/corpus/delete-link-only`: delete every `link_only`
/// page - stub records kept only for their links (thin content,
/// link-heavy pages, pages dropped for a full queue, pages filtered by
/// language), never shown in search. Unlike every other bulk-delete action
/// on this page, this one is meant to be non-destructive to future
/// crawling: `Store::delete_link_only_pages` deliberately doesn't scrub
/// these URLs from other pages' link lists or add them as exclusions, so
/// they can be rediscovered later. What *is* needed here, that the DB
/// layer can't do on its own, is clearing them from the in-memory
/// seen-list - otherwise a stale "already seen" entry would keep blocking
/// rediscovery via `rebuild_queue_from_index` until the next full process
/// restart (which clears `seen` anyway), defeating the point of not
/// scrubbing in the first place.
pub async fn delete_link_only_handler(State(state): State<SharedState>) -> impl IntoResponse {
    if let Some(db) = &state.db {
        match db.delete_link_only_pages().await {
            Ok(urls) => {
                let purged = state.crawl_queue.remove_urls(&urls);
                for url in &urls {
                    state.crawl_queue.clear_seen(url);
                }
                state.events.push(
                    "(admin)",
                    "corpus: link-only pages deleted",
                    Some(format!(
                        "{} pages, {} pending queue entr{} purged - not excluded, rediscoverable via \"Rebuild queue from index\"",
                        urls.len(),
                        purged,
                        if purged == 1 { "y" } else { "ies" }
                    )),
                );
            }
            Err(e) => {
                tracing::warn!("Failed to delete link-only pages: {}", e);
                state.events.push("(admin)", "corpus: link-only delete failed", Some(e));
            }
        }
    }
    Redirect::to("/admin/corpus")
}

/// `POST /api/admin/index/backfill-embeddings`: one-time catch-up for pages
/// that were indexed before semantic search existed (or before it was
/// configured) - they have no Qdrant vector yet, and the crawler never
/// revisits an already-indexed URL on its own, so without this they'd stay
/// unfindable by semantic search indefinitely. Walks every `indexed` page
/// and embeds it, sequentially (not concurrently) to respect Voyage's
/// per-account rate limits.
pub async fn backfill_embeddings_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let (Some(db), Some(semantic)) = (&state.db, &state.semantic) else {
        state.events.push(
            "(admin)",
            "embedding backfill skipped",
            Some("database or semantic search not configured".to_string()),
        );
        return Redirect::to("/admin/settings");
    };

    let mut embedded = 0u64;
    let mut failed = 0u64;
    let mut offset = 0u64;
    const BATCH_SIZE: i64 = 50;
    loop {
        let pages = match db.list_pages(BATCH_SIZE, offset).await {
            Ok(pages) => pages,
            Err(e) => {
                tracing::warn!("Backfill: failed to list pages at offset {}: {}", offset, e);
                break;
            }
        };
        if pages.is_empty() {
            break;
        }
        let batch_len = pages.len() as u64;
        for page in pages.into_iter().filter(|p| p.status == crate::db::STATUS_INDEXED) {
            match crate::pipeline::embed_and_index(semantic, &page).await {
                Ok(()) => embedded += 1,
                Err(e) => {
                    tracing::warn!("Backfill: failed to embed {}: {}", page.url, e);
                    failed += 1;
                }
            }
        }
        offset += batch_len;
    }

    state.events.push(
        "(admin)",
        "embedding backfill complete",
        Some(format!("{} embedded, {} failed", embedded, failed)),
    );
    Redirect::to("/admin/settings")
}

/// `POST /api/admin/crawler/rebuild-queue`: rebuild the in-memory crawl queue
/// from links already captured on indexed pages, so the crawler can resume
/// after a restart without a manual `/analyze` reseed.
pub async fn rebuild_queue_handler(State(state): State<SharedState>) -> impl IntoResponse {
    match crate::crawler::rebuild_queue_from_index(&state).await {
        Ok((indexed, queued)) => {
            state.events.push(
                "(admin)",
                "queue rebuilt",
                Some(format!("{} indexed pages scanned, {} new URLs queued", indexed, queued)),
            );
        }
        Err(e) => {
            tracing::warn!("Failed to rebuild queue: {}", e);
            state.events.push("(admin)", "queue rebuild failed", Some(e));
        }
    }
    Redirect::to("/admin")
}

/// `POST /api/admin/stats/reset`: zero every request counter (analyze/search
/// requests, tokens issued, pages indexed/skipped/failed). Immediately
/// persisted rather than waiting for the periodic flush (`run_stats_flush_loop`),
/// so a reset can't be undone by a stale in-memory value flushing right after.
pub async fn reset_stats_handler(State(state): State<SharedState>) -> impl IntoResponse {
    state.stats.reset();
    if let Some(db) = &state.db {
        if let Err(e) = db.save_stats(&state.stats.snapshot()).await {
            tracing::warn!("Failed to persist reset stats: {}", e);
        }
    }
    state.events.push("(admin)", "request counters reset", None);
    Redirect::to("/admin")
}

/// `POST /api/admin/crawler/pause`: stop the crawler bot from processing any
/// more of the queue. The queue itself is untouched - resuming picks up
/// exactly where it left off.
pub async fn pause_crawler_handler(State(state): State<SharedState>) -> impl IntoResponse {
    state.crawl_queue.pause();
    persist_crawler_paused(&state, true).await;
    state.events.push("(admin)", "crawler paused", None);
    Redirect::to("/admin")
}

/// `POST /api/admin/crawler/resume`: resume a paused crawler bot. Clearing
/// the pause flag doesn't guarantee the crawler will actually do anything
/// on its next tick - it may still be blocked by `max_indexed_pages` or
/// `llm_max_budget_usd`, or simply have nothing queued - so this reports
/// which of those is true right now instead of always logging a bare
/// "resumed" that looks successful even when nothing is about to happen.
///
/// Also resets the LLM budget baseline (see `reset_llm_budget_baseline`) -
/// "resume" is the clearest "start spending again, starting now" signal
/// there is, matching the natural workflow of pausing, deciding how much
/// more to spend, then resuming.
pub async fn resume_crawler_handler(State(state): State<SharedState>) -> impl IntoResponse {
    state.crawl_queue.resume();
    persist_crawler_paused(&state, false).await;

    if let Some(db) = &state.db {
        let mut settings = db.load_settings().await.unwrap_or_default();
        reset_llm_budget_baseline(&mut settings, &state.stats.snapshot());
        if let Err(e) = db.save_settings(&settings).await {
            tracing::warn!("Failed to reset LLM budget baseline on resume: {}", e);
        }
    }

    let blocked_reason = if state.crawl_queue.is_at_index_limit() {
        Some("still blocked: max indexed pages limit reached - raise the limit or delete some documents".to_string())
    } else if state.crawl_queue.is_at_budget_limit() {
        Some("still blocked: LLM budget limit reached - raise the budget on /admin/llm".to_string())
    } else if state.crawl_queue.is_at_daily_budget_limit() {
        Some(
            "still blocked: daily LLM budget limit reached - resumes automatically at the next UTC day, or raise it on /admin/llm"
                .to_string(),
        )
    } else if state.priority_queue.len() == 0 && state.crawl_queue.queue_len() == 0 {
        Some("queue is empty - add a seed URL to give the crawler something to do".to_string())
    } else {
        None
    };

    match blocked_reason {
        Some(detail) => state.events.push("(admin)", "resume clicked: crawler still won't advance", Some(detail)),
        None => state.events.push("(admin)", "crawler resumed", None),
    }
    Redirect::to("/admin")
}

/// Persist the pause/resume toggle so it survives a restart/redeploy -
/// otherwise `CrawlQueue::paused` (in-memory only) would silently reset to
/// "running" every time, regardless of what an admin had deliberately set.
async fn persist_crawler_paused(state: &SharedState, paused: bool) {
    let Some(db) = &state.db else { return };
    let mut settings = db.load_settings().await.unwrap_or_default();
    settings.crawler_paused = paused;
    if let Err(e) = db.save_settings(&settings).await {
        tracing::warn!("Failed to persist crawler pause state: {}", e);
    }
}

/// `GET /admin/settings`: a hub linking to `/admin/crawler` and
/// `/admin/search`, plus a read-only display of env-var-sourced
/// configuration (requires a redeploy to change, so it isn't editable
/// anywhere) that doesn't belong to either of those two pages specifically.
/// `GET /admin/handbook`: static reference page holding the full
/// explanations for every setting on `/admin/crawler` and `/admin/search` -
/// those pages keep just labels/inputs and a short hint at most, so they
/// stay skimmable; the reasoning behind each setting lives here instead.
pub async fn admin_handbook_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let data = serde_json::json!({ "git_commit": state.config.git_commit });
    match state.templates.render("admin_handbook", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Admin handbook template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

pub async fn admin_settings_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let data = serde_json::json!({
        "db_configured": state.db.is_some(),
        "interval_secs": state.config.crawler.interval_secs,
        "env_crawler_enabled": state.config.crawler.enabled,
        "env_crawl_scope": format!("{:?}", state.config.crawler.scope).to_lowercase(),
        "env_max_indexed_pages": state.config.crawler.max_indexed_pages,
        "env_min_content_words": state.config.crawler.min_content_words,
        "env_api_auth_enabled": state.config.auth.enabled,
        "env_semantic_search_enabled": state.semantic.is_some(),
        // Distinct from the above: env vars can be set (this true) while
        // semantic search still isn't active (that false) if startup setup
        // itself failed (bad credentials, Qdrant unreachable, etc.) - worth
        // telling apart, since "not configured" reads as "you forgot to set
        // something" when the real story is "something else went wrong,
        // check the deploy log."
        "env_semantic_configured": state.config.semantic.is_some(),
        "env_llm_model": state.config.llm.as_ref().map(|c| c.model.clone()),
        "env_llm_index_configured": state.config.llm_index.is_some(),
        "env_llm_index_model": state.config.llm_index.as_ref().map(|c| c.model.clone()),
        "git_commit": state.config.git_commit,
    });

    match state.templates.render("admin_settings", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Admin settings template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// Rough est.: words -> tokens at ~1.3, a fixed assumption for the
/// structured JSON analysis response's output size - `None` unless there's
/// a real cap and a price entered, otherwise there's nothing meaningful to
/// compute. When prompt caching is on, splits input tokens into the static
/// schema+instructions prefix (shared by every page, so only the first page
/// in the batch pays full price for it - every page after gets it at ~10%)
/// and the per-page dynamic content (never cached, always full price) - see
/// `prompt::PromptBuilder::cache_boundary` for what "static prefix" means
/// here.
/// Estimated cost of the next batch submission. Prefers real observed
/// per-page averages from `stats` once at least one page has actually been
/// analyzed (`analyze_requests > 0 && llm_prompt_tokens > 0`) - this
/// deployment's actual prompt overhead, document length, completion
/// length, and cache hit rate all fold into those averages automatically,
/// which is more accurate than guessing. The real-data path needs no
/// separate caching-enabled branch: if caching is off, `llm_cached_tokens`
/// is simply ~0 in the accumulated stats, and the formula degrades to the
/// same thing a flat per-token price would give. `avg_prompt_tokens` and
/// `avg_cached_tokens` are billed independently (cached tokens are *not* a
/// subset of prompt tokens - see
/// `admin::RequestStatsSnapshot::cumulative_llm_cost_usd`'s doc comment
/// for why, confirmed against a real provider invoice).
///
/// Falls back to the synthetic estimate (`max_content_words * 1.3` as an
/// assumed input-token count, a fixed 500-token output assumption, and a
/// per-batch cache-split model) when there's nothing real to measure yet -
/// a fresh deployment, or right after a counter reset.
fn estimated_batch_cost(settings: &crate::db::Settings, stats: &crate::admin::RequestStatsSnapshot) -> Option<String> {
    if settings.llm_price_per_million_input_tokens <= 0.0 || settings.batch_size == 0 {
        return None;
    }

    let has_real_data = stats.analyze_requests > 0 && stats.llm_prompt_tokens > 0;
    if has_real_data {
        let requests = stats.analyze_requests as f64;
        let avg_prompt_tokens = stats.llm_prompt_tokens as f64 / requests;
        let avg_cached_tokens = stats.llm_cached_tokens as f64 / requests;
        let avg_completion_tokens = stats.llm_completion_tokens as f64 / requests;

        let input_cost_per_page = avg_prompt_tokens / 1_000_000.0 * settings.llm_price_per_million_input_tokens;
        let cached_cost_per_page =
            avg_cached_tokens / 1_000_000.0 * settings.llm_price_per_million_input_tokens * 0.1;
        let output_cost_per_page =
            avg_completion_tokens / 1_000_000.0 * settings.llm_price_per_million_output_tokens;
        let total = (input_cost_per_page + cached_cost_per_page + output_cost_per_page) * settings.batch_size as f64;
        return Some(format!("{:.4}", total));
    }

    if settings.max_content_words == 0 {
        return None;
    }
    let input_tokens_per_page = settings.max_content_words as f64 * 1.3;
    let output_tokens_per_page = 500.0_f64;
    let input_cost = if settings.llm_prompt_caching_enabled && settings.batch_size > 0 {
        let analysis_config = crate::models::AnalysisConfig {
            detect_aggregator_pages: matches!(settings.near_duplicate_detection.as_str(), "llm" | "both"),
            document_types: settings.document_types.clone(),
            ..Default::default()
        };
        // ~4 chars/token, a standard rough estimate for English text -
        // separate from the words*1.3 heuristic above since this is
        // measuring a fixed prefix's byte length, not word count.
        let static_tokens = (crate::prompt::PromptBuilder::new().cache_boundary(&analysis_config) as f64 / 4.0)
            .min(input_tokens_per_page);
        let dynamic_tokens_per_page = (input_tokens_per_page - static_tokens).max(0.0);
        let first_page_input_tokens = static_tokens + dynamic_tokens_per_page;
        let cached_page_input_tokens = static_tokens * 0.1 + dynamic_tokens_per_page;
        let total_input_tokens =
            first_page_input_tokens + cached_page_input_tokens * (settings.batch_size as f64 - 1.0).max(0.0);
        (total_input_tokens / 1_000_000.0) * settings.llm_price_per_million_input_tokens
    } else {
        (input_tokens_per_page * settings.batch_size as f64 / 1_000_000.0)
            * settings.llm_price_per_million_input_tokens
    };
    let output_cost = (output_tokens_per_page * settings.batch_size as f64 / 1_000_000.0)
        * settings.llm_price_per_million_output_tokens;
    Some(format!("{:.4}", input_cost + output_cost))
}

/// Real observed average per-page token usage - `(billed_at_full_price,
/// billed_at_cache_discount, completion_tokens, is_real_data)`, fed
/// straight into `cost_per_page_usd`'s `(a + b * 0.1)` formula - preferring
/// actual usage stats over a synthetic word-count guess, same "prefer real
/// data" reasoning as `estimated_batch_cost` above. This is a steady-state
/// per-page number for budget planning ("how many total pages can this
/// budget afford," long-run), not a next-batch projection: unlike
/// `estimated_batch_cost` (which deliberately models one specific batch,
/// where only its first page pays full price for a cached prefix and the
/// rest get a discount), this assumes the static prefix is a cache hit on
/// very nearly every page once more than a handful have gone through -
/// the correct long-run average, even though it disagrees with "the next
/// batch's marginal cost" for a small `batch_size`.
///
/// For the real-data branch, `billed_at_full_price` is the average
/// *total* prompt tokens (not prompt-minus-cached - cached tokens are
/// billed independently, not a subset of prompt tokens; see
/// `admin::RequestStatsSnapshot::cumulative_llm_cost_usd`'s doc comment).
/// For the synthetic branch, it's the dynamic (never-cacheable) portion of
/// a projected page, which is a genuinely different, already-disjoint
/// quantity from the static (cacheable) portion - both branches happen to
/// feed the same downstream `(a + b * 0.1)` formula correctly.
fn estimated_tokens_per_page(
    settings: &crate::db::Settings,
    stats: &crate::admin::RequestStatsSnapshot,
) -> (f64, f64, f64, bool) {
    let has_real_data = stats.analyze_requests > 0 && stats.llm_prompt_tokens > 0;
    if has_real_data {
        let requests = stats.analyze_requests as f64;
        let avg_prompt_tokens = stats.llm_prompt_tokens as f64 / requests;
        let avg_cached_tokens = stats.llm_cached_tokens as f64 / requests;
        let avg_completion_tokens = stats.llm_completion_tokens as f64 / requests;
        return (avg_prompt_tokens, avg_cached_tokens, avg_completion_tokens, true);
    }
    if settings.max_content_words == 0 {
        return (0.0, 0.0, 0.0, false);
    }
    let input_tokens_per_page = settings.max_content_words as f64 * 1.3;
    let output_tokens_per_page = 500.0_f64;
    if settings.llm_prompt_caching_enabled {
        let analysis_config = crate::models::AnalysisConfig {
            detect_aggregator_pages: matches!(settings.near_duplicate_detection.as_str(), "llm" | "both"),
            document_types: settings.document_types.clone(),
            ..Default::default()
        };
        let static_tokens = (crate::prompt::PromptBuilder::new().cache_boundary(&analysis_config) as f64 / 4.0)
            .min(input_tokens_per_page);
        let dynamic_tokens = (input_tokens_per_page - static_tokens).max(0.0);
        (dynamic_tokens, static_tokens, output_tokens_per_page, false)
    } else {
        (input_tokens_per_page, 0.0, output_tokens_per_page, false)
    }
}

/// Dollar cost implied by a per-page token breakdown (see
/// `estimated_tokens_per_page`) at the given prices - `full_price_tokens`
/// billed in full, `discounted_tokens` billed at the ~10% cache-discount
/// rate, on top of (not subtracted from) `full_price_tokens`. Shared by the
/// server-rendered initial estimate on `/admin/llm` and, in spirit, by the
/// client-side recalculation as an admin edits the price/budget fields
/// there (see the inline script in `admin_llm.hbs`, which reimplements
/// this exact formula in JS against the same token numbers so the "pages
/// this budget affords" estimate can react without a round trip - "no need
/// to press save" to see it).
fn cost_per_page_usd(
    full_price_tokens: f64,
    discounted_tokens: f64,
    completion_tokens: f64,
    price_in: f64,
    price_out: f64,
) -> f64 {
    let input_cost = (full_price_tokens + discounted_tokens * 0.1) / 1_000_000.0 * price_in;
    let output_cost = completion_tokens / 1_000_000.0 * price_out;
    input_cost + output_cost
}

/// `GET /admin/llm`: LLM pricing, the budget cap, and a live cost/budget
/// calculator. Split out from `/admin/crawler` (which keeps batch
/// size/timeout - crawling mechanics, not cost) since this page is
/// specifically about controlling LLM spend.
pub async fn admin_llm_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let settings = if let Some(db) = &state.db {
        db.load_settings().await.unwrap_or_default()
    } else {
        crate::db::Settings::default()
    };

    let stats_snapshot = state.stats.snapshot();
    let (avg_full_price_tokens, avg_cached_tokens, avg_completion_tokens, tokens_are_real_data) =
        estimated_tokens_per_page(&settings, &stats_snapshot);
    let cost_per_page = cost_per_page_usd(
        avg_full_price_tokens,
        avg_cached_tokens,
        avg_completion_tokens,
        settings.llm_price_per_million_input_tokens,
        settings.llm_price_per_million_output_tokens,
    );
    let has_cost_estimate = cost_per_page > 0.0;
    let pages_for_budget = if cost_per_page > 0.0 { (settings.llm_max_budget_usd / cost_per_page).floor() as u64 } else { 0 };
    let spent_so_far = stats_snapshot.llm_cost_usd_since(
        settings.llm_budget_baseline_prompt_tokens,
        settings.llm_budget_baseline_completion_tokens,
        settings.llm_budget_baseline_cached_tokens,
        settings.llm_price_per_million_input_tokens,
        settings.llm_price_per_million_output_tokens,
    );
    // See `overview_stats_json`'s own comment - this is purely a read-only
    // display, computed live rather than from whatever's currently
    // persisted, so it always reflects "spend since the baseline would roll
    // to if a tick ran right now."
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let daily_spent_so_far = settings.daily_budget_gate(&stats_snapshot, &today).day_spend_usd;

    let data = serde_json::json!({
        "db_configured": state.db.is_some(),
        "llm_price_per_million_input_tokens": settings.llm_price_per_million_input_tokens,
        "llm_price_per_million_output_tokens": settings.llm_price_per_million_output_tokens,
        "llm_max_budget_usd": settings.llm_max_budget_usd,
        "has_budget": settings.llm_max_budget_usd > 0.0,
        "llm_daily_budget_usd": settings.llm_daily_budget_usd,
        "has_daily_budget": settings.llm_daily_budget_usd > 0.0,
        "daily_spent_so_far": format!("{:.4}", daily_spent_so_far),
        "daily_budget_at_limit": state.crawl_queue.is_at_daily_budget_limit(),
        "batch_size": settings.batch_size,
        "estimated_cost_per_batch": estimated_batch_cost(&settings, &stats_snapshot),
        "cost_estimate_uses_real_data": tokens_are_real_data,
        "has_cost_estimate": has_cost_estimate,
        "cost_per_page": format!("{:.6}", cost_per_page),
        "pages_for_budget": pages_for_budget,
        "spent_so_far": format!("{:.4}", spent_so_far),
        "budget_at_limit": state.crawl_queue.is_at_budget_limit(),
        // Raw per-page token estimate, for the client-side live calculator -
        // only the price/budget fields need to react instantly as an admin
        // types, and these numbers don't change without a page reload.
        // Named `_fresh_` for historical reasons - see `cost_per_page_usd`'s
        // doc comment for what these actually represent (full-price vs.
        // cache-discounted, not prompt-minus-cached).
        "avg_fresh_input_tokens": avg_full_price_tokens,
        "avg_cached_input_tokens": avg_cached_tokens,
        "avg_completion_tokens": avg_completion_tokens,
        "git_commit": state.config.git_commit,
    });

    match state.templates.render("admin_llm", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Admin LLM template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// Form body for `POST /api/admin/llm-settings`.
#[derive(Debug, Deserialize)]
pub struct LlmSettingsForm {
    #[serde(default)]
    pub llm_price_per_million_input_tokens: f64,
    #[serde(default)]
    pub llm_price_per_million_output_tokens: f64,
    #[serde(default)]
    pub llm_max_budget_usd: f64,
    #[serde(default)]
    pub llm_daily_budget_usd: f64,
}

/// Snapshot the current cumulative token counters as the budget baseline -
/// `Settings.llm_max_budget_usd` is measured from this point forward, not
/// from the app's entire lifetime (see the field doc comments on
/// `Settings.llm_budget_baseline_prompt_tokens`). Called whenever LLM
/// settings are saved (a fresh "here's my budget" from the admin) and
/// whenever the crawler is resumed (`resume_crawler_handler`) - both are a
/// clear "start counting from here" signal.
fn reset_llm_budget_baseline(settings: &mut crate::db::Settings, stats: &crate::admin::RequestStatsSnapshot) {
    settings.llm_budget_baseline_prompt_tokens = stats.llm_prompt_tokens;
    settings.llm_budget_baseline_completion_tokens = stats.llm_completion_tokens;
    settings.llm_budget_baseline_cached_tokens = stats.llm_cached_tokens;
}

/// Same idea as `reset_llm_budget_baseline`, for the *daily* budget (see
/// `Settings::llm_daily_budget_usd`). Unlike the lifetime baseline, the
/// daily one already rolls forward automatically every UTC day with no
/// admin action needed (see `Settings::daily_budget_gate`) - this is an
/// *additional* deliberate reset, called when LLM settings are saved, so an
/// admin who raises (or newly sets) the daily budget while already blocked
/// for the day doesn't have to wait for UTC midnight to see it take effect.
fn reset_llm_daily_budget_baseline(settings: &mut crate::db::Settings, stats: &crate::admin::RequestStatsSnapshot) {
    settings.llm_daily_baseline_prompt_tokens = stats.llm_prompt_tokens;
    settings.llm_daily_baseline_completion_tokens = stats.llm_completion_tokens;
    settings.llm_daily_baseline_cached_tokens = stats.llm_cached_tokens;
    settings.llm_daily_baseline_date = chrono::Utc::now().format("%Y-%m-%d").to_string();
}

/// `POST /api/admin/llm-settings`: persist LLM pricing and the budget cap.
/// Loads the existing document first and overlays just these fields - same
/// "load whole document, overlay a subset" pattern as every other settings
/// form here, so `/admin/crawler`'s batch size/timeout and everything else
/// stay untouched.
pub async fn update_llm_settings_handler(
    State(state): State<SharedState>,
    Form(form): Form<LlmSettingsForm>,
) -> impl IntoResponse {
    if let Some(db) = &state.db {
        let mut settings = db.load_settings().await.unwrap_or_default();
        settings.llm_price_per_million_input_tokens = form.llm_price_per_million_input_tokens.max(0.0);
        settings.llm_price_per_million_output_tokens = form.llm_price_per_million_output_tokens.max(0.0);
        settings.llm_max_budget_usd = form.llm_max_budget_usd.max(0.0);
        settings.llm_daily_budget_usd = form.llm_daily_budget_usd.max(0.0);
        let stats_snapshot = state.stats.snapshot();
        reset_llm_budget_baseline(&mut settings, &stats_snapshot);
        reset_llm_daily_budget_baseline(&mut settings, &stats_snapshot);

        if let Err(e) = db.save_settings(&settings).await {
            tracing::warn!("Failed to save LLM settings: {}", e);
        } else {
            state.events.push(
                "(admin)",
                "LLM settings updated",
                Some(format!(
                    "llm_price_per_million_input_tokens={}, llm_price_per_million_output_tokens={}, llm_max_budget_usd={}, llm_daily_budget_usd={}",
                    settings.llm_price_per_million_input_tokens,
                    settings.llm_price_per_million_output_tokens,
                    settings.llm_max_budget_usd,
                    settings.llm_daily_budget_usd,
                )),
            );
        }
    }
    Redirect::to("/admin/llm")
}

/// `GET /admin/crawler`: seeding controls (with the force-reindex/
/// skip-already-indexed choice), crawler-behavior settings, priority
/// indexing, and crawl exclusions.
pub async fn admin_crawler_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let settings = if let Some(db) = &state.db {
        db.load_settings().await.unwrap_or_default()
    } else {
        crate::db::Settings::default()
    };

    let exclusions = if let Some(db) = &state.db {
        db.list_exclusions().await.unwrap_or_default()
    } else {
        Vec::new()
    };

    // Only relevant to "adaptive" word-cap mode - the pool alone (shown
    // separately below) isn't the actual per-page allowance a crawl tick
    // uses; nominal + pool is, and that sum isn't obvious without doing the
    // arithmetic yourself (a page can be deferred for exceeding this exact
    // number, so it's worth showing outright rather than implied).
    let usable_document_count = if let Some(db) = &state.db {
        db.count_usable().await.unwrap_or(0)
    } else {
        0
    };
    let effective_word_allowance =
        pipeline::adaptive_allowance(settings.max_content_words, settings.adaptive_word_pool, usable_document_count);

    // Current link_only count, purely informational context for the GC
    // fields below (see `Settings::link_only_retention_days`/
    // `link_only_max_count`) - lets an admin see at a glance whether GC is
    // even relevant yet, without having to cross-reference `/admin/corpus`.
    let link_only_count = if let Some(db) = &state.db {
        db.count_link_only().await.unwrap_or(0)
    } else {
        0
    };

    let detect_aggregator_pages = matches!(settings.near_duplicate_detection.as_str(), "llm" | "both");
    let schema_preview = crate::prompt::preview_schema(&settings.document_types, detect_aggregator_pages);
    let instructions_preview = crate::prompt::preview_instructions(detect_aggregator_pages);

    let data = serde_json::json!({
        "db_configured": state.db.is_some(),
        "max_concurrent_domains": settings.max_concurrent_domains,
        "crawl_interval_secs": settings.crawl_interval_secs,
        "effective_crawl_interval_secs": if settings.crawl_interval_secs > 0 {
            settings.crawl_interval_secs
        } else {
            state.config.crawler.interval_secs
        },
        "max_indexed_pages": settings.max_indexed_pages,
        "effective_max_indexed_pages": if settings.max_indexed_pages > 0 {
            settings.max_indexed_pages
        } else {
            state.config.crawler.max_indexed_pages
        },
        "crawl_scope_override_is_default": settings.crawl_scope_override.is_empty(),
        "crawl_scope_override_is_internal": settings.crawl_scope_override == "internal",
        "crawl_scope_override_is_external": settings.crawl_scope_override == "external",
        "crawl_scope_override_is_both": settings.crawl_scope_override == "both",
        "env_crawl_scope": format!("{:?}", state.config.crawler.scope).to_lowercase(),
        "effective_crawl_scope": format!(
            "{:?}",
            crate::config::effective_scope(&settings, &state.config.crawler)
        ).to_lowercase(),
        "max_queue_size": settings.max_queue_size,
        "max_queue_domains": settings.max_queue_domains,
        "queue_len": state.crawl_queue.queue_len(),
        "store_overflow_stubs": settings.store_overflow_stubs,
        "link_only_retention_days": settings.link_only_retention_days,
        "link_only_max_count": settings.link_only_max_count,
        "revisit_link_only_before_gc": settings.revisit_link_only_before_gc,
        "link_only_count": link_only_count,
        "link_only_gc_enabled": settings.link_only_retention_days > 0 || settings.link_only_max_count > 0,
        "random_order": settings.random_order,
        "require_title": settings.require_title,
        "count_usable_only": settings.count_usable_only,
        "respect_robots_txt": settings.respect_robots_txt,
        "link_density_threshold": settings.link_density_threshold,
        "allowed_languages": settings.allowed_languages.join(", "),
        "require_html_lang_match": settings.require_html_lang_match,
        "max_content_words": settings.max_content_words,
        "min_content_words": settings.min_content_words,
        "env_min_content_words": state.config.crawler.min_content_words,
        "oversized_action_is_truncate": settings.oversized_document_action == "truncate",
        "priority_seed_mode_is_off": settings.priority_seed_mode == "off",
        "priority_seed_mode_is_seed_only": settings.priority_seed_mode == "seed_only",
        "priority_seed_mode_is_seed_and_internal": settings.priority_seed_mode == "seed_and_internal",
        "priority_seed_mode_is_seed_and_all_links": settings.priority_seed_mode == "seed_and_all_links",
        "priority_queue_len": state.priority_queue.len(),
        "crawl_link_mode_is_off": settings.crawl_link_mode == "off",
        "crawl_link_mode_is_sitemap_only": settings.crawl_link_mode == "sitemap_only",
        "crawl_link_mode_is_sitemap_and_internal": settings.crawl_link_mode == "sitemap_and_internal",
        "crawl_link_mode_is_sitemap_and_all_links": settings.crawl_link_mode == "sitemap_and_all_links",
        "near_duplicate_detection_is_off": settings.near_duplicate_detection == "off",
        "near_duplicate_detection_is_embeddings": settings.near_duplicate_detection == "embeddings",
        "near_duplicate_detection_is_llm": settings.near_duplicate_detection == "llm",
        "near_duplicate_detection_is_both": settings.near_duplicate_detection == "both",
        "near_duplicate_similarity_threshold": settings.near_duplicate_similarity_threshold,
        "min_quality_total_enabled": settings.min_quality_total_enabled,
        "min_quality_total": settings.min_quality_total,
        "document_types": settings.document_types.join(", "),
        "non_html_extensions": settings.non_html_extensions.join(", "),
        "llm_prompt_caching_enabled": settings.llm_prompt_caching_enabled,
        "max_content_words_mode_is_off": settings.max_content_words_mode == "off",
        "max_content_words_mode_is_adaptive": settings.max_content_words_mode == "adaptive",
        "max_content_words_mode_is_fixed": settings.max_content_words_mode != "off" && settings.max_content_words_mode != "adaptive",
        "adaptive_word_pool": format!("{:.0}", settings.adaptive_word_pool),
        "effective_word_allowance": effective_word_allowance,
        "adaptive_pool_is_active": usable_document_count >= pipeline::ADAPTIVE_MIN_INDEXED_PAGES,
        "adaptive_min_indexed_pages": pipeline::ADAPTIVE_MIN_INDEXED_PAGES,
        "usable_document_count": usable_document_count,
        "batch_processing_enabled": settings.batch_processing_enabled,
        "batch_size": settings.batch_size,
        "batch_timeout_hours": settings.batch_timeout_hours,
        "schema_preview": schema_preview,
        "instructions_preview": instructions_preview,
        // `state.config.llm` is only `None` in `ServiceMode::Ui`, which
        // doesn't mount the admin UI at all (see `api::api_router`) - these
        // render as blank fields rather than failing the whole page if that
        // assumption is ever wrong.
        "llm_backend": state.config.llm.as_ref().map(|c| format!("{:?}", c.backend_type)),
        "llm_model": state.config.llm.as_ref().map(|c| c.model.clone()),
        "llm_timeout_secs": state.config.llm.as_ref().map(|c| c.timeout),
        "env_llm_backend_set": std::env::var("LLM_BACKEND").is_ok(),
        "env_llm_api_key_set": std::env::var("LLM_API_KEY").is_ok(),
        "env_llm_model_set": std::env::var("LLM_MODEL").is_ok(),
        "env_llm_timeout_set": std::env::var("LLM_TIMEOUT").is_ok(),
        "llm_index_configured": state.config.llm_index.is_some(),
        "llm_index_backend": state.config.llm_index.as_ref().map(|c| format!("{:?}", c.backend_type)),
        "llm_index_model": state.config.llm_index.as_ref().map(|c| c.model.clone()),
        "llm_index_timeout_secs": state.config.llm_index.as_ref().map(|c| c.timeout),
        "env_llm_index_backend_set": std::env::var("LLM_INDEX_BACKEND").is_ok(),
        "env_llm_index_api_key_set": std::env::var("LLM_INDEX_API_KEY").is_ok(),
        "env_llm_index_model_set": std::env::var("LLM_INDEX_MODEL").is_ok(),
        "env_llm_index_timeout_set": std::env::var("LLM_INDEX_TIMEOUT").is_ok(),
        "env_semantic_search_enabled": state.semantic.is_some(),
        "exclusion_count": exclusions.len(),
        "exclusions": exclusions,
        "interval_secs": state.config.crawler.interval_secs,
        "git_commit": state.config.git_commit,
    });

    match state.templates.render("admin_crawler", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Admin crawler template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// `GET /admin/search`: search algorithm, ranking weights, search focus
/// (toggleable badges over every currently-indexed type/topic), admin score
/// display, and semantic-search status/backfill.
pub async fn admin_search_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let settings = if let Some(db) = &state.db {
        db.load_settings().await.unwrap_or_default()
    } else {
        crate::db::Settings::default()
    };

    // Every distinct type/topic that exists anywhere in the corpus,
    // regardless of the *current* focus - an admin needs to see (and be
    // able to re-enable) options that are currently excluded, not just the
    // ones a focus filter would currently let through.
    const MAX_BADGE_OPTIONS: usize = 300;
    let (type_options, topic_options) = if let Some(db) = &state.db {
        let unfiltered = crate::db::Settings::default();
        let types = db
            .type_counts(MAX_BADGE_OPTIONS, &unfiltered)
            .await
            .unwrap_or_default();
        let topics = db
            .topic_counts(MAX_BADGE_OPTIONS, &unfiltered)
            .await
            .unwrap_or_default();
        let type_options: Vec<serde_json::Value> = types
            .into_iter()
            .map(|(name, count)| {
                let checked = settings.search_focus_types.iter().any(|f| f.eq_ignore_ascii_case(&name));
                serde_json::json!({ "name": name, "count": count, "checked": checked })
            })
            .collect();
        let topic_options: Vec<serde_json::Value> = topics
            .into_iter()
            .map(|(name, count)| {
                let checked = settings.search_focus_topics.iter().any(|f| f.eq_ignore_ascii_case(&name));
                serde_json::json!({ "name": name, "count": count, "checked": checked })
            })
            .collect();
        (type_options, topic_options)
    } else {
        (Vec::new(), Vec::new())
    };

    let data = serde_json::json!({
        "db_configured": state.db.is_some(),
        "search_mode_is_hybrid": settings.search_mode != "keyword_only" && settings.search_mode != "semantic_only",
        "search_mode_is_keyword_only": settings.search_mode == "keyword_only",
        "search_mode_is_semantic_only": settings.search_mode == "semantic_only",
        "semantic_min_similarity": settings.semantic_min_similarity,
        "keyword_min_score": settings.keyword_min_score,
        "quality_ranking_enabled": settings.quality_ranking_enabled,
        "ranking_strategy_is_relevance_first": settings.ranking_strategy != "quality_first" && settings.ranking_strategy != "fusion",
        "ranking_strategy_is_quality_first": settings.ranking_strategy == "quality_first",
        "ranking_strategy_is_fusion": settings.ranking_strategy == "fusion",
        "ranking_quality_influence": settings.ranking_quality_influence,
        "ranking_weight_answer_quality": settings.ranking_weight_answer_quality,
        "ranking_weight_evidence_quality": settings.ranking_weight_evidence_quality,
        "ranking_weight_solving_quality": settings.ranking_weight_solving_quality,
        "ranking_weight_unanswered_penalty": settings.ranking_weight_unanswered_penalty,
        "ranking_weight_unsupported_claims_penalty": settings.ranking_weight_unsupported_claims_penalty,
        "ranking_weight_limitations": settings.ranking_weight_limitations,
        "ranking_weight_warnings": settings.ranking_weight_warnings,
        "ranking_weight_paywall": settings.ranking_weight_paywall,
        "ranking_weight_low_citations": settings.ranking_weight_low_citations,
        "type_options": type_options,
        "topic_options": topic_options,
        "env_semantic_search_enabled": state.semantic.is_some(),
        "env_semantic_configured": state.config.semantic.is_some(),
        "git_commit": state.config.git_commit,
    });

    match state.templates.render("admin_search", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Admin search template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// Tolerant integer deserializer for a form field whose HTML input may be
/// left blank: an empty `<input type="number">` submits `name=` with no
/// value, not an absent key - `#[serde(default)]` alone doesn't cover that
/// case, since it only supplies a fallback when the key is missing
/// entirely, not when it's present but empty (a bare `usize` deserializer
/// rejects an empty string outright: "cannot parse integer from empty
/// string", failing the *whole* form, not just this field). Blank means 0
/// here, matching the "0 = fall back to a default elsewhere" convention
/// every other optional numeric setting in this codebase already uses.
fn deserialize_blank_as_zero<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    if s.trim().is_empty() {
        return Ok(0);
    }
    s.trim().parse::<usize>().map_err(serde::de::Error::custom)
}

/// Form body for `POST /api/admin/crawler-settings`. Checkbox fields use
/// `#[serde(default)]` because an unchecked HTML checkbox simply isn't
/// submitted at all - its absence must mean `false`, not a parse error.
#[derive(Debug, Deserialize)]
pub struct CrawlerSettingsForm {
    pub max_concurrent_domains: usize,
    #[serde(default)]
    pub crawl_interval_secs: u64,
    #[serde(default)]
    pub max_indexed_pages: u64,
    #[serde(default)]
    pub crawl_scope_override: String,
    #[serde(default)]
    pub max_queue_size: usize,
    #[serde(default)]
    pub max_queue_domains: usize,
    #[serde(default)]
    pub store_overflow_stubs: bool,
    #[serde(default)]
    pub link_only_retention_days: u64,
    #[serde(default)]
    pub link_only_max_count: u64,
    #[serde(default)]
    pub revisit_link_only_before_gc: bool,
    #[serde(default)]
    pub random_order: bool,
    #[serde(default)]
    pub require_title: bool,
    #[serde(default)]
    pub count_usable_only: bool,
    #[serde(default)]
    pub respect_robots_txt: bool,
    #[serde(default)]
    pub link_density_threshold: f64,
    #[serde(default)]
    pub allowed_languages: String,
    #[serde(default)]
    pub require_html_lang_match: bool,
    pub max_content_words: usize,
    #[serde(default, deserialize_with = "deserialize_blank_as_zero")]
    pub min_content_words: usize,
    #[serde(default)]
    pub oversized_document_action: String,
    #[serde(default)]
    pub priority_seed_mode: String,
    #[serde(default)]
    pub crawl_link_mode: String,
    #[serde(default)]
    pub near_duplicate_detection: String,
    pub near_duplicate_similarity_threshold: f64,
    #[serde(default)]
    pub min_quality_total_enabled: bool,
    #[serde(default)]
    pub min_quality_total: f64,
    #[serde(default)]
    pub document_types: String,
    #[serde(default)]
    pub non_html_extensions: String,
    #[serde(default)]
    pub max_content_words_mode: String,
    #[serde(default)]
    pub batch_processing_enabled: bool,
    #[serde(default)]
    pub batch_size: usize,
    #[serde(default)]
    pub batch_timeout_hours: u64,
    #[serde(default)]
    pub llm_prompt_caching_enabled: bool,
}

/// `POST /api/admin/crawler-settings`: persist the crawler-related subset
/// of runtime settings. Loads the existing document first and overlays
/// just these fields, so search-related settings (and `crawler_paused`,
/// set separately via the pause/resume buttons) are preserved untouched -
/// same reasoning as the old single-form handler's `crawler_paused`
/// preservation, generalized now that settings are split across two forms.
pub async fn update_crawler_settings_handler(
    State(state): State<SharedState>,
    Form(form): Form<CrawlerSettingsForm>,
) -> impl IntoResponse {
    if let Some(db) = &state.db {
        let mut settings = db.load_settings().await.unwrap_or_default();

        settings.max_concurrent_domains = form.max_concurrent_domains.max(1);
        settings.crawl_interval_secs = form.crawl_interval_secs;
        settings.max_indexed_pages = form.max_indexed_pages;
        settings.crawl_scope_override = match form.crawl_scope_override.as_str() {
            "internal" => "internal",
            "external" => "external",
            "both" => "both",
            _ => "",
        }
        .to_string();
        settings.max_queue_size = form.max_queue_size.max(1);
        settings.max_queue_domains = form.max_queue_domains;
        settings.store_overflow_stubs = form.store_overflow_stubs;
        settings.link_only_retention_days = form.link_only_retention_days;
        settings.link_only_max_count = form.link_only_max_count;
        settings.revisit_link_only_before_gc = form.revisit_link_only_before_gc;
        settings.random_order = form.random_order;
        settings.require_title = form.require_title;
        settings.count_usable_only = form.count_usable_only;
        settings.respect_robots_txt = form.respect_robots_txt;
        settings.link_density_threshold = form.link_density_threshold.max(0.0);
        settings.allowed_languages = form
            .allowed_languages
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        settings.require_html_lang_match = form.require_html_lang_match;
        settings.max_content_words = form.max_content_words;
        settings.min_content_words = form.min_content_words;
        settings.oversized_document_action = if form.oversized_document_action == "truncate" {
            "truncate".to_string()
        } else {
            "skip".to_string()
        };
        settings.priority_seed_mode = match form.priority_seed_mode.as_str() {
            "seed_only" => "seed_only",
            "seed_and_internal" => "seed_and_internal",
            "seed_and_all_links" => "seed_and_all_links",
            _ => "off",
        }
        .to_string();
        settings.crawl_link_mode = match form.crawl_link_mode.as_str() {
            "sitemap_only" => "sitemap_only",
            "sitemap_and_internal" => "sitemap_and_internal",
            "sitemap_and_all_links" => "sitemap_and_all_links",
            _ => "off",
        }
        .to_string();
        settings.near_duplicate_detection = match form.near_duplicate_detection.as_str() {
            "embeddings" => "embeddings",
            "llm" => "llm",
            "both" => "both",
            _ => "off",
        }
        .to_string();
        settings.near_duplicate_similarity_threshold =
            form.near_duplicate_similarity_threshold.clamp(-1.0, 1.0);
        settings.min_quality_total_enabled = form.min_quality_total_enabled;
        settings.min_quality_total = form.min_quality_total;
        let document_types: Vec<String> = form
            .document_types
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !document_types.is_empty() {
            settings.document_types = document_types;
        }
        let non_html_extensions: Vec<String> = form
            .non_html_extensions
            .split(',')
            .map(|s| s.trim().trim_start_matches('.').to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !non_html_extensions.is_empty() {
            settings.non_html_extensions = non_html_extensions;
        }
        settings.max_content_words_mode = match form.max_content_words_mode.as_str() {
            "off" => "off",
            "adaptive" => "adaptive",
            _ => "fixed",
        }
        .to_string();
        settings.batch_processing_enabled = form.batch_processing_enabled;
        settings.batch_size = form.batch_size.max(1);
        settings.batch_timeout_hours = form.batch_timeout_hours.max(1);
        settings.llm_prompt_caching_enabled = form.llm_prompt_caching_enabled;

        if let Err(e) = db.save_settings(&settings).await {
            tracing::warn!("Failed to save crawler settings: {}", e);
        } else {
            state.events.push(
                "(admin)",
                "crawler settings updated",
                Some(format!(
                    "max_concurrent_domains={}, crawl_interval_secs={}, max_indexed_pages={}, crawl_scope_override={:?}, max_queue_size={}, max_queue_domains={}, store_overflow_stubs={}, link_only_retention_days={}, link_only_max_count={}, revisit_link_only_before_gc={}, random_order={}, require_title={}, count_usable_only={}, respect_robots_txt={}, link_density_threshold={}, allowed_languages={:?}, require_html_lang_match={}, max_content_words={}, min_content_words={}, oversized_document_action={}, max_content_words_mode={}, priority_seed_mode={}, crawl_link_mode={}, near_duplicate_detection={}, near_duplicate_similarity_threshold={}, min_quality_total_enabled={}, min_quality_total={}, document_types={:?}, non_html_extensions={:?}, batch_processing_enabled={}, batch_size={}, batch_timeout_hours={}, llm_prompt_caching_enabled={}",
                    settings.max_concurrent_domains,
                    settings.crawl_interval_secs,
                    settings.max_indexed_pages,
                    settings.crawl_scope_override,
                    settings.max_queue_size,
                    settings.max_queue_domains,
                    settings.store_overflow_stubs,
                    settings.link_only_retention_days,
                    settings.link_only_max_count,
                    settings.revisit_link_only_before_gc,
                    settings.random_order,
                    settings.require_title,
                    settings.count_usable_only,
                    settings.respect_robots_txt,
                    settings.link_density_threshold,
                    settings.allowed_languages,
                    settings.require_html_lang_match,
                    settings.max_content_words,
                    settings.min_content_words,
                    settings.oversized_document_action,
                    settings.max_content_words_mode,
                    settings.priority_seed_mode,
                    settings.crawl_link_mode,
                    settings.near_duplicate_detection,
                    settings.near_duplicate_similarity_threshold,
                    settings.min_quality_total_enabled,
                    settings.min_quality_total,
                    settings.document_types,
                    settings.non_html_extensions,
                    settings.batch_processing_enabled,
                    settings.batch_size,
                    settings.batch_timeout_hours,
                    settings.llm_prompt_caching_enabled,
                )),
            );
        }
    }
    Redirect::to("/admin/crawler")
}

/// Form body for `POST /api/admin/search-settings`, deliberately *without*
/// `search_focus_types`/`search_focus_topics` - see
/// `update_search_settings_handler` for why those two are parsed
/// separately from the raw body instead of through this struct.
#[derive(Debug, Deserialize)]
pub struct SearchSettingsForm {
    #[serde(default)]
    pub search_mode: String,
    pub semantic_min_similarity: f64,
    pub keyword_min_score: f64,
    #[serde(default)]
    pub quality_ranking_enabled: bool,
    #[serde(default)]
    pub ranking_strategy: String,
    pub ranking_quality_influence: f64,
    pub ranking_weight_answer_quality: f64,
    pub ranking_weight_evidence_quality: f64,
    pub ranking_weight_solving_quality: f64,
    pub ranking_weight_unanswered_penalty: f64,
    pub ranking_weight_unsupported_claims_penalty: f64,
    pub ranking_weight_limitations: f64,
    pub ranking_weight_warnings: f64,
    #[serde(default)]
    pub ranking_weight_paywall: f64,
    #[serde(default)]
    pub ranking_weight_low_citations: f64,
}

/// Every value submitted for `key` in a `application/x-www-form-urlencoded`
/// body, in order - used for `search_focus_types`/`search_focus_topics`,
/// the toggleable-badge checkbox groups on `/admin/search`.
///
/// `axum::Form` (backed by `serde_urlencoded`) can't represent this as a
/// plain `Vec<String>` struct field: `serde_urlencoded` surfaces the body
/// as a map, and a repeated key is a "duplicate field" error there
/// regardless of the target field's type - it has no concept of collecting
/// repeats into a sequence. That's what broke saving search settings the
/// moment an admin toggled even a *single* focus badge on (one occurrence
/// of the key), and it would have broken just as surely with two or more.
/// Parsing the raw body with `url::form_urlencoded` directly - the same
/// crate `axum::Form` itself uses to tokenize the body before handing it to
/// `serde_urlencoded` - sidesteps the problem entirely.
fn form_values(body: &[u8], key: &str) -> Vec<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .collect()
}

/// `POST /api/admin/search-settings`: persist the search-related subset of
/// runtime settings - see `update_crawler_settings_handler` on why this
/// loads-then-overlays instead of building a fresh `Settings` literal.
/// Takes the raw body rather than an `axum::Form` extractor so
/// `search_focus_types`/`search_focus_topics` can be pulled out with
/// `form_values` first (see its doc comment) before the rest is decoded
/// normally via `serde_urlencoded` - which silently ignores whatever
/// key(s) it doesn't recognize, duplicates included, since `SearchSettingsForm`
/// no longer declares those two fields at all.
pub async fn update_search_settings_handler(
    State(state): State<SharedState>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let form: SearchSettingsForm = match serde_urlencoded::from_bytes(&body) {
        Ok(form) => form,
        Err(e) => {
            tracing::warn!("Failed to parse search settings form: {}", e);
            return (StatusCode::BAD_REQUEST, "Invalid form data").into_response();
        }
    };
    let focus_types = form_values(&body, "search_focus_types");
    let focus_topics = form_values(&body, "search_focus_topics");

    if let Some(db) = &state.db {
        let mut settings = db.load_settings().await.unwrap_or_default();

        settings.search_mode = match form.search_mode.as_str() {
            "keyword_only" => "keyword_only",
            "semantic_only" => "semantic_only",
            _ => "hybrid",
        }
        .to_string();
        settings.semantic_min_similarity = form.semantic_min_similarity.clamp(-1.0, 1.0);
        settings.keyword_min_score = form.keyword_min_score.max(0.0);
        settings.quality_ranking_enabled = form.quality_ranking_enabled;
        settings.ranking_strategy = match form.ranking_strategy.as_str() {
            "quality_first" => "quality_first",
            "fusion" => "fusion",
            _ => "relevance_first",
        }
        .to_string();
        // Overall influence is a fraction/cap on how much quality can move a
        // relevance score, not a per-dimension weight - negative doesn't
        // have a sensible meaning here, so this one alone stays clamped.
        settings.ranking_quality_influence = form.ranking_quality_influence.max(0.0);
        // Per-dimension weights may be any sign - a negative weight flips
        // that dimension's effect (see weighted_quality_norm). No clamping.
        settings.ranking_weight_answer_quality = form.ranking_weight_answer_quality;
        settings.ranking_weight_evidence_quality = form.ranking_weight_evidence_quality;
        settings.ranking_weight_solving_quality = form.ranking_weight_solving_quality;
        settings.ranking_weight_unanswered_penalty = form.ranking_weight_unanswered_penalty;
        settings.ranking_weight_unsupported_claims_penalty =
            form.ranking_weight_unsupported_claims_penalty;
        settings.ranking_weight_limitations = form.ranking_weight_limitations;
        settings.ranking_weight_warnings = form.ranking_weight_warnings;
        settings.ranking_weight_paywall = form.ranking_weight_paywall;
        settings.ranking_weight_low_citations = form.ranking_weight_low_citations;
        settings.search_focus_types = focus_types
            .into_iter()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        settings.search_focus_topics = focus_topics
            .into_iter()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        if let Err(e) = db.save_settings(&settings).await {
            tracing::warn!("Failed to save search settings: {}", e);
        } else {
            state.events.push(
                "(admin)",
                "search settings updated",
                Some(format!(
                    "search_mode={}, semantic_min_similarity={}, keyword_min_score={}, quality_ranking_enabled={}, ranking_strategy={}, ranking_quality_influence={}, ranking_weights=[answer={}, evidence={}, solving={}, unanswered={}, unsupported={}, limitations={}, warnings={}, paywall={}, low_citations={}], search_focus_types={:?}, search_focus_topics={:?}",
                    settings.search_mode,
                    settings.semantic_min_similarity,
                    settings.keyword_min_score,
                    settings.quality_ranking_enabled,
                    settings.ranking_strategy,
                    settings.ranking_quality_influence,
                    settings.ranking_weight_answer_quality,
                    settings.ranking_weight_evidence_quality,
                    settings.ranking_weight_solving_quality,
                    settings.ranking_weight_unanswered_penalty,
                    settings.ranking_weight_unsupported_claims_penalty,
                    settings.ranking_weight_limitations,
                    settings.ranking_weight_warnings,
                    settings.ranking_weight_paywall,
                    settings.ranking_weight_low_citations,
                    settings.search_focus_types,
                    settings.search_focus_topics,
                )),
            );
        }
    }
    Redirect::to("/admin/search").into_response()
}

/// Form body for `POST /api/admin/ui-settings` - which result-card badges
/// `Settings.show_badge_*` shows to **every visitor**. Deliberately
/// *without* `landing_page_types`/`landing_page_topics` - see
/// `update_ui_settings_handler` for why those two are parsed separately
/// from the raw body instead of through this struct (same reason as
/// `search_focus_types`/`search_focus_topics` on `SearchSettingsForm`).
#[derive(Debug, Deserialize)]
pub struct UiSettingsForm {
    #[serde(default)]
    pub show_badge_type: bool,
    #[serde(default)]
    pub show_badge_topic: bool,
    #[serde(default)]
    pub show_badge_confidence: bool,
    #[serde(default)]
    pub show_badge_qualities: bool,
    #[serde(default)]
    pub show_badge_penalties: bool,
    #[serde(default)]
    pub show_badge_limitations: bool,
    #[serde(default)]
    pub show_badge_warnings: bool,
    #[serde(default)]
    pub show_badge_paywall: bool,
    #[serde(default)]
    pub show_badge_citations: bool,
    #[serde(default)]
    pub show_badge_relevance: bool,
    #[serde(default)]
    pub show_badge_education_level: bool,
    #[serde(default)]
    pub show_badge_stance: bool,
    #[serde(default)]
    pub show_badge_language: bool,
    #[serde(default)]
    pub show_badge_promotional: bool,
    #[serde(default)]
    pub show_summary: bool,
    #[serde(default)]
    pub show_authors: bool,
    #[serde(default)]
    pub show_result_url: bool,
    #[serde(default)]
    pub show_detail_sections: bool,
    #[serde(default)]
    pub show_section_problems: bool,
    #[serde(default)]
    pub show_section_entities: bool,
    #[serde(default)]
    pub show_section_related_topics: bool,
    pub max_displayed_types: usize,
    pub max_displayed_topics: usize,
}

/// `GET /admin/settings/ui`: result-card badge visibility (shown to every
/// visitor - see `Settings.show_badge_*`). Split out from `/admin/search`
/// since neither of these governs search *behavior* - only how a result
/// card is drawn.
pub async fn admin_settings_ui_handler(State(state): State<SharedState>) -> impl IntoResponse {
    let settings = if let Some(db) = &state.db {
        db.load_settings().await.unwrap_or_default()
    } else {
        crate::db::Settings::default()
    };

    // Candidates for "landing page types/topics" are deliberately fetched
    // WITH search-focus filtering applied (unlike /admin/search's own
    // type_options/topic_options, which use an unfiltered Settings on
    // purpose) - a type/topic search focus already excludes can never be a
    // landing-page candidate either, so it must not even be selectable
    // here.
    const MAX_BADGE_OPTIONS: usize = 300;
    let (landing_type_options, landing_topic_options) = if let Some(db) = &state.db {
        let types = db.type_counts(MAX_BADGE_OPTIONS, &settings).await.unwrap_or_default();
        let topics = db.topic_counts(MAX_BADGE_OPTIONS, &settings).await.unwrap_or_default();
        let type_options: Vec<serde_json::Value> = types
            .into_iter()
            .map(|(name, count)| {
                let checked = settings.landing_page_types.iter().any(|f| f.eq_ignore_ascii_case(&name));
                serde_json::json!({ "name": name, "count": count, "checked": checked })
            })
            .collect();
        let topic_options: Vec<serde_json::Value> = topics
            .into_iter()
            .map(|(name, count)| {
                let checked = settings.landing_page_topics.iter().any(|f| f.eq_ignore_ascii_case(&name));
                serde_json::json!({ "name": name, "count": count, "checked": checked })
            })
            .collect();
        (type_options, topic_options)
    } else {
        (Vec::new(), Vec::new())
    };

    let data = serde_json::json!({
        "db_configured": state.db.is_some(),
        "show_badge_type": settings.show_badge_type,
        "show_badge_topic": settings.show_badge_topic,
        "show_badge_confidence": settings.show_badge_confidence,
        "show_badge_qualities": settings.show_badge_qualities,
        "show_badge_penalties": settings.show_badge_penalties,
        "show_badge_limitations": settings.show_badge_limitations,
        "show_badge_warnings": settings.show_badge_warnings,
        "show_badge_paywall": settings.show_badge_paywall,
        "show_badge_citations": settings.show_badge_citations,
        "show_badge_relevance": settings.show_badge_relevance,
        "show_badge_education_level": settings.show_badge_education_level,
        "show_badge_stance": settings.show_badge_stance,
        "show_badge_language": settings.show_badge_language,
        "show_badge_promotional": settings.show_badge_promotional,
        "show_summary": settings.show_summary,
        "show_authors": settings.show_authors,
        "show_result_url": settings.show_result_url,
        "show_detail_sections": settings.show_detail_sections,
        "show_section_problems": settings.show_section_problems,
        "show_section_entities": settings.show_section_entities,
        "show_section_related_topics": settings.show_section_related_topics,
        "max_displayed_types": settings.max_displayed_types,
        "max_displayed_topics": settings.max_displayed_topics,
        "landing_type_options": landing_type_options,
        "landing_topic_options": landing_topic_options,
        "git_commit": state.config.git_commit,
    });

    match state.templates.render("admin_settings_ui", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Admin settings/ui template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// `POST /api/admin/ui-settings`: persist this page's subset of runtime
/// settings - see `update_crawler_settings_handler` on why this
/// loads-then-overlays instead of building a fresh `Settings` literal.
/// Takes the raw body rather than an `axum::Form` extractor so
/// `landing_page_types`/`landing_page_topics` can be pulled out with
/// `form_values` first (see its doc comment), same pattern as
/// `update_search_settings_handler`'s `search_focus_types`/`search_focus_topics`.
pub async fn update_ui_settings_handler(
    State(state): State<SharedState>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let form: UiSettingsForm = match serde_urlencoded::from_bytes(&body) {
        Ok(form) => form,
        Err(e) => {
            tracing::warn!("Failed to parse UI settings form: {}", e);
            return (StatusCode::BAD_REQUEST, "Invalid form data").into_response();
        }
    };
    let landing_types = form_values(&body, "landing_page_types");
    let landing_topics = form_values(&body, "landing_page_topics");

    if let Some(db) = &state.db {
        let mut settings = db.load_settings().await.unwrap_or_default();

        settings.show_badge_type = form.show_badge_type;
        settings.show_badge_topic = form.show_badge_topic;
        settings.show_badge_confidence = form.show_badge_confidence;
        settings.show_badge_qualities = form.show_badge_qualities;
        settings.show_badge_penalties = form.show_badge_penalties;
        settings.show_badge_limitations = form.show_badge_limitations;
        settings.show_badge_warnings = form.show_badge_warnings;
        settings.show_badge_paywall = form.show_badge_paywall;
        settings.show_badge_citations = form.show_badge_citations;
        settings.show_badge_relevance = form.show_badge_relevance;
        settings.show_badge_education_level = form.show_badge_education_level;
        settings.show_badge_stance = form.show_badge_stance;
        settings.show_badge_language = form.show_badge_language;
        settings.show_badge_promotional = form.show_badge_promotional;
        settings.show_summary = form.show_summary;
        settings.show_authors = form.show_authors;
        settings.show_result_url = form.show_result_url;
        settings.show_detail_sections = form.show_detail_sections;
        settings.show_section_problems = form.show_section_problems;
        settings.show_section_entities = form.show_section_entities;
        settings.show_section_related_topics = form.show_section_related_topics;
        settings.max_displayed_types = form.max_displayed_types;
        settings.max_displayed_topics = form.max_displayed_topics;
        settings.landing_page_types = landing_types
            .into_iter()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        settings.landing_page_topics = landing_topics
            .into_iter()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        if let Err(e) = db.save_settings(&settings).await {
            tracing::warn!("Failed to save UI settings: {}", e);
        } else {
            state.events.push(
                "(admin)",
                "UI settings updated",
                Some(format!(
                    "show_badges=[type={}, topic={}, confidence={}, qualities={}, penalties={}, limitations={}, warnings={}, paywall={}, citations={}, relevance={}, education_level={}, stance={}, language={}, promotional={}], show_card=[summary={}, authors={}, result_url={}, detail_sections={}, section_problems={}, section_entities={}, section_related_topics={}], max_displayed_types={}, max_displayed_topics={}, landing_page_types={:?}, landing_page_topics={:?}",
                    settings.show_badge_type,
                    settings.show_badge_topic,
                    settings.show_badge_confidence,
                    settings.show_badge_qualities,
                    settings.show_badge_penalties,
                    settings.show_badge_limitations,
                    settings.show_badge_warnings,
                    settings.show_badge_paywall,
                    settings.show_badge_citations,
                    settings.show_badge_relevance,
                    settings.show_badge_education_level,
                    settings.show_badge_stance,
                    settings.show_badge_language,
                    settings.show_badge_promotional,
                    settings.show_summary,
                    settings.show_authors,
                    settings.show_result_url,
                    settings.show_detail_sections,
                    settings.show_section_problems,
                    settings.show_section_entities,
                    settings.show_section_related_topics,
                    settings.max_displayed_types,
                    settings.max_displayed_topics,
                    settings.landing_page_types,
                    settings.landing_page_topics,
                )),
            );
        }
    }
    Redirect::to("/admin/settings/ui").into_response()
}

#[cfg(test)]
mod tests {
    use super::{
        build_corpus_query_filter, estimated_batch_cost, form_values, reset_llm_budget_baseline, CrawlerSettingsForm,
    };
    use crate::api::{build_state, create_router};
    use crate::config::{AdminConfig, AppConfig};
    use crate::db::Settings;
    use axum::body::Body;
    use axum::http::StatusCode;
    use http::Request;
    use std::collections::HashMap;
    use tower::ServiceExt;

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// Regression test: an empty `<input type="number" name="min_content_words">`
    /// submits `min_content_words=` (present, empty), not an absent key -
    /// this used to fail deserialization of the *entire* crawler-settings
    /// form with "cannot parse integer from empty string" the moment that
    /// field was left blank (which the admin_crawler.hbs template did by
    /// design whenever the value was 0), blocking every other setting on
    /// that page from being saved too.
    #[test]
    fn crawler_settings_form_accepts_an_empty_min_content_words_field() {
        let body = "max_concurrent_domains=1&max_content_words=8000&\
                     near_duplicate_similarity_threshold=0.85&min_content_words=";
        let form: CrawlerSettingsForm = serde_urlencoded::from_str(body).unwrap();
        assert_eq!(form.min_content_words, 0);
    }

    #[test]
    fn crawler_settings_form_parses_a_real_min_content_words_value() {
        let body = "max_concurrent_domains=1&max_content_words=8000&\
                     near_duplicate_similarity_threshold=0.85&min_content_words=250";
        let form: CrawlerSettingsForm = serde_urlencoded::from_str(body).unwrap();
        assert_eq!(form.min_content_words, 250);
    }

    #[test]
    fn reset_llm_budget_baseline_snapshots_current_token_counts() {
        let mut settings = Settings::default();
        let stats = crate::admin::RequestStatsSnapshot {
            llm_prompt_tokens: 7_906_965,
            llm_completion_tokens: 1_546_478,
            llm_cached_tokens: 8_321_280,
            ..Default::default()
        };
        reset_llm_budget_baseline(&mut settings, &stats);
        assert_eq!(settings.llm_budget_baseline_prompt_tokens, 7_906_965);
        assert_eq!(settings.llm_budget_baseline_completion_tokens, 1_546_478);
        assert_eq!(settings.llm_budget_baseline_cached_tokens, 8_321_280);

        // Spend measured from this baseline is zero until *more* usage
        // accrues - this is exactly what makes saving LLM settings (or
        // resuming the crawler) on a corpus with pre-existing usage not
        // show as instantly over budget.
        assert_eq!(
            stats.llm_cost_usd_since(
                settings.llm_budget_baseline_prompt_tokens,
                settings.llm_budget_baseline_completion_tokens,
                settings.llm_budget_baseline_cached_tokens,
                10.0,
                30.0,
            ),
            0.0
        );
    }

    #[test]
    fn corpus_query_filter_is_empty_when_nothing_is_submitted() {
        let filter = build_corpus_query_filter(&HashMap::new());
        assert_eq!(filter, mongodb::bson::doc! {});
    }

    #[test]
    fn corpus_query_filter_str_field_is_a_case_insensitive_contains_match() {
        let filter = build_corpus_query_filter(&params(&[("title", "Hello")]));
        assert_eq!(
            filter,
            mongodb::bson::doc! { "$and": [
                { "title": { "$regex": "Hello", "$options": "i" } },
            ] }
        );
    }

    #[test]
    fn corpus_query_filter_num_field_defaults_to_eq_when_op_is_missing() {
        let filter = build_corpus_query_filter(&params(&[("word_count_val", "500")]));
        assert_eq!(
            filter,
            mongodb::bson::doc! { "$and": [
                { "word_count": { "$eq": 500.0 } },
            ] }
        );
    }

    #[test]
    fn corpus_query_filter_num_field_respects_gt_and_lt() {
        let gt = build_corpus_query_filter(&params(&[
            ("analysis.promotional_op", "gt"),
            ("analysis.promotional_val", "0.7"),
        ]));
        assert_eq!(
            gt,
            mongodb::bson::doc! { "$and": [
                { "analysis.promotional": { "$gt": 0.7 } },
            ] }
        );

        let lt = build_corpus_query_filter(&params(&[
            ("word_count_op", "lt"),
            ("word_count_val", "100"),
        ]));
        assert_eq!(
            lt,
            mongodb::bson::doc! { "$and": [
                { "word_count": { "$lt": 100.0 } },
            ] }
        );
    }

    #[test]
    fn corpus_query_filter_num_field_with_unparseable_value_is_ignored() {
        let filter = build_corpus_query_filter(&params(&[("word_count_val", "not-a-number")]));
        assert_eq!(filter, mongodb::bson::doc! {});
    }

    #[test]
    fn corpus_query_filter_bool_field_true_false_and_either() {
        let true_filter = build_corpus_query_filter(&params(&[("analysis.is_paywalled", "true")]));
        assert_eq!(
            true_filter,
            mongodb::bson::doc! { "$and": [{ "analysis.is_paywalled": true }] }
        );

        let false_filter = build_corpus_query_filter(&params(&[("analysis.is_paywalled", "false")]));
        assert_eq!(
            false_filter,
            mongodb::bson::doc! { "$and": [{ "analysis.is_paywalled": false }] }
        );

        // Anything other than exactly "true"/"false" (including absent, or an
        // empty string from the "Either" radio option) leaves the field out
        // of the filter entirely - "either" must not become "match both".
        let either_filter = build_corpus_query_filter(&params(&[("analysis.is_paywalled", "")]));
        assert_eq!(either_filter, mongodb::bson::doc! {});
    }

    #[test]
    fn corpus_query_filter_combines_multiple_fields_with_and() {
        let filter = build_corpus_query_filter(&params(&[
            ("title", "Hello"),
            ("analysis.promotional_op", "gt"),
            ("analysis.promotional_val", "0.7"),
        ]));
        assert_eq!(
            filter,
            mongodb::bson::doc! { "$and": [
                { "title": { "$regex": "Hello", "$options": "i" } },
                { "analysis.promotional": { "$gt": 0.7 } },
            ] }
        );
    }

    /// An empty snapshot - forces `estimated_batch_cost` down the synthetic
    /// (no-real-data) path, matching every test below that isn't
    /// specifically exercising the real-data path.
    fn no_data() -> crate::admin::RequestStatsSnapshot {
        crate::admin::RequestStatsSnapshot::default()
    }

    #[test]
    fn estimated_batch_cost_is_none_without_a_word_cap_or_price() {
        assert!(estimated_batch_cost(&Settings::default(), &no_data()).is_none());
        assert!(estimated_batch_cost(
            &Settings {
                max_content_words: 1000,
                ..Settings::default()
            },
            &no_data()
        )
        .is_none());
    }

    #[test]
    fn estimated_batch_cost_matches_the_flat_formula_when_caching_is_off() {
        let settings = Settings {
            max_content_words: 1000,
            llm_price_per_million_input_tokens: 10.0,
            llm_price_per_million_output_tokens: 30.0,
            batch_size: 20,
            llm_prompt_caching_enabled: false,
            ..Settings::default()
        };
        // input: 1000 * 1.3 = 1300 tokens/page * 20 pages = 26000 tokens
        // output: 500 tokens/page * 20 pages = 10000 tokens
        let expected = (26_000.0 / 1_000_000.0) * 10.0 + (10_000.0 / 1_000_000.0) * 30.0;
        assert_eq!(estimated_batch_cost(&settings, &no_data()), Some(format!("{:.4}", expected)));
    }

    #[test]
    fn estimated_batch_cost_is_cheaper_with_caching_enabled() {
        let base = Settings {
            max_content_words: 1000,
            llm_price_per_million_input_tokens: 10.0,
            llm_price_per_million_output_tokens: 30.0,
            batch_size: 20,
            ..Settings::default()
        };
        let uncached = estimated_batch_cost(
            &Settings {
                llm_prompt_caching_enabled: false,
                ..base.clone()
            },
            &no_data(),
        )
        .unwrap()
        .parse::<f64>()
        .unwrap();
        let cached = estimated_batch_cost(
            &Settings {
                llm_prompt_caching_enabled: true,
                ..base
            },
            &no_data(),
        )
        .unwrap()
        .parse::<f64>()
        .unwrap();
        assert!(cached < uncached, "cached ({cached}) should be less than uncached ({uncached})");
    }

    #[test]
    fn estimated_batch_cost_with_batch_size_one_never_applies_the_cache_discount() {
        // Only one page - nothing else in the batch to benefit from the
        // first page's cache write, so caching on/off should cost the same.
        let base = Settings {
            max_content_words: 1000,
            llm_price_per_million_input_tokens: 10.0,
            llm_price_per_million_output_tokens: 30.0,
            batch_size: 1,
            ..Settings::default()
        };
        let uncached = estimated_batch_cost(
            &Settings {
                llm_prompt_caching_enabled: false,
                ..base.clone()
            },
            &no_data(),
        );
        let cached = estimated_batch_cost(
            &Settings {
                llm_prompt_caching_enabled: true,
                ..base
            },
            &no_data(),
        );
        assert_eq!(uncached, cached);
    }

    #[test]
    fn estimated_batch_cost_prefers_real_data_once_available() {
        let settings = Settings {
            llm_price_per_million_input_tokens: 10.0,
            llm_price_per_million_output_tokens: 30.0,
            batch_size: 2,
            // Deliberately absent/misleading synthetic inputs - if the
            // real-data path is actually being used, these must not
            // matter at all.
            max_content_words: 0,
            ..Settings::default()
        };
        let stats = crate::admin::RequestStatsSnapshot {
            analyze_requests: 10,
            llm_prompt_tokens: 10_000, // 1000/page average
            llm_cached_tokens: 8_000,  // 800/page average, billed independently
            llm_completion_tokens: 5_000, // 500/page average
            ..Default::default()
        };
        // Per page: 1000 prompt @ $10/M + 800 cached @ $10/M * 0.1 (billed
        // on top of prompt, not subtracted from it) + 500 output @ $30/M
        let input_cost_per_page = (1_000.0 / 1_000_000.0) * 10.0;
        let cached_cost_per_page = (800.0 / 1_000_000.0) * 10.0 * 0.1;
        let output_cost_per_page = (500.0 / 1_000_000.0) * 30.0;
        let expected = (input_cost_per_page + cached_cost_per_page + output_cost_per_page) * 2.0;
        assert_eq!(estimated_batch_cost(&settings, &stats), Some(format!("{:.4}", expected)));
    }

    #[test]
    fn estimated_batch_cost_ignores_real_data_when_prompt_tokens_are_still_zero() {
        // analyze_requests alone (e.g. every recorded request failed before
        // usage was ever returned) isn't enough to trust the average -
        // still falls back to the synthetic path.
        let settings = Settings {
            max_content_words: 1000,
            llm_price_per_million_input_tokens: 10.0,
            llm_price_per_million_output_tokens: 30.0,
            batch_size: 20,
            llm_prompt_caching_enabled: false,
            ..Settings::default()
        };
        let stats = crate::admin::RequestStatsSnapshot {
            analyze_requests: 5,
            llm_prompt_tokens: 0,
            ..Default::default()
        };
        let expected = (26_000.0 / 1_000_000.0) * 10.0 + (10_000.0 / 1_000_000.0) * 30.0;
        assert_eq!(estimated_batch_cost(&settings, &stats), Some(format!("{:.4}", expected)));
    }

    fn config_with_admin() -> AppConfig {
        AppConfig {
            admin: Some(AdminConfig {
                email: "admin@example.com".to_string(),
                token: "secret".to_string(),
            }),
            ..Default::default()
        }
    }

    /// Regression test for a real bug: wrapping `Redirect::to(...)` in a
    /// tuple with an explicit `StatusCode::OK` silently overrides the
    /// redirect's own 303 status, turning it into a 200 with an empty body
    /// (a blank page) and a `Location` header the browser then ignores
    /// because it's not a 3xx response - the login form appeared to do
    /// nothing at all.
    #[tokio::test]
    async fn successful_login_redirects_to_admin_with_303_and_sets_cookie() {
        let state = build_state(config_with_admin(), None, None, None);
        let app = create_router(state);

        let request = Request::builder()
            .method("POST")
            .uri("/admin/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("email=admin@example.com&token=secret"))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers().get("location").unwrap(), "/admin");
        assert!(response.headers().get("set-cookie").is_some());
    }

    #[tokio::test]
    async fn failed_login_rerenders_the_form_with_401_not_a_redirect() {
        let state = build_state(config_with_admin(), None, None, None);
        let app = create_router(state);

        let request = Request::builder()
            .method("POST")
            .uri("/admin/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("email=admin@example.com&token=wrong"))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().get("location").is_none());
    }

    #[tokio::test]
    async fn unauthenticated_admin_page_redirects_to_login() {
        let state = build_state(config_with_admin(), None, None, None);
        let app = create_router(state);

        let request = Request::builder()
            .method("GET")
            .uri("/admin")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers().get("location").unwrap(), "/admin/login");
    }

    #[test]
    fn form_values_collects_zero_one_and_many_occurrences() {
        assert_eq!(form_values(b"other=x", "search_focus_topics"), Vec::<String>::new());
        assert_eq!(form_values(b"search_focus_topics=leadership", "search_focus_topics"), vec!["leadership".to_string()]);
        assert_eq!(
            form_values(b"search_focus_topics=leadership&other=x&search_focus_topics=economics", "search_focus_topics"),
            vec!["leadership".to_string(), "economics".to_string()]
        );
    }

    #[test]
    fn form_values_url_decodes_and_ignores_other_keys() {
        assert_eq!(
            form_values(b"search_focus_topics=peace+%26+conflict", "search_focus_topics"),
            vec!["peace & conflict".to_string()]
        );
    }

    /// Regression test for a real bug: `axum::Form` (via `serde_urlencoded`)
    /// treats the request body as a map and errors with "duplicate field"
    /// the moment the *same* key appears more than once - it has no notion
    /// of collecting repeats into a `Vec`. Since a checkbox group only ever
    /// submits its name when checked, this broke saving search settings the
    /// instant an admin toggled even a *single* focus badge on (a
    /// one-occurrence "duplicate" isn't triggered, but the fix has to work
    /// for any count, so this exercises the actual failure case end to end
    /// through the real router instead of just unit-testing `form_values`).
    #[tokio::test]
    async fn saving_search_settings_with_one_focus_badge_selected_succeeds() {
        let state = build_state(config_with_admin(), None, None, None);
        let app = create_router(state);

        let login_request = Request::builder()
            .method("POST")
            .uri("/admin/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("email=admin@example.com&token=secret"))
            .unwrap();
        let login_response = app.clone().oneshot(login_request).await.unwrap();
        let cookie = login_response
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let body = "search_mode=hybrid&semantic_min_similarity=0.4&keyword_min_score=1.0&\
                     ranking_quality_influence=0.5&ranking_weight_answer_quality=1.0&\
                     ranking_weight_evidence_quality=1.5&ranking_weight_solving_quality=0.75&\
                     ranking_weight_unanswered_penalty=1.0&ranking_weight_unsupported_claims_penalty=1.5&\
                     ranking_weight_limitations=0.0&ranking_weight_warnings=0.0&\
                     search_focus_topics=leadership";
        let request = Request::builder()
            .method("POST")
            .uri("/api/admin/search-settings")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", cookie)
            .body(Body::from(body))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        // A 400 here is exactly the bug report: "Failed to deserialize form
        // body: search_focus_topics: invalid type: string ..., expected a
        // sequence".
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers().get("location").unwrap(), "/admin/search");
    }
}
