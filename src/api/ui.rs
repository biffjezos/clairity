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

/// Compiled CSS, produced from assets/scss/style.scss by build.rs.
const STYLE_CSS: &str = include_str!(concat!(env!("OUT_DIR"), "/style.css"));

/// Vendored Bootstrap assets, embedded at compile time so the UI has no
/// runtime dependency on an external CDN.
const BOOTSTRAP_CSS: &str = include_str!("../../assets/vendor/bootstrap.min.css");
const BOOTSTRAP_JS: &str = include_str!("../../assets/vendor/bootstrap.bundle.min.js");

/// Query parameters accepted by `GET /`.
#[derive(Debug, Clone, Deserialize)]
pub struct UiQuery {
    #[serde(default)]
    pub q: Option<String>,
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

#[derive(Debug, Clone, Serialize)]
struct UiTemplateData {
    query: String,
    has_query: bool,
    search_available: bool,
    result_count: usize,
    result_label: String,
    results: Vec<UiResult>,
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

/// Handler for the search UI (`GET /`). Renders both the empty landing state
/// and search results (via `?q=...`) from the same template.
pub async fn ui_handler(
    State(state): State<SharedState>,
    Query(params): Query<UiQuery>,
) -> impl IntoResponse {
    let query = params.q.unwrap_or_default();
    let trimmed = query.trim().to_string();
    let has_query = !trimmed.is_empty();
    let search_available = state.db.is_some();

    let results: Vec<UiResult> = if has_query {
        if let Some(db) = &state.db {
            match db.search(&trimmed, 60).await {
                Ok(mut pages) => {
                    pages.sort_by(|a, b| {
                        let score_a = a.score.unwrap_or(1.0)
                            * crate::api::handlers::quality_multiplier(&a.analysis);
                        let score_b = b.score.unwrap_or(1.0)
                            * crate::api::handlers::quality_multiplier(&b.analysis);
                        score_b
                            .partial_cmp(&score_a)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                    pages
                    .into_iter()
                    .take(20)
                    .map(|page| UiResult {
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
                    })
                    .collect()
                }
                Err(e) => {
                    eprintln!("UI search failed: {}", e);
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let result_count = results.len();
    let result_label = format!(
        "{} result{}",
        result_count,
        if result_count == 1 { "" } else { "s" }
    );

    let data = UiTemplateData {
        query: trimmed,
        has_query,
        search_available,
        result_count,
        result_label,
        results,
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
            search_available: false,
            result_count: 0,
            result_label: "0 results".to_string(),
            results: vec![],
        };

        let html = registry().render("index", &data).unwrap();
        assert!(html.contains("Ask a question."));
        assert!(html.contains("MONGODB_URI"));
    }

    #[test]
    fn renders_result_cards_with_badges() {
        let data = UiTemplateData {
            query: "how do I avoid X".to_string(),
            has_query: true,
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
            search_available: true,
            result_count: 0,
            result_label: "0 results".to_string(),
            results: vec![],
        };

        let html = registry().render("index", &data).unwrap();
        assert!(html.contains("No indexed pages answer that yet."));
    }
}
