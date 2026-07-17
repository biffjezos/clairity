//! Server-rendered search UI: a single Bootstrap + Handlebars page with a
//! header, a search input, a results section, and a footer. No client-side
//! JS beyond Bootstrap's own bundle - the form is a plain GET to `/`.

use axum::{
    extract::{Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse},
};
use serde::{Deserialize, Serialize};

use crate::api::SharedState;
use crate::db::StoredPage;

/// Compiled CSS, produced from assets/scss/style.scss by build.rs.
const STYLE_CSS: &str = include_str!(concat!(env!("OUT_DIR"), "/style.css"));

/// Vendored Bootstrap assets, embedded at compile time so the UI has no
/// runtime dependency on an external CDN.
const BOOTSTRAP_CSS: &str = include_str!("../../assets/vendor/bootstrap.min.css");
const BOOTSTRAP_JS: &str = include_str!("../../assets/vendor/bootstrap.bundle.min.js");

/// Max results shown for either a search query or a topic browse.
const MAX_DISPLAYED_RESULTS: usize = 20;
/// How many topic badges to show on the landing page.
const MAX_TOPIC_BADGES: usize = 12;

/// Query parameters accepted by `GET /`.
#[derive(Debug, Clone, Deserialize)]
pub struct UiQuery {
    #[serde(default)]
    pub q: Option<String>,
    /// Set when a topic badge was clicked, instead of a free-text query.
    #[serde(default)]
    pub topic: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct UiResult {
    url: String,
    title: String,
    summary: String,
    r#type: Option<String>,
    topic: Option<String>,
    confidence_pct: Option<i64>,
    caveat: Option<String>,
    authors: Option<String>,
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
            caveat: page
                .analysis
                .limitations
                .first()
                .or_else(|| page.analysis.meta.warnings.first())
                .cloned(),
            authors: if page.analysis.entities.authors.is_empty() {
                None
            } else {
                Some(page.analysis.entities.authors.join(", "))
            },
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct TopicBadge {
    name: String,
    /// Percent-encoded for safe use in `/?topic=...` - `{{this.name}}` alone
    /// isn't safe there: Handlebars HTML-escapes for markup (`&` becomes
    /// `&amp;`), which the browser decodes right back to `&` before parsing
    /// the URL, so a topic containing `&`, `#`, or `+` would silently
    /// truncate or corrupt the query string.
    encoded_name: String,
    count: u64,
}

#[derive(Debug, Clone, Serialize)]
struct UiTemplateData {
    query: String,
    has_query: bool,
    active_topic: Option<String>,
    search_available: bool,
    result_count: usize,
    result_label: String,
    results: Vec<UiResult>,
    topic_badges: Vec<TopicBadge>,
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
/// topic badges), free-text search results (`?q=...`), and topic browsing
/// (`?topic=...`) from the same template.
pub async fn ui_handler(
    State(state): State<SharedState>,
    Query(params): Query<UiQuery>,
) -> impl IntoResponse {
    let query = params.q.unwrap_or_default();
    let trimmed = query.trim().to_string();
    let active_topic = params
        .topic
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let has_query = !trimmed.is_empty() || active_topic.is_some();
    let search_available = state.db.is_some();

    let mut results: Vec<UiResult> = Vec::new();
    let mut topic_badges: Vec<TopicBadge> = Vec::new();

    if let Some(db) = &state.db {
        if let Some(topic) = &active_topic {
            match db.find_by_topic(topic, MAX_DISPLAYED_RESULTS as i64).await {
                Ok(pages) => results = pages.into_iter().map(UiResult::from).collect(),
                Err(e) => eprintln!("UI topic browse failed: {}", e),
            }
        } else if !trimmed.is_empty() {
            match db.search(&trimmed, 60).await {
                Ok(mut pages) => {
                    pages.sort_by(|a, b| {
                        crate::api::handlers::ranking_score(b)
                            .partial_cmp(&crate::api::handlers::ranking_score(a))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                    results = pages
                        .into_iter()
                        .take(MAX_DISPLAYED_RESULTS)
                        .map(UiResult::from)
                        .collect();
                }
                Err(e) => eprintln!("UI search failed: {}", e),
            }
        } else {
            match db.topic_counts(MAX_TOPIC_BADGES).await {
                Ok(counts) => {
                    topic_badges = counts
                        .into_iter()
                        .map(|(name, count)| {
                            let encoded_name =
                                url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
                            TopicBadge {
                                name,
                                encoded_name,
                                count,
                            }
                        })
                        .collect()
                }
                Err(e) => eprintln!("UI topic_counts failed: {}", e),
            }
        }
    }

    let result_count = results.len();
    let result_label = format!(
        "{} result{}",
        result_count,
        if result_count == 1 { "" } else { "s" }
    );

    let data = UiTemplateData {
        query: trimmed,
        has_query,
        active_topic,
        search_available,
        result_count,
        result_label,
        results,
        topic_badges,
        git_commit: state.config.git_commit.clone(),
    };

    match state.templates.render("index", &data) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            eprintln!("Template render failed: {}", e);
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

    #[test]
    fn renders_landing_state_without_db() {
        let data = UiTemplateData {
            query: String::new(),
            has_query: false,
            active_topic: None,
            search_available: false,
            result_count: 0,
            result_label: "0 results".to_string(),
            results: vec![],
            topic_badges: vec![],
            git_commit: "test".to_string(),
        };

        let html = registry().render("index", &data).unwrap();
        assert!(html.contains("Ask a question."));
        assert!(html.contains("MONGODB_URI"));
    }

    #[test]
    fn renders_topic_badges_on_landing_page() {
        let data = UiTemplateData {
            query: String::new(),
            has_query: false,
            active_topic: None,
            search_available: true,
            result_count: 0,
            result_label: "0 results".to_string(),
            results: vec![],
            topic_badges: vec![
                TopicBadge {
                    name: "technology".to_string(),
                    encoded_name: "technology".to_string(),
                    count: 5,
                },
                TopicBadge {
                    name: "peace & conflict".to_string(),
                    encoded_name: "peace+%26+conflict".to_string(),
                    count: 2,
                },
            ],
            git_commit: "test".to_string(),
        };

        let html = registry().render("index", &data).unwrap();
        assert!(html.contains("technology"));
        assert!(html.contains("peace &amp; conflict"));
        assert!(html.contains("?topic=technology"));
        assert!(html.contains("?topic=peace+%26+conflict"));
    }

    #[test]
    fn renders_result_cards_with_badges() {
        let data = UiTemplateData {
            query: "how do I avoid X".to_string(),
            has_query: true,
            active_topic: None,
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
                caveat: Some("No empirical evidence provided.".to_string()),
                authors: Some("Jane Doe".to_string()),
            }],
            topic_badges: vec![],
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
    }

    #[test]
    fn renders_no_results_state() {
        let data = UiTemplateData {
            query: "nonexistent topic".to_string(),
            has_query: true,
            active_topic: None,
            search_available: true,
            result_count: 0,
            result_label: "0 results".to_string(),
            results: vec![],
            topic_badges: vec![],
            git_commit: "test".to_string(),
        };

        let html = registry().render("index", &data).unwrap();
        assert!(html.contains("No indexed pages answer that yet."));
    }
}
