//! Server-rendered search UI: a single Bootstrap + Handlebars page with a
//! header, a search input, a results section, and a footer. No client-side
//! JS beyond Bootstrap's own bundle and a small vanilla-JS toggle for the
//! per-result detail badges - the form is a plain GET to `/`.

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

/// Query parameters accepted by `GET /`.
#[derive(Debug, Clone, Deserialize)]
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
#[derive(Debug, Clone, Serialize)]
struct DetailSection {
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
#[derive(Debug, Clone, Serialize)]
struct QualityBadges {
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
#[derive(Debug, Clone, Serialize)]
struct AdminScoreView {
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

#[derive(Debug, Clone, Serialize)]
struct UiResult {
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
#[derive(Debug, Clone, Serialize)]
struct Badge {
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

#[derive(Debug, Clone, Serialize)]
struct UiTemplateData {
    query: String,
    has_query: bool,
    active_topic: Option<String>,
    active_type: Option<String>,
    search_available: bool,
    result_count: usize,
    result_label: String,
    results: Vec<UiResult>,
    topic_badges: Vec<Badge>,
    type_badges: Vec<Badge>,
    /// Visitor-facing badge visibility (see `Settings.show_badge_*`) - one
    /// setting per page, not per-result, so these live at the top level and
    /// the template reaches them via `../` from inside `{{#each results}}`.
    show_badge_type: bool,
    show_badge_topic: bool,
    show_badge_confidence: bool,
    show_badge_qualities: bool,
    show_badge_penalties: bool,
    show_badge_limitations: bool,
    show_badge_warnings: bool,
    show_badge_paywall: bool,
    show_badge_citations: bool,
    /// Whether the analysis-confidence badge should carry an expand/
    /// collapse arrow at all - true when at least one of
    /// qualities/penalties/limitations/warnings/paywall/citations is
    /// enabled, so there's actually something for it to reveal.
    has_expandable_badges: bool,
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
pub async fn ui_handler(
    State(state): State<SharedState>,
    Query(params): Query<UiQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let is_admin = is_admin_request(&state, &headers);
    let query = params.q.unwrap_or_default();
    let trimmed = query.trim().to_string();
    let active_topic = params
        .topic
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let active_type = params
        .r#type
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let has_query = !trimmed.is_empty() || active_topic.is_some() || active_type.is_some();
    let search_available = state.db.is_some();

    // The admin "Search requests" counter previously only counted hits to
    // the JSON API (`search_handler`), so it stayed at 0 for the site's
    // actual primary usage - a person searching via this page. Free-text
    // search, topic browsing, and type browsing all count as a search
    // request here; the empty landing page (`has_query == false`) doesn't.
    if has_query {
        state.stats.search_requests.fetch_add(1, Ordering::Relaxed);
    }

    let mut results: Vec<UiResult> = Vec::new();
    let mut topic_badges: Vec<Badge> = Vec::new();
    let mut type_badges: Vec<Badge> = Vec::new();
    let settings = if let Some(db) = &state.db {
        db.load_settings().await.unwrap_or_default()
    } else {
        crate::db::Settings::default()
    };

    if let Some(db) = &state.db {
        if let Some(topic) = &active_topic {
            match db.find_by_topic(topic, MAX_DISPLAYED_RESULTS as i64, &settings).await {
                Ok(pages) => results = pages.into_iter().map(UiResult::from).collect(),
                Err(e) => tracing::warn!("UI topic browse failed: {}", e),
            }
        } else if let Some(r#type) = &active_type {
            match db.find_by_type(r#type, MAX_DISPLAYED_RESULTS as i64, &settings).await {
                Ok(pages) => results = pages.into_iter().map(UiResult::from).collect(),
                Err(e) => tracing::warn!("UI type browse failed: {}", e),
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
                Err(e) => tracing::warn!("UI search failed: {}", e),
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
                Err(e) => tracing::warn!("UI type_counts failed: {}", e),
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
                Err(e) => tracing::warn!("UI topic_counts failed: {}", e),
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

    let data = UiTemplateData {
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
        git_commit: state.config.git_commit.clone(),
    };

    match state.templates.render("index", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!("Template render failed: {}", e);
            (StatusCode::INTERNAL_SERVER_ERROR, "Template render error").into_response()
        }
    }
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

    /// A minimal, valid `UiTemplateData` (empty landing page, default badge
    /// visibility) for tests that only care about a couple of fields -
    /// callers override what they need with struct-update syntax.
    fn landing_data() -> UiTemplateData {
        UiTemplateData {
            query: String::new(),
            has_query: false,
            active_topic: None,
            active_type: None,
            search_available: true,
            result_count: 0,
            result_label: "0 results".to_string(),
            results: vec![],
            topic_badges: vec![],
            type_badges: vec![],
            show_badge_type: true,
            show_badge_topic: true,
            show_badge_confidence: true,
            show_badge_qualities: false,
            show_badge_penalties: false,
            show_badge_limitations: false,
            show_badge_warnings: false,
            show_badge_paywall: false,
            show_badge_citations: false,
            has_expandable_badges: false,
            git_commit: "test".to_string(),
        }
    }

    #[test]
    fn renders_landing_state_without_db() {
        let data = UiTemplateData {
            query: String::new(),
            has_query: false,
            active_topic: None,
            active_type: None,
            search_available: false,
            result_count: 0,
            result_label: "0 results".to_string(),
            results: vec![],
            topic_badges: vec![],
            type_badges: vec![],
            show_badge_type: true,
            show_badge_topic: true,
            show_badge_confidence: true,
            show_badge_qualities: false,
            show_badge_penalties: false,
            show_badge_limitations: false,
            show_badge_warnings: false,
            show_badge_paywall: false,
            show_badge_citations: false,
            has_expandable_badges: false,
            git_commit: "test".to_string(),
        };

        let html = registry().render("index", &data).unwrap();
        assert!(html.contains("Ask a question."));
        assert!(html.contains("MONGODB_URI"));
    }

    #[test]
    fn renders_topic_and_type_badges_on_landing_page() {
        let data = UiTemplateData {
            query: String::new(),
            has_query: false,
            active_topic: None,
            active_type: None,
            search_available: true,
            result_count: 0,
            result_label: "0 results".to_string(),
            results: vec![],
            topic_badges: vec![
                Badge::new("technology".to_string(), 5),
                Badge::new("peace & conflict".to_string(), 2),
            ],
            type_badges: vec![Badge::new("blog".to_string(), 3)],
            show_badge_type: true,
            show_badge_topic: true,
            show_badge_confidence: true,
            show_badge_qualities: false,
            show_badge_penalties: false,
            show_badge_limitations: false,
            show_badge_warnings: false,
            show_badge_paywall: false,
            show_badge_citations: false,
            has_expandable_badges: false,
            git_commit: "test".to_string(),
        };

        let html = registry().render("index", &data).unwrap();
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
        let data = UiTemplateData {
            query: "how do I avoid X".to_string(),
            has_query: true,
            active_topic: None,
            active_type: None,
            search_available: true,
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
            topic_badges: vec![],
            type_badges: vec![],
            show_badge_type: true,
            show_badge_topic: true,
            show_badge_confidence: true,
            show_badge_qualities: true,
            show_badge_penalties: false,
            show_badge_limitations: false,
            show_badge_warnings: false,
            show_badge_paywall: false,
            show_badge_citations: false,
            has_expandable_badges: true,
            git_commit: "test".to_string(),
        };

        let html = registry().render("index", &data).unwrap();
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

        let html = registry().render("index", &data).unwrap();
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

        let html = registry().render("index", &data).unwrap();
        assert!(!html.contains("analysis confidence"));
        assert!(html.contains("class=\"quality-toggle\""));
    }

    #[test]
    fn renders_no_results_state() {
        let data = UiTemplateData {
            query: "nonexistent topic".to_string(),
            has_query: true,
            result_label: "0 results".to_string(),
            ..landing_data()
        };

        let html = registry().render("index", &data).unwrap();
        assert!(html.contains("No indexed pages answer that yet."));
    }
}
