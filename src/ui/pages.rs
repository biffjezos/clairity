//! Server-rendered search UI: a single Bootstrap + Handlebars page with a
//! header, a search input, a results section, and a footer. No client-side
//! JS beyond Bootstrap's own bundle and a small vanilla-JS toggle for the
//! per-result detail badges - the form is a plain GET to `/`.
//!
//! Split into two layers so the exact same page-building logic works both
//! when this process has direct DB/search access (`SERVICE_MODE=all`/`api`)
//! and when it's a separate UI-only process fetching the same data over
//! HTTPS from an API-mode deployment (`SERVICE_MODE=ui`, see
//! `ui::api_client::ApiClient`):
//!
//! - [`build_page_data`] does all of the DB/search work and produces a
//!   [`UiPageData`] - this is also, unmodified, the JSON body served by
//!   `GET /api/ui/page-data` (see `api::handlers::ui_page_data_handler`).
//! - [`ui_handler`] either calls `build_page_data` directly (this process
//!   has a `db`) or fetches the same shape over HTTP from `API_BASE_URL`
//!   (this process is `SERVICE_MODE=ui`, see `AppState.api_client`), then
//!   renders the `index` template either way.

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse},
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;

use crate::api::SharedState;
use crate::db::StoredPage;
use crate::models::DocumentAnalysis;

/// Compiled CSS, produced from assets/scss/style.scss by build.rs.
const STYLE_CSS: &str = include_str!(concat!(env!("OUT_DIR"), "/style.css"));

/// Vendored Bootstrap assets, embedded at compile time so the UI has no
/// runtime dependency on an external CDN.
const BOOTSTRAP_CSS: &str = include_str!("../../assets/vendor/bootstrap.min.css");
const BOOTSTRAP_JS: &str = include_str!("../../assets/vendor/bootstrap.bundle.min.js");

/// Max results shown for either a search query or a topic/type browse.
const MAX_DISPLAYED_RESULTS: usize = 20;

/// Candidate pool size for "browse by type/topic" badges before
/// `Settings.landing_page_types`/`landing_page_topics` filtering and
/// `max_displayed_types`/`max_displayed_topics` truncation are applied -
/// same value `admin_settings_ui_handler` uses to build the toggle lists,
/// so a name selectable there is never missing from the candidate pool
/// here.
const MAX_BADGE_CANDIDATES: usize = 300;

/// Query parameters accepted by `GET /` (this service, rendering HTML) and
/// `GET /api/ui/page-data` (the API service, returning the same query's
/// JSON) - `Serialize` so `ui::api_client::ApiClient` can forward these
/// straight through as the outbound request's query string.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiQuery {
    #[serde(default)]
    pub q: Option<String>,
    /// Set when a topic badge was clicked, instead of a free-text query.
    #[serde(default)]
    pub topic: Option<String>,
    /// Set when a type badge was clicked, instead of a free-text query.
    #[serde(default)]
    pub r#type: Option<String>,
}

/// One expandable section of a result card's analysis detail - e.g.
/// "Claims", "Methods", "Warnings". Always present even when `items` is
/// empty, so the badge still shows up with a generic "none found" message
/// rather than disappearing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailSection {
    label: String,
    items: Vec<String>,
    count: usize,
}

/// Build the fixed set of detail sections for a result card from its full
/// analysis - everything worth surfacing beyond the summary/badges already
/// shown up front.
fn detail_sections(analysis: &DocumentAnalysis) -> Vec<DetailSection> {
    let section = |label: &str, items: &[String]| DetailSection {
        label: label.to_string(),
        items: items.to_vec(),
        count: items.len(),
    };

    vec![
        section("Questions", &analysis.questions),
        section("Answers", &analysis.answers),
        section("Unanswered", &analysis.unanswered),
        section("Claims", &analysis.claims),
        section("Methods", &analysis.methods),
        section("Results", &analysis.results),
        section("Assumptions", &analysis.assumptions),
        section("Prerequisites", &analysis.prerequisites),
        section("Limitations", &analysis.limitations),
        section("Warnings", &analysis.meta.warnings),
    ]
}

