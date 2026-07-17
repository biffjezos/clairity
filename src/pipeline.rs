//! Shared analysis pipeline used by both the `/analyze` handler and the
//! background crawler bot, so the two paths can't drift apart.

use crate::llm::{create_backend, LlmConfig};
use crate::models::{AnalysisConfig, Document, DocumentAnalysis, StripMarkupMode};
use crate::preprocessing::links::{extract_links, LinkSet};
use crate::preprocessing::Preprocessor;
use crate::prompt::PromptBuilder;

/// The User-Agent sent on every outbound fetch, including robots.txt
/// lookups - a single source of truth so the two stay consistent.
pub const USER_AGENT: &str = "clairity by hammeley.info";

/// Result of fetching a URL: the extracted article text, the links
/// discovered on the page before readability stripped them away, and the
/// canonical (post-redirect, normalized) URL the content actually came from.
pub struct FetchedPage {
    pub content: String,
    pub links: LinkSet,
    /// The URL after following any redirects, normalized. Two different
    /// requested URLs that redirect to the same page (e.g. an http link and
    /// an https link, or a tracking-tagged link) resolve to the same
    /// `final_url`, so callers should use this - not the originally
    /// requested URL - as the identity key for caching/storage.
    pub final_url: String,
}

/// The raw HTTP response body of a fetched URL, plus the canonical
/// (post-redirect, normalized) URL it actually came from. Split out from
/// `process_html`/`fetch_url_content` so callers can log a word count for
/// the raw download itself, before readability extraction runs.
pub struct FetchedHtml {
    pub html: String,
    pub resolved_url: url::Url,
}

/// Fetch a URL's raw HTML body, following redirects. Doesn't do any content
/// extraction - see `process_html` for that.
pub async fn fetch_html(url: &str) -> Result<FetchedHtml, String> {
    let client = reqwest::Client::new();
    let response = client
        .get(url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch URL: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("HTTP {}: {}", response.status(), url));
    }

    // Capture the post-redirect URL before consuming the response body -
    // reqwest follows redirects by default, so this may differ from `url`.
    let resolved_url = crate::preprocessing::links::normalize_url(response.url());

    let html = response
        .text()
        .await
        .map_err(|e| format!("Failed to read response body: {}", e))?;

    Ok(FetchedHtml { html, resolved_url })
}

/// Extract internal/external links from already-fetched HTML, then extract
/// article content using readability (falling back to scraper, then raw
/// tag-stripped HTML).
pub fn process_html(fetched: &FetchedHtml) -> Result<FetchedPage, String> {
    // Extract links from the raw HTML before readability strips everything
    // down to article content, resolving relative links against the actual
    // (post-redirect) location of the page.
    let links = extract_links(&fetched.html, &fetched.resolved_url);

    let content = extract_article_content(&fetched.html, &fetched.resolved_url)?;

    Ok(FetchedPage {
        content,
        links,
        final_url: fetched.resolved_url.to_string(),
    })
}

/// Extract article content from HTML using the readability algorithm.
fn extract_article_content(html: &str, parsed_url: &url::Url) -> Result<String, String> {
    use std::io::Cursor;

    let mut cursor = Cursor::new(html);

    match readability::extractor::extract(&mut cursor, parsed_url) {
        Ok(product) => Ok(product.content),
        Err(e) => {
            eprintln!("Readability extraction failed: {}, falling back to scraper", e);
            extract_with_scraper(html).or_else(|_| {
                eprintln!("Scraper extraction failed, using raw HTML with tag stripping");
                Ok(html.to_string())
            })
        }
    }
}

/// Extract article content using the scraper library (fallback method).
fn extract_with_scraper(html: &str) -> Result<String, String> {
    use scraper::Html;

    let document = Html::parse_document(html);

    let selector = scraper::Selector::parse("article").map_err(|_| "Failed to parse selector")?;
    if let Some(article) = document.select(&selector).next() {
        return Ok(article.inner_html());
    }

    let selector = scraper::Selector::parse("main").map_err(|_| "Failed to parse selector")?;
    if let Some(main) = document.select(&selector).next() {
        return Ok(main.inner_html());
    }

    let selector =
        scraper::Selector::parse("[class*='article']").map_err(|_| "Failed to parse selector")?;
    if let Some(elem) = document.select(&selector).next() {
        return Ok(elem.inner_html());
    }

    Err("Could not extract article content with scraper".to_string())
}

/// Clean an LLM response by removing markdown code fences and extra whitespace.
pub fn clean_json_response(response: &str) -> String {
    let mut cleaned = response.trim().to_string();

    if cleaned.starts_with("```json") {
        cleaned = cleaned[7..].to_string();
    } else if cleaned.starts_with("```") {
        cleaned = cleaned[3..].to_string();
    }

    if cleaned.ends_with("```") {
        cleaned = cleaned[..cleaned.len() - 3].to_string();
    }

    cleaned.trim().to_string()
}

/// Preprocess a document's text (HTML-stripping, truncation to 50KB).
///
/// Exposed separately from `run_analysis` so callers can inspect the
/// cleaned text - e.g. check its length - before deciding whether an LLM
/// call is even worth making. Cleaning happens exactly once: the returned
/// document's `text` is what actually gets sent to the LLM.
pub fn preprocess_document(document: &Document, strip_markup: Option<StripMarkupMode>) -> Document {
    let preprocessor = Preprocessor::default();
    let cleaned_text = preprocessor.clean_document(document, strip_markup);

    Document {
        text: cleaned_text,
        url: document.url.clone(),
        format: document.format.clone(),
        metadata: document.metadata.clone(),
    }
}

/// Outcome of running a document through the LLM analysis pipeline.
pub struct AnalysisOutcome {
    pub parsed: DocumentAnalysis,
    pub raw_response: String,
    pub parse_error: Option<String>,
}

/// Prompt, call the LLM, and parse the response for an already-preprocessed
/// document (see `preprocess_document`).
pub async fn run_analysis(
    llm_config: &LlmConfig,
    cleaned_document: &Document,
    analysis_config: &AnalysisConfig,
) -> Result<AnalysisOutcome, String> {
    let backend = create_backend(llm_config)
        .await
        .map_err(|e| format!("Failed to create LLM backend: {}", e))?;

    let prompt_builder = PromptBuilder::new();
    let prompt = prompt_builder.build_prompt(cleaned_document, analysis_config);

    let response = backend
        .analyze(&prompt, cleaned_document, analysis_config)
        .await
        .map_err(|e| format!("LLM error: {}", e))?;

    let cleaned_response = clean_json_response(&response);
    let (parsed, parse_error) = match serde_json::from_str::<DocumentAnalysis>(&cleaned_response) {
        Ok(parsed) => (parsed, None),
        Err(e) => {
            eprintln!("Failed to parse LLM response as JSON: {}", e);
            eprintln!(
                "Raw response (first 500 chars): {}",
                &response[..response.len().min(500)]
            );
            eprintln!(
                "Cleaned response (first 500 chars): {}",
                &cleaned_response[..cleaned_response.len().min(500)]
            );
            (
                DocumentAnalysis::default(),
                Some(format!("JSON parse error: {}", e)),
            )
        }
    };

    Ok(AnalysisOutcome {
        parsed,
        raw_response: response,
        parse_error,
    })
}
