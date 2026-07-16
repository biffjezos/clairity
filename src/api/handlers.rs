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
    llm::create_backend,
    models::{AnalysisRequest, AnalysisResponse, AnalysisResult, DocumentAnalysis, Document, DebugInfo},
    preprocessing::Preprocessor,
    prompt::PromptBuilder,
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
        match fetch_url_content(url).await {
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

    // Create the LLM backend
    let backend = match create_backend(&state.config.llm).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AnalysisResponse::Error(
                    crate::models::AnalysisError::new(
                        format!("Failed to create LLM backend: {}", e),
                        None,
                    ),
                )),
            );
        }
    };

    // Preprocess the document
    let preprocessor = Preprocessor::default();
    let cleaned_text = preprocessor.clean_document(
        &request.document,
        Some(request.processing.strip_markup.clone()),
    );

    // Build the prompt
    let prompt_builder = PromptBuilder::new();
    let prompt = prompt_builder.build_prompt(&request.document, &request.analysis);

    // Update the document with cleaned text
    let cleaned_document = Document {
        text: cleaned_text,
        url: request.document.url.clone(),
        format: request.document.format.clone(),
        metadata: request.document.metadata.clone(),
    };

    // Call the LLM
    let response = match backend.analyze(&prompt, &cleaned_document, &request.analysis).await {
        Ok(res) => res,
        Err(e) => {
            // Return the actual error message to help with debugging
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AnalysisResponse::Error(
                    crate::models::AnalysisError::new(
                        format!("LLM error: {}", e),
                        Some(format!("Backend: {:?}, Model: {}", backend.backend_type(), backend.model())),
                    ),
                )),
            );
        }
    };

    // Parse the response as JSON
    let cleaned_response = clean_json_response(&response);
    let (parsed_result, parse_error) = match serde_json::from_str::<DocumentAnalysis>(&cleaned_response) {
        Ok(parsed) => (parsed, None),
        Err(e) => {
            eprintln!("Failed to parse LLM response as JSON: {}", e);
            eprintln!("Raw response (first 500 chars): {}", &response[..response.len().min(500)]);
            eprintln!("Cleaned response (first 500 chars): {}", &cleaned_response[..cleaned_response.len().min(500)]);
            (
                DocumentAnalysis::default(),
                Some(format!("JSON parse error: {}", e)),
            )
        }
    };

    let (internal_links, external_links) = discovered_links
        .map(|links| (links.internal, links.external))
        .unwrap_or_default();

    // Persist successful analyses of URL documents so they can be served from
    // the cache and found via search.
    if parse_error.is_none() {
        if let (Some(url), Some(db)) = (&request.document.url, &state.db) {
            let page = StoredPage::from_analysis(
                url.clone(),
                parsed_result.clone(),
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
            llm_response: response.clone(),
            parse_success: parse_error.is_none(),
            parse_error,
        })
    } else {
        None
    };

    let result = AnalysisResult {
        status: "success".to_string(),
        result: parsed_result,
        debug: debug_info,
    };

    (StatusCode::OK, Json(AnalysisResponse::Success(Box::new(result))))
}

/// Clean JSON response by removing markdown code fences and extra whitespace.
fn clean_json_response(response: &str) -> String {
    let mut cleaned = response.trim().to_string();

    // Remove markdown code fences
    if cleaned.starts_with("```json") {
        cleaned = cleaned[7..].to_string();
    } else if cleaned.starts_with("```") {
        cleaned = cleaned[3..].to_string();
    }

    if cleaned.ends_with("```") {
        cleaned = cleaned[..cleaned.len() - 3].to_string();
    }

    // Trim again after removing fences
    cleaned.trim().to_string()
}

/// Result of fetching a URL: the extracted article text plus the links
/// discovered on the page before readability stripped them away.
struct FetchedPage {
    content: String,
    links: crate::preprocessing::links::LinkSet,
}

/// Fetch a URL, extract its internal/external links from the raw HTML, then
/// extract article content using readability.
async fn fetch_url_content(url: &str) -> Result<FetchedPage, String> {
    let client = reqwest::Client::new();
    let response = client
        .get(url)
        .header("User-Agent", "Clairity/1.0")
        .send()
        .await
        .map_err(|e| format!("Failed to fetch URL: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("HTTP {}: {}", response.status(), url));
    }

    let html = response
        .text()
        .await
        .map_err(|e| format!("Failed to read response body: {}", e))?;

    let parsed_url = url::Url::parse(url).map_err(|e| format!("Invalid URL: {}", e))?;

    // Extract links from the raw HTML before readability strips everything
    // down to article content.
    let links = crate::preprocessing::links::extract_links(&html, &parsed_url);

    let content = extract_article_content(&html, &parsed_url)?;

    Ok(FetchedPage { content, links })
}

/// Extract article content from HTML using readability algorithm.
fn extract_article_content(html: &str, parsed_url: &url::Url) -> Result<String, String> {
    use std::io::Cursor;

    // Create a cursor from the HTML string for readability extractor
    let mut cursor = Cursor::new(html);

    match readability::extractor::extract(&mut cursor, parsed_url) {
        Ok(product) => {
            // Return the extracted article content
            Ok(product.content)
        }
        Err(e) => {
            eprintln!("Readability extraction failed: {}, falling back to scraper", e);
            // Fall back to scraper-based extraction
            extract_with_scraper(html).or_else(|_| {
                // If both fail, just strip HTML tags
                eprintln!("Scraper extraction failed, using raw HTML with tag stripping");
                Ok(html.to_string())
            })
        }
    }
}

/// Extract article content using scraper library (fallback method).
fn extract_with_scraper(html: &str) -> Result<String, String> {
    use scraper::Html;

    let document = Html::parse_document(html);

    // Try to find article tag first
    let selector = scraper::Selector::parse("article").map_err(|_| "Failed to parse selector")?;
    if let Some(article) = document.select(&selector).next() {
        return Ok(article.inner_html());
    }

    // Fall back to main tag
    let selector = scraper::Selector::parse("main").map_err(|_| "Failed to parse selector")?;
    if let Some(main) = document.select(&selector).next() {
        return Ok(main.inner_html());
    }

    // Fall back to article class or id
    let selector = scraper::Selector::parse("[class*='article']").map_err(|_| "Failed to parse selector")?;
    if let Some(elem) = document.select(&selector).next() {
        return Ok(elem.inner_html());
    }

    Err("Could not extract article content with scraper".to_string())
}