/// Quality-dimension values for a result card's visitor-facing badges (see
/// `Settings.show_badge_qualities`/`show_badge_penalties`/
/// `show_badge_limitations`/`show_badge_warnings`) - always built, since
/// which of these actually render is a template-level decision driven by
/// those settings, not something computed per-result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityBadges {
    answer_quality: String,
    evidence_quality: String,
    solving_quality: String,
    unanswered_penalty: String,
    unsupported_claims_penalty: String,
    limitations_penalty: String,
    warnings_penalty: String,
    /// Whether to show a "Paywall" flag badge - unlike the penalty badges
    /// above this isn't a number, so it's a plain bool the template checks
    /// alongside `show_badge_paywall` rather than always rendering.
    is_paywalled: bool,
    /// Formatted `DocumentAnalysis.citation_count`, or `None` when it isn't
    /// set (pages analyzed before this field existed) - no badge to render
    /// either way.
    citation_count: Option<String>,
}

impl QualityBadges {
    fn from_analysis(analysis: &DocumentAnalysis) -> Self {
        let q = &analysis.quality;
        QualityBadges {
            answer_quality: format!("{:.2}", q.answer_quality.unwrap_or(0.0)),
            evidence_quality: format!("{:.2}", q.evidence_quality.unwrap_or(0.0)),
            solving_quality: format!("{:.2}", q.solving_quality.unwrap_or(0.0)),
            unanswered_penalty: format!("{:.2}", q.unanswered_penalty.unwrap_or(0.0)),
            unsupported_claims_penalty: format!("{:.2}", q.unsupported_claims_penalty.unwrap_or(0.0)),
            limitations_penalty: format!("{:.2}", crate::pipeline::limitations_penalty(analysis)),
            warnings_penalty: format!("{:.2}", crate::pipeline::warnings_penalty(analysis)),
            is_paywalled: analysis.is_paywalled == Some(true),
            citation_count: analysis.citation_count.map(|c| c.to_string()),
        }
    }
}

/// Admin-only score breakdown on a search result card: the three numbers
/// that together explain why a result landed where it did in the ranking.
/// Never sent to a regular visitor - only attached when `is_admin_request`
/// is true, and only for genuine ranked search results (topic/type browsing
/// has no relevance/overall score to show, since there's no query to rank
/// against).
///
/// Known, accepted limitation of the split-service deployment
/// (`SERVICE_MODE=ui`): the admin session cookie lives on the API host, not
/// the UI host, so `GET /api/ui/page-data` (see
/// `handlers::ui_page_data_handler`) always builds its page data with
/// `is_admin = false`, and this field is therefore never populated when the
/// UI runs as its own service - admin score badges only ever appear in
/// `SERVICE_MODE=all`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminScoreView {
    /// `ScoredPage::relevance_score` - combined keyword/semantic match
    /// strength, before any quality multiplier.
    relevance: String,
    /// `DocumentAnalysis.quality.total()` - the LLM-judged quality sum
    /// (`-2.0..3.0`), independent of this query.
    quality: String,
    /// `ScoredPage::final_score` - what results are actually sorted by;
    /// equal to `relevance` when `Settings.quality_ranking_enabled` is off.
    overall: String,
}

fn build_admin_score(scored: &crate::pipeline::ScoredPage) -> AdminScoreView {
    AdminScoreView {
        relevance: format!("{:.4}", scored.relevance_score),
        quality: format!("{:.2}", scored.page.analysis.quality.total()),
        overall: format!("{:.4}", scored.final_score),
    }
}

/// Whether this request carries a valid admin session cookie - the same
/// check `middleware::require_admin_auth` makes, but non-blocking: the
/// public search page renders either way, this only gates whether the
/// admin-only score badges above are attached to the results.
fn is_admin_request(state: &SharedState, headers: &HeaderMap) -> bool {
    crate::admin::session_token_from_cookie(headers)
        .map(|token| state.admin_sessions.is_valid(&token))
        .unwrap_or(false)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiResult {
    url: String,
    title: String,
    summary: String,
    r#type: Option<String>,
    topic: Option<String>,
    confidence_pct: Option<i64>,
    authors: Option<String>,
    detail_sections: Vec<DetailSection>,
    quality_badges: QualityBadges,
    #[serde(default)]
    admin_score: Option<AdminScoreView>,
}

impl From<StoredPage> for UiResult {
    fn from(page: StoredPage) -> Self {
        UiResult {
            url: page.url,
            title: page.title.unwrap_or_else(|| "Untitled".to_string()),
            summary: page
                .summary
                .unwrap_or_else(|| "No summary available.".to_string()),
            r#type: page.r#type,
            topic: page.topic,
            confidence_pct: page.analysis.confidence.map(|c| (c * 100.0).round() as i64),
            authors: if page.analysis.entities.authors.is_empty() {
                None
            } else {
                Some(page.analysis.entities.authors.join(", "))
            },
            detail_sections: detail_sections(&page.analysis),
            quality_badges: QualityBadges::from_analysis(&page.analysis),
            admin_score: None,
        }
    }
}

/// A landing-page browse badge (topic or type), with a percent-encoded name
/// for safe use in a query string - `{{this.name}}` alone isn't safe there:
/// Handlebars HTML-escapes for markup (`&` becomes `&amp;`), which the
/// browser decodes right back to `&` before parsing the URL, so a name
/// containing `&`, `#`, or `+` would silently truncate or corrupt the query
/// string.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Badge {
    name: String,
    encoded_name: String,
    count: u64,
}

impl Badge {
    fn new(name: String, count: u64) -> Self {
        let encoded_name = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
        Badge {
            name,
            encoded_name,
            count,
        }
    }
}

/// Everything the `index` template needs to render a response to `GET /` -
/// built once by [`build_page_data`], then either rendered directly (this
/// process has a `db`) or serialized to JSON by `GET /api/ui/page-data` and
/// deserialized back on the other side by a `SERVICE_MODE=ui` process's
/// `ui_handler`. `Serialize + Deserialize` on purpose: this struct *is* the
/// wire format between the two services, not just the template context -
/// keeping them the same type means the two can never drift apart.
///
/// Deliberately excludes `git_commit`: each service stamps its own build's
/// SHA onto the page it renders, rather than the API service's build
/// leaking into the UI service's footer (or vice versa) - see `ui_handler`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UiPageData {
    pub query: String,
    pub has_query: bool,
    pub active_topic: Option<String>,
    pub active_type: Option<String>,
    pub search_available: bool,
    pub result_count: usize,
    pub result_label: String,
    pub results: Vec<UiResult>,
    pub topic_badges: Vec<Badge>,
    pub type_badges: Vec<Badge>,
    /// Visitor-facing badge visibility (see `Settings.show_badge_*`) - one
    /// setting per page, not per-result, so these live at the top level and
    /// the template reaches them via `../` from inside `{{#each results}}`.
    pub show_badge_type: bool,
    pub show_badge_topic: bool,
    pub show_badge_confidence: bool,
    pub show_badge_qualities: bool,
    pub show_badge_penalties: bool,
    pub show_badge_limitations: bool,
    pub show_badge_warnings: bool,
    pub show_badge_paywall: bool,
    pub show_badge_citations: bool,
    /// Whether the analysis-confidence badge should carry an expand/
    /// collapse arrow at all - true when at least one of
    /// qualities/penalties/limitations/warnings/paywall/citations is
    /// enabled, so there's actually something for it to reveal.
    pub has_expandable_badges: bool,
    /// Set when the search backend couldn't fully do its job: an internal
    /// DB/search error (`SERVICE_MODE=all`/`api`, built straight into this
    /// field by `build_page_data`) or the UI service's HTTP call to the API
    /// service failing outright (`SERVICE_MODE=ui`, set by `ui_handler`
    /// instead, since in that case `build_page_data` never even ran).
    /// Always a short, generic, visitor-facing message - never the
    /// underlying cause, which is logged (`tracing::error!`/`warn!`) at the
    /// point of failure instead. Rendered as a Bootstrap alert above the
    /// results column when `Some`.
    pub api_error: Option<String>,
}

/// The trimmed query/topic/type derived from `UiQuery`, and whether any of
/// them is actually set - shared by [`build_page_data`] (which needs it to
/// decide what to search for) and `ui_handler`'s fallback path (which needs
/// it to fill in a "search unavailable" response without ever calling
/// `build_page_data` at all, since there's no `db` to call it with).
struct QueryState {
    query: String,
    has_query: bool,
    active_topic: Option<String>,
    active_type: Option<String>,
}

fn resolve_query_state(params: &UiQuery) -> QueryState {
    let query = params.q.clone().unwrap_or_default();
    let trimmed = query.trim().to_string();
    let active_topic = params
        .topic
        .clone()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let active_type = params
        .r#type
        .clone()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let has_query = !trimmed.is_empty() || active_topic.is_some() || active_type.is_some();

    QueryState {
        query: trimmed,
        has_query,
        active_topic,
        active_type,
    }
}

/// Build the full page data for `GET /` / `GET /api/ui/page-data`: runs the
/// free-text/topic/type search (or badge counts for the empty landing
/// page) directly against `state.db`/`state.semantic`, and always returns a
/// `UiPageData` - even when the search backend isn't configured
/// (`search_available: false`) or an internal DB/search call fails
/// (`api_error: Some(...)`, empty results), never an `Err`, since there's
/// always *something* valid to render.
///
/// Counts towards `state.stats.search_requests` - the one and only place
/// that happens for the search UI (as opposed to the JSON `/api/search`
/// endpoint, which counts separately in `handlers::search_handler`). This
/// matters for `SERVICE_MODE=ui`: that process's own `ui_handler` never
/// calls this function directly (it has no `db` to call it with) - it
/// fetches `GET /api/ui/page-data` from the API service instead, which is
/// what actually calls this function and does the counting, on the API
/// service's own `stats`. So a request is counted exactly once, on
/// whichever process actually did the search work, regardless of topology.
pub(crate) async fn build_page_data(state: &SharedState, params: &UiQuery, is_admin: bool) -> UiPageData {
    let query_state = resolve_query_state(params);
    let QueryState {
        query: trimmed,
        has_query,
        active_topic,
        active_type,
    } = query_state;

    let search_available = state.db.is_some();

    if has_query {
        state.stats.search_requests.fetch_add(1, Ordering::Relaxed);
    }

    let mut results: Vec<UiResult> = Vec::new();
    let mut topic_badges: Vec<Badge> = Vec::new();
    let mut type_badges: Vec<Badge> = Vec::new();
    let mut api_error: Option<String> = None;
    let settings = if let Some(db) = &state.db {
        db.load_settings().await.unwrap_or_default()
    } else {
        crate::db::Settings::default()
    };

    if let Some(db) = &state.db {
        if let Some(topic) = &active_topic {
            match db.find_by_topic(topic, MAX_DISPLAYED_RESULTS as i64, &settings).await {
                Ok(pages) => results = pages.into_iter().map(UiResult::from).collect(),
                Err(e) => {
                    tracing::warn!("UI topic browse failed: {}", e);
                    api_error = Some("Search is temporarily unavailable.".to_string());
                }
            }
        } else if let Some(r#type) = &active_type {
            match db.find_by_type(r#type, MAX_DISPLAYED_RESULTS as i64, &settings).await {
                Ok(pages) => results = pages.into_iter().map(UiResult::from).collect(),
                Err(e) => {
                    tracing::warn!("UI type browse failed: {}", e);
                    api_error = Some("Search is temporarily unavailable.".to_string());
                }
            }
        } else if !trimmed.is_empty() {
            match crate::pipeline::hybrid_search(
                db,
                state.semantic.as_ref(),
                &settings,
                &trimmed,
                MAX_DISPLAYED_RESULTS,
            )
            .await
            {
                Ok(scored_pages) => {
                    results = scored_pages
                        .into_iter()
                        .map(|scored| {
                            let admin_score = is_admin.then(|| build_admin_score(&scored));
                            let mut result = UiResult::from(scored.page);
                            result.admin_score = admin_score;
                            result
                        })
                        .collect();
                }
                Err(e) => {
                    tracing::warn!("UI search failed: {}", e);
                    api_error = Some("Search is temporarily unavailable.".to_string());
                }
            }
        } else {
            // `landing_page_types`/`landing_page_topics` narrow "browse by..."
            // to a *subset* of what search focus already allows - never wider
            // than it - so a large-enough candidate set is fetched first
            // (still search-focus-filtered by `type_counts`/`topic_counts`
            // itself) and then reduced to the eligible names before
            // truncating to `max_displayed_types`/`max_displayed_topics`.
            // Both calls are already sorted by count descending, so filtering
            // then truncating keeps "the X largest among eligible", not just
            // "the first X eligible in arbitrary order".
            match db.type_counts(MAX_BADGE_CANDIDATES, &settings).await {
                Ok(counts) => {
                    type_badges = counts
                        .into_iter()
                        .filter(|(name, _)| {
                            settings.landing_page_types.is_empty()
                                || settings.landing_page_types.iter().any(|f| f.eq_ignore_ascii_case(name))
                        })
                        .take(settings.max_displayed_types)
                        .map(|(name, count)| Badge::new(name, count))
                        .collect()
                }
                Err(e) => {
                    tracing::warn!("UI type_counts failed: {}", e);
                    api_error = Some("Search is temporarily unavailable.".to_string());
                }
            }
            match db.topic_counts(MAX_BADGE_CANDIDATES, &settings).await {
                Ok(counts) => {
                    topic_badges = counts
                        .into_iter()
                        .filter(|(name, _)| {
                            settings.landing_page_topics.is_empty()
                                || settings.landing_page_topics.iter().any(|f| f.eq_ignore_ascii_case(name))
                        })
                        .take(settings.max_displayed_topics)
                        .map(|(name, count)| Badge::new(name, count))
                        .collect()
                }
                Err(e) => {
                    tracing::warn!("UI topic_counts failed: {}", e);
                    api_error = Some("Search is temporarily unavailable.".to_string());
                }
            }
        }
    }

    let result_count = results.len();
    let result_label = format!(
        "{} result{}",
        result_count,
        if result_count == 1 { "" } else { "s" }
    );

    let has_expandable_badges = settings.show_badge_qualities
        || settings.show_badge_penalties
        || settings.show_badge_limitations
        || settings.show_badge_warnings
        || settings.show_badge_paywall
        || settings.show_badge_citations;

    UiPageData {
        query: trimmed,
        has_query,
        active_topic,
        active_type,
        search_available,
        result_count,
        result_label,
        results,
        topic_badges,
        type_badges,
        show_badge_type: settings.show_badge_type,
        show_badge_topic: settings.show_badge_topic,
        show_badge_confidence: settings.show_badge_confidence,
        show_badge_qualities: settings.show_badge_qualities,
        show_badge_penalties: settings.show_badge_penalties,
        show_badge_limitations: settings.show_badge_limitations,
        show_badge_warnings: settings.show_badge_warnings,
        show_badge_paywall: settings.show_badge_paywall,
        show_badge_citations: settings.show_badge_citations,
        has_expandable_badges,
        api_error,
    }
}

/// The `index` template's actual render context: `UiPageData`'s fields
/// flattened alongside `git_commit`, which every service stamps with its
/// own build rather than carrying it over the wire (see `UiPageData`'s doc
/// comment).
#[derive(Debug, Clone, Serialize)]
struct RenderContext<'a> {
    #[serde(flatten)]
    page: &'a UiPageData,
    git_commit: String,
}

/// Serve the compiled theme stylesheet.
pub async fn style_handler() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
}

/// Serve the vendored Bootstrap stylesheet.
pub async fn bootstrap_css_handler() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        BOOTSTRAP_CSS,
    )
}

/// Serve the vendored Bootstrap JS bundle.
pub async fn bootstrap_js_handler() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        BOOTSTRAP_JS,
    )
}

/// Handler for the search UI (`GET /`). Renders the landing state (with
/// topic/type badges), free-text search results (`?q=...`), topic browsing
/// (`?topic=...`), and type browsing (`?type=...`) from the same template.
///
/// Two different data sources depending on `state.api_client`:
/// - `None` (`SERVICE_MODE=all`/`api`): calls [`build_page_data`] directly.
/// - `Some` (`SERVICE_MODE=ui`): fetches the same shape from
///   `GET {API_BASE_URL}/api/ui/page-data` instead - this process has no
///   `db` to call `build_page_data` with. A failure there (connect error,
///   timeout, non-2xx, bad JSON) renders the page anyway, with empty
///   results and a generic `api_error` - the underlying cause is logged via
///   `tracing::error!`, never shown to the visitor.
pub async fn ui_handler(
    State(state): State<SharedState>,
    Query(params): Query<UiQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let is_admin = is_admin_request(&state, &headers);

    let page = if let Some(client) = &state.api_client {
        match client.fetch_page_data(&params).await {
            Ok(data) => data,
            Err(e) => {
                tracing::error!("Failed to fetch page data from API backend: {}", e);
                let query_state = resolve_query_state(&params);
                UiPageData {
                    query: query_state.query,
                    has_query: query_state.has_query,
                    active_topic: query_state.active_topic,
                    active_type: query_state.active_type,
                    result_label: "0 results".to_string(),
                    api_error: Some(
                        "Search is temporarily unavailable - the API backend could not be reached.".to_string(),
                    ),
                    ..Default::default()
                }
            }
        }
    } else {
        build_page_data(&state, &params, is_admin).await
    };

    let context = RenderContext {
        page: &page,
        git_commit: state.config.git_commit.clone(),
    };

    match state.templates.render("index", &context) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
}

/// `SERVICE_MODE=ui` forwarder for `POST /api/link-check`: the searcher's
/// browser only ever knows about this (the UI) service, so its
/// `navigator.sendBeacon` call (see `templates/index.hbs`) lands here
/// first; this just re-POSTs it on to the API service, which owns
/// `state.verify_queue` and actually queues it (see
/// `handlers::link_check_handler`). Fire-and-forget: always responds `204`
/// regardless of whether the forward itself succeeded, same as the
/// API-side handler it's standing in for (`sendBeacon` never reads the
/// response body/status anyway) - a forward failure is logged at `warn`,
/// not surfaced to the caller.
pub async fn link_check_forward_handler(
    State(state): State<SharedState>,
    Query(params): Query<crate::models::LinkCheckQuery>,
) -> impl IntoResponse {
    if let Some(client) = &state.api_client {
        client.forward_link_check(&params.url).await;
    }
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> handlebars::Handlebars<'static> {
        let mut templates = handlebars::Handlebars::new();
        templates
            .register_template_string("index", include_str!("../../templates/index.hbs"))
            .expect("template should register");
        templates
    }

    fn render(page: &UiPageData) -> String {
        let context = RenderContext {
            page,
            git_commit: "test".to_string(),
        };
        registry().render("index", &context).unwrap()
    }

    fn scored_page(quality: crate::models::Quality) -> crate::pipeline::ScoredPage {
        use crate::models::DocumentAnalysis;
        crate::pipeline::ScoredPage {
            page: StoredPage {
                url: "https://example.com".to_string(),
                title: None,
                summary: None,
                r#type: None,
                topic: None,
                questions: vec![],
                answers: vec![],
                claims: vec![],
                analysis: DocumentAnalysis {
                    quality,
                    ..Default::default()
                },
                internal_links: vec![],
                external_links: vec![],
                fetched_at: chrono::Utc::now(),
                status: crate::db::STATUS_INDEXED.to_string(),
                reasoning_model: None,
                word_count: None,
                score: None,
            },
            relevance_score: 0.0164,
            final_score: 0.0201,
            semantic_similarity: None,
        }
    }

    #[test]
    fn build_admin_score_shows_relevance_quality_total_and_overall() {
        let quality = crate::models::Quality {
            answer_quality: Some(0.5),
            evidence_quality: Some(0.5),
            ..Default::default()
        };
        let score = build_admin_score(&scored_page(quality));
        assert_eq!(score.relevance, "0.0164");
        assert_eq!(score.quality, "1.00");
        assert_eq!(score.overall, "0.0201");
    }

    #[test]
    fn build_admin_score_quality_is_the_raw_total_not_a_normalized_value() {
        // Quality::total() is documented as -2.0..3.0, not 0.0..1.0 -
        // confirm a negative-penalty-heavy page shows its real (negative)
        // total rather than something clamped/normalized.
        let quality = crate::models::Quality {
            unanswered_penalty: Some(-1.0),
            unsupported_claims_penalty: Some(-1.0),
            ..Default::default()
        };
        let score = build_admin_score(&scored_page(quality));
        assert_eq!(score.quality, "-2.00");
    }

    /// A minimal, valid `UiPageData` (empty landing page, default badge
    /// visibility) for tests that only care about a couple of fields -
    /// callers override what they need with struct-update syntax.
    fn landing_data() -> UiPageData {
        UiPageData {
            search_available: true,
            result_label: "0 results".to_string(),
            show_badge_type: true,
            show_badge_topic: true,
            show_badge_confidence: true,
            ..Default::default()
        }
    }

    #[test]
    fn renders_landing_state_without_db() {
        let data = UiPageData {
            search_available: false,
            result_label: "0 results".to_string(),
            show_badge_type: true,
            show_badge_topic: true,
            show_badge_confidence: true,
            ..Default::default()
        };

        let html = render(&data);
        assert!(html.contains("Ask a question."));
        assert!(html.contains("MONGODB_URI"));
    }

    #[test]
    fn renders_topic_and_type_badges_on_landing_page() {
        let data = UiPageData {
            topic_badges: vec![
                Badge::new("technology".to_string(), 5),
                Badge::new("peace & conflict".to_string(), 2),
            ],
            type_badges: vec![Badge::new("blog".to_string(), 3)],
            ..landing_data()
        };

        let html = render(&data);
        assert!(html.contains("technology"));
        assert!(html.contains("peace &amp; conflict"));
        assert!(html.contains("?topic=technology"));
        assert!(html.contains("?topic=peace+%26+conflict"));
        assert!(html.contains("?type=blog"));
        assert!(html.contains("Browse by type"));
        assert!(html.contains("Browse by topic"));
    }

    #[test]
    fn renders_result_cards_with_badges_and_detail_sections() {
        let data = UiPageData {
            query: "how do I avoid X".to_string(),
            has_query: true,
            result_count: 1,
            result_label: "1 result".to_string(),
            results: vec![UiResult {
                url: "https://example.com/article".to_string(),
                title: "Avoiding X".to_string(),
                summary: "A guide to avoiding X.".to_string(),
                r#type: Some("blog".to_string()),
                topic: Some("technology".to_string()),
                confidence_pct: Some(85),
                authors: Some("Jane Doe".to_string()),
                detail_sections: vec![
                    DetailSection {
                        label: "Claims".to_string(),
                        items: vec!["X causes Y".to_string()],
                        count: 1,
                    },
                    DetailSection {
                        label: "Methods".to_string(),
                        items: vec![],
                        count: 0,
                    },
                ],
                quality_badges: QualityBadges {
                    answer_quality: "0.80".to_string(),
                    evidence_quality: "0.50".to_string(),
                    solving_quality: "0.00".to_string(),
                    unanswered_penalty: "0.00".to_string(),
                    unsupported_claims_penalty: "0.00".to_string(),
                    limitations_penalty: "0.00".to_string(),
                    warnings_penalty: "0.00".to_string(),
                    is_paywalled: false,
                    citation_count: None,
                },
                admin_score: None,
            }],
            show_badge_qualities: true,
            has_expandable_badges: true,
            ..landing_data()
        };

        let html = render(&data);
        assert!(html.contains("Avoiding X"));
        assert!(html.contains("https://example.com/article"));
        assert!(html.contains("badge-type"));
        assert!(html.contains("blog"));
        assert!(html.contains("badge-topic"));
        assert!(html.contains("technology"));
        assert!(!html.contains("No indexed pages answer that yet."));
        assert!(html.contains("Claims (1)"));
        assert!(html.contains("X causes Y"));
        assert!(html.contains("Methods (0)"));
        assert!(html.contains("No Methods found."));
        // The expand/collapse arrow only appears when at least one of
        // qualities/penalties/limitations/warnings is enabled - it is here.
        assert!(html.contains("quality-toggle"));
        assert!(html.contains("answer quality 0.80"));
        // Penalties weren't enabled for this result set, so its badge
        // shouldn't render even though the value is present on the struct.
        assert!(!html.contains("unanswered penalty"));
    }

    #[test]
    fn hides_the_expand_arrow_when_no_detail_badge_group_is_enabled() {
        let mut data = landing_data();
        data.has_query = true;
        data.result_count = 1;
        data.results = vec![UiResult {
            url: "https://example.com/article".to_string(),
            title: "Avoiding X".to_string(),
            summary: "A guide to avoiding X.".to_string(),
            r#type: None,
            topic: None,
            confidence_pct: Some(85),
            authors: None,
            detail_sections: vec![],
            quality_badges: QualityBadges {
                answer_quality: "0.80".to_string(),
                evidence_quality: "0.00".to_string(),
                solving_quality: "0.00".to_string(),
                unanswered_penalty: "0.00".to_string(),
                unsupported_claims_penalty: "0.00".to_string(),
                limitations_penalty: "0.00".to_string(),
                warnings_penalty: "0.00".to_string(),
                is_paywalled: false,
                citation_count: None,
            },
            admin_score: None,
        }];

        let html = render(&data);
        assert!(html.contains("analysis confidence"));
        // The inline <script> always references the ".quality-toggle" CSS
        // class (it's static boilerplate, not conditional), so check for
        // the actual button element rather than the bare class name.
        assert!(!html.contains("class=\"quality-toggle\""));
    }

    #[test]
    fn shows_the_expand_arrow_even_when_the_confidence_badge_itself_is_off() {
        // Regression test: the arrow used to be nested inside
        // show_badge_confidence's own conditional, so a card with
        // show_badge_confidence off but show_badge_qualities on rendered
        // the extra badges into the DOM with no way to actually reveal
        // them - the arrow must depend only on has_expandable_badges.
        let mut data = landing_data();
        data.has_query = true;
        data.result_count = 1;
        data.show_badge_confidence = false;
        data.show_badge_qualities = true;
        data.has_expandable_badges = true;
        data.results = vec![UiResult {
            url: "https://example.com/article".to_string(),
            title: "Avoiding X".to_string(),
            summary: "A guide to avoiding X.".to_string(),
            r#type: None,
            topic: None,
            confidence_pct: Some(85),
            authors: None,
            detail_sections: vec![],
            quality_badges: QualityBadges {
                answer_quality: "0.80".to_string(),
                evidence_quality: "0.00".to_string(),
                solving_quality: "0.00".to_string(),
                unanswered_penalty: "0.00".to_string(),
                unsupported_claims_penalty: "0.00".to_string(),
                limitations_penalty: "0.00".to_string(),
                warnings_penalty: "0.00".to_string(),
                is_paywalled: false,
                citation_count: None,
            },
            admin_score: None,
        }];

        let html = render(&data);
        assert!(!html.contains("analysis confidence"));
        assert!(html.contains("class=\"quality-toggle\""));
    }

    #[test]
    fn renders_no_results_state() {
        let data = UiPageData {
            query: "nonexistent topic".to_string(),
            has_query: true,
            result_label: "0 results".to_string(),
            ..landing_data()
        };

        let html = render(&data);
        assert!(html.contains("No indexed pages answer that yet."));
    }

    #[test]
    fn renders_api_error_alert_when_set() {
        let data = UiPageData {
            has_query: true,
            api_error: Some("Search is temporarily unavailable.".to_string()),
            ..landing_data()
        };

        let html = render(&data);
        assert!(html.contains("alert alert-warning"));
        assert!(html.contains("Search is temporarily unavailable."));
    }

    #[test]
    fn omits_api_error_alert_when_unset() {
        let html = render(&landing_data());
        assert!(!html.contains("alert alert-warning"));
    }

    #[test]
    fn ui_page_data_round_trips_through_json() {
        // UiPageData is the wire format GET /api/ui/page-data returns and a
        // SERVICE_MODE=ui process's ui_handler deserializes back - confirm
        // a value with every kind of field populated survives that trip
        // unchanged, not just the trivial all-default case.
        let mut data = landing_data();
        data.results.push(UiResult {
            url: "https://example.com".to_string(),
            title: "T".to_string(),
            summary: "S".to_string(),
            r#type: Some("blog".to_string()),
            topic: Some("technology".to_string()),
            confidence_pct: Some(90),
            authors: Some("Jane Doe".to_string()),
            detail_sections: vec![DetailSection {
                label: "Claims".to_string(),
                items: vec!["x".to_string()],
                count: 1,
            }],
            quality_badges: QualityBadges {
                answer_quality: "0.80".to_string(),
                evidence_quality: "0.50".to_string(),
                solving_quality: "0.10".to_string(),
                unanswered_penalty: "0.00".to_string(),
                unsupported_claims_penalty: "0.00".to_string(),
                limitations_penalty: "0.00".to_string(),
                warnings_penalty: "0.00".to_string(),
                is_paywalled: true,
                citation_count: Some("3".to_string()),
            },
            admin_score: Some(AdminScoreView {
                relevance: "0.5".to_string(),
                quality: "1.0".to_string(),
                overall: "0.6".to_string(),
            }),
        });
        data.api_error = Some("Search is temporarily unavailable.".to_string());

        let json = serde_json::to_string(&data).unwrap();
        let round_tripped: UiPageData = serde_json::from_str(&json).unwrap();
        assert_eq!(round_tripped.results.len(), 1);
        assert_eq!(round_tripped.api_error, data.api_error);
        assert_eq!(round_tripped.results[0].url, "https://example.com");
        assert!(round_tripped.results[0].admin_score.is_some());
    }
}
