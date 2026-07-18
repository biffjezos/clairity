//! Shared analysis pipeline used by both the `/analyze` handler and the
//! background crawler bot, so the two paths can't drift apart.

use crate::db::StoredPage;
use crate::llm::{create_backend, LlmConfig};
use crate::models::{AnalysisConfig, Document, DocumentAnalysis, StripMarkupMode};
use crate::preprocessing::links::{extract_links, LinkSet};
use crate::preprocessing::Preprocessor;
use crate::prompt::PromptBuilder;
use crate::semantic::{InputType, SemanticServices};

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

/// Whether `url` still resolves, checked with a lightweight `HEAD` request -
/// used to decide if a dead outbound link (reported via `/api/link-check`
/// when a searcher clicks through to it) should be pruned from the index.
///
/// Deliberately conservative: only a definitive "this resource is gone"
/// signal counts as unreachable - HTTP 404/410, or a genuine connection
/// failure (DNS didn't resolve, connection refused - not a bare timeout,
/// which could just mean a slow server). A HEAD-unsupported response
/// (405/501), a bot-blocking 403, other 4xx/5xx, or a timeout all count as
/// "still there" - none of those actually mean the page is gone, and
/// treating them as such would prune live pages on one flaky check.
pub async fn is_reachable(url: &str) -> bool {
    let client = reqwest::Client::new();
    let response = client
        .head(url)
        .header("User-Agent", USER_AGENT)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await;

    match response {
        Ok(resp) => {
            let status = resp.status();
            status != reqwest::StatusCode::NOT_FOUND && status != reqwest::StatusCode::GONE
        }
        Err(e) => !e.is_connect(),
    }
}

/// Check whether an already-indexed `url` is still reachable, and if it's
/// confirmed dead (see `is_reachable`), prune it: the page itself, every
/// other page's reference to it (so it stops being rediscovered and
/// re-queued by the crawler), and its Qdrant vector if semantic search is
/// configured. Returns whether it was pruned.
///
/// Deliberately re-checks `find_by_url` here rather than trusting the
/// caller - by the time a queued verify job (see `crawler::VerifyQueue`)
/// is actually processed, the URL may have already been deleted by
/// something else, and there's no reason to spend a `HEAD` request on a
/// URL that's no longer even in the index.
pub async fn verify_and_prune_if_dead(
    db: &crate::db::Store,
    semantic: Option<&SemanticServices>,
    url: &str,
) -> Result<bool, String> {
    if !matches!(db.find_by_url(url).await, Ok(Some(_))) {
        return Ok(false);
    }
    if is_reachable(url).await {
        return Ok(false);
    }

    db.delete_by_url(url).await?;
    db.scrub_links_to(url).await?;
    if let Some(semantic) = semantic {
        semantic.qdrant.delete_point(url).await?;
    }
    Ok(true)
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

/// Preprocess a document's text (HTML-stripping/format cleaning only - see
/// `exceeds_word_limit`/`truncate_to_word_limit` for the separate, later,
/// oversized-document step).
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

/// Whether a cleaned document's word count exceeds the configured limit.
/// `max_words == 0` means unlimited (never exceeded).
pub fn exceeds_word_limit(word_count: usize, max_words: usize) -> bool {
    max_words > 0 && word_count > max_words
}

/// Truncate `text` to at most `max_words` words, word-boundary safe (unlike
/// the byte-slicing this replaces, which could panic mid-UTF-8-character).
/// Appends a note so the LLM doesn't treat a partial document as complete -
/// e.g. reporting "no evidence provided" when the evidence was just past
/// the cutoff would be a confidently wrong analysis, not a cautious one.
pub fn truncate_to_word_limit(text: &str, max_words: usize) -> String {
    let truncated = text
        .split_whitespace()
        .take(max_words)
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{}\n\n[Document truncated to the first {} words for analysis - it continues beyond this point. Treat this as a partial document: don't report an absence of something (evidence, an answer, a conclusion) with full confidence, since it may simply appear after the cutoff.]",
        truncated, max_words
    )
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

/// Build the text embedded for semantic search from a page's LLM analysis -
/// title/summary/topic/type/claims/questions/answers, not the raw article
/// text. Keeps embedding calls short and cheap regardless of source
/// document length (independent of `Settings::max_content_words`), and
/// embeds the same distilled signal a human would judge relevance from,
/// consistent with how the rest of the system already treats
/// `DocumentAnalysis` as the canonical representation of a page.
fn embedding_text(page: &StoredPage) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.extend(page.title.clone());
    parts.extend(page.summary.clone());
    parts.extend(page.topic.clone());
    parts.extend(page.r#type.clone());
    parts.extend(page.claims.iter().cloned());
    parts.extend(page.questions.iter().cloned());
    parts.extend(page.answers.iter().cloned());
    parts.join("\n")
}

/// Embed a newly-indexed page and upsert it into Qdrant, so it becomes
/// findable by semantic search. Best-effort by convention - callers log a
/// failure and continue rather than failing the whole crawl/analyze
/// request, since semantic search is a layer on top of the core index, not
/// a requirement for it. Only ever called for `STATUS_INDEXED` pages -
/// `link_only` pages are never shown in search, so there's no reason to
/// spend a Voyage call on them.
pub async fn embed_and_index(semantic: &SemanticServices, page: &StoredPage) -> Result<(), String> {
    let text = embedding_text(page);
    if text.trim().is_empty() {
        return Ok(()); // Nothing meaningful to embed.
    }
    let vector = semantic.voyage.embed(&text, InputType::Document).await?;
    semantic.qdrant.upsert_point(&page.url, vector).await
}

/// Reciprocal Rank Fusion constant - the standard choice in IR literature.
/// Large enough that rank differences among top results still matter,
/// without letting rank 1 completely dominate rank 2.
const RRF_K: f64 = 60.0;

/// Penalty derived from how many limitations the LLM listed for a document
/// (`DocumentAnalysis::limitations`) - not one of `Quality`'s own five
/// dimensions (the LLM doesn't score it directly), but a natural additional
/// ranking signal: more listed limitations plausibly means a shakier
/// document. -0.1 per limitation, capped at -1.0 (the same range as
/// `Quality`'s own penalty dimensions), 0.0 when there are none. Excluded
/// from ranking by default (`Settings::ranking_weight_limitations` is 0.0)
/// since it wasn't part of the original quality formula - an admin opts in
/// deliberately, same reasoning as every other off-by-default toggle this
/// codebase adds.
pub(crate) fn limitations_penalty(analysis: &DocumentAnalysis) -> f64 {
    let count = analysis.limitations.len();
    if count == 0 {
        // Explicit +0.0, not just whatever `0 * -0.1` produces (IEEE 754
        // gives -0.0 there) - `{:.2}` would otherwise render the no-op
        // case as the confusing "-0.00" instead of "0.00".
        return 0.0;
    }
    (count as f64 * -0.1).max(-1.0)
}

/// Same idea as `limitations_penalty`, from `DocumentAnalysis::meta.warnings`
/// - general warnings the LLM raised about the analysis/document itself.
pub(crate) fn warnings_penalty(analysis: &DocumentAnalysis) -> f64 {
    let count = analysis.meta.warnings.len();
    if count == 0 {
        return 0.0;
    }
    (count as f64 * -0.1).max(-1.0)
}

/// The ranking-relevant quality signal for one document: a weighted sum of
/// `Quality`'s five dimensions plus `limitations_penalty`/`warnings_penalty`,
/// using the per-dimension weights in `settings` (see their doc comments on
/// `Settings`) - a weight of `0.0` excludes that dimension from ranking
/// entirely without hiding it from the UI (it's still shown as a detail
/// section/badge either way).
///
/// Distinct from `Quality::total()`, which is a fixed, unweighted total used
/// for corpus-wide quality insight (the `/admin/corpus` histogram, bulk
/// low-quality cleanup) - that number stays stable no matter how ranking
/// weights are currently tuned, since it's describing the corpus, not
/// driving a search. This one is what actually feeds `hybrid_search`'s
/// ranking multiplier.
pub(crate) fn weighted_quality_score(analysis: &DocumentAnalysis, settings: &crate::db::Settings) -> f64 {
    let q = &analysis.quality;
    settings.ranking_weight_answer_quality * q.answer_quality.unwrap_or(0.0)
        + settings.ranking_weight_evidence_quality * q.evidence_quality.unwrap_or(0.0)
        + settings.ranking_weight_solving_quality * q.solving_quality.unwrap_or(0.0)
        + settings.ranking_weight_unanswered_penalty * q.unanswered_penalty.unwrap_or(0.0)
        + settings.ranking_weight_unsupported_claims_penalty * q.unsupported_claims_penalty.unwrap_or(0.0)
        + settings.ranking_weight_limitations * limitations_penalty(analysis)
        + settings.ranking_weight_warnings * warnings_penalty(analysis)
}

/// Map a `weighted_quality_score` to `0.0..1.0`, using the min/max that
/// score could theoretically reach given the *current* weights - a
/// generalization of the old fixed `-2.0..3.0` mapping this replaces (which
/// is what this produces when every weight is `1.0`, the flat-sum case).
/// The default weights aren't flat (see `Settings::ranking_weight_*`), so
/// the achievable range - and this function's output for the same
/// `weighted_score` - moves with them.
///
/// Weights may be any sign, including negative - a negative weight flips a
/// dimension's effect (e.g. a negative weight on a penalty rewards it
/// instead of docking it; a negative weight on `evidence_quality` would
/// penalize good evidence instead of rewarding it). So the achievable
/// contribution from each dimension isn't simply "weight applied at its
/// best case" - it's `weight * dimension_value` at *both* ends of that
/// dimension's own natural range, whichever end ends up larger/smaller once
/// the weight's sign is applied. The three positive dimensions
/// (answer/evidence/solving) each range `0.0..1.0` natively; the four
/// penalty dimensions (unanswered/unsupported/limitations/warnings) each
/// range `-1.0..0.0` natively. Summing each dimension's min/max
/// contribution across all seven gives the true achievable range regardless
/// of sign. Returns a neutral `0.5` if that range collapses to a point
/// (typically: every weight is `0.0`), since quality can't move the score
/// either way then - equivalent in effect to `quality_ranking_enabled:
/// false`.
pub(crate) fn weighted_quality_norm(weighted_score: f64, settings: &crate::db::Settings) -> f64 {
    // (weight, dimension's own native min, dimension's own native max)
    let dimensions = [
        (settings.ranking_weight_answer_quality, 0.0, 1.0),
        (settings.ranking_weight_evidence_quality, 0.0, 1.0),
        (settings.ranking_weight_solving_quality, 0.0, 1.0),
        (settings.ranking_weight_unanswered_penalty, -1.0, 0.0),
        (settings.ranking_weight_unsupported_claims_penalty, -1.0, 0.0),
        (settings.ranking_weight_limitations, -1.0, 0.0),
        (settings.ranking_weight_warnings, -1.0, 0.0),
    ];

    let mut min_possible = 0.0;
    let mut max_possible = 0.0;
    for (weight, dim_min, dim_max) in dimensions {
        let a = weight * dim_min;
        let b = weight * dim_max;
        min_possible += a.min(b);
        max_possible += a.max(b);
    }

    if (max_possible - min_possible).abs() < f64::EPSILON {
        return 0.5;
    }
    ((weighted_score - min_possible) / (max_possible - min_possible)).clamp(0.0, 1.0)
}

/// Reciprocal Rank Fusion: combine any number of ranked URL lists into one
/// relevance score per URL, using only each list's *rank order*, never raw
/// scores. This is what makes it possible to combine a MongoDB `$text`
/// relevance score and a Qdrant cosine similarity - two numbers that don't
/// mean the same thing and can't be compared directly - without inventing
/// an arbitrary conversion between them. A URL absent from a list simply
/// doesn't get that list's term.
fn reciprocal_rank_fusion<'a>(
    ranked_lists: impl IntoIterator<Item = &'a [String]>,
) -> std::collections::HashMap<String, f64> {
    let mut scores: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    for list in ranked_lists {
        for (rank, url) in list.iter().enumerate() {
            *scores.entry(url.clone()).or_insert(0.0) += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    scores
}

/// Query Qdrant for semantically similar pages, if semantic search is
/// configured. A named `async fn` (not an inline `async` block) so its
/// `Option`-returning early-outs have an explicit type to infer against.
///
/// A failure here degrades a search to keyword-only rather than erroring
/// it outright (see `hybrid_search`'s doc comment), which is the right
/// behavior for a request in flight - but silently swallowing the error
/// entirely would make a persistent failure (bad API key, wrong endpoint,
/// a Voyage/Qdrant outage) invisible. Logged via `tracing::warn!` instead.
async fn semantic_candidates(
    semantic: Option<&SemanticServices>,
    query: &str,
    limit: u64,
) -> Option<Vec<(String, f32)>> {
    let semantic = semantic?;
    let vector = match semantic.voyage.embed(query, InputType::Query).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Semantic search: failed to embed query: {}", e);
            return None;
        }
    };
    match semantic.qdrant.search(vector, limit).await {
        Ok(results) => Some(results),
        Err(e) => {
            tracing::warn!("Semantic search: Qdrant query failed: {}", e);
            None
        }
    }
}

/// Combine keyword search (MongoDB `$text`, via `Store::search`) and, if
/// configured, semantic search (Qdrant nearest-neighbor over Voyage
/// embeddings) into one ranked result list. Used by both `search_handler`
/// and the free-text branch of `ui_handler` so the two paths can't drift
/// apart - see this module's own doc comment for why that matters.
///
/// Ranking is Reciprocal Rank Fusion over the two lists' positions, then a
/// bounded LLM-quality multiplier on top (see `RRF_K` above, and
/// `Settings.ranking_quality_influence`/`ranking_weight_*` for why, not raw
/// score addition). If `semantic` is `None`, this
/// degenerates to keyword-only RRF - still a strict improvement over
/// adding an unbounded Mongo textScore to quality, so keyword-only
/// deployments benefit from this fix too.
///
/// `settings.search_mode`: `"keyword_only"` skips the semantic side
/// entirely (regardless of whether it's configured); `"semantic_only"`
/// skips the keyword side - *unless* semantic search isn't actually
/// configured, in which case it falls back to keyword-only rather than
/// silently returning nothing. Anything else (including the default,
/// `"hybrid"`) uses both. `settings.quality_ranking_enabled` controls
/// whether the quality multiplier below is applied at all.
/// A search result alongside the score components that produced its rank -
/// kept separate from `StoredPage` since these are query-time, not a
/// property of the page itself. Callers that don't care about the
/// breakdown (e.g. the JSON API) just use `.page`; the admin-only score
/// display (see `Settings.admin_score_display`) uses the rest.
#[derive(Debug, Clone)]
pub struct ScoredPage {
    pub page: StoredPage,
    /// Reciprocal Rank Fusion relevance score (from keyword/semantic rank
    /// position), before any quality multiplier.
    pub relevance_score: f64,
    /// `relevance_score` after `settings.quality_ranking_enabled`'s bounded
    /// quality multiplier - equal to `relevance_score` when that's off.
    /// This is what results are actually sorted by.
    pub final_score: f64,
    /// Raw Qdrant cosine similarity between the query and this page, if it
    /// came back from semantic search (already cleared
    /// `settings.semantic_min_similarity`, since anything below that was
    /// dropped before RRF ever saw it). `None` if this result only matched
    /// on keyword search, or semantic search isn't configured/enabled.
    pub semantic_similarity: Option<f32>,
}

pub async fn hybrid_search(
    db: &crate::db::Store,
    semantic: Option<&SemanticServices>,
    settings: &crate::db::Settings,
    query: &str,
    limit: usize,
) -> Result<Vec<ScoredPage>, String> {
    let candidate_limit = (limit * 3).min(100);

    let use_keyword = settings.search_mode != "semantic_only" || semantic.is_none();
    let use_semantic = settings.search_mode != "keyword_only";

    let keyword_future = async {
        if use_keyword {
            db.search(query, candidate_limit as i64).await
        } else {
            Ok(Vec::new())
        }
    };
    let semantic_future = async {
        if use_semantic {
            semantic_candidates(semantic, query, candidate_limit as u64).await
        } else {
            None
        }
    };
    let (keyword_result, semantic_candidates_result) = tokio::join!(keyword_future, semantic_future);
    let keyword_pages = keyword_result?;

    // Qdrant's nearest-neighbor search has no concept of "no good match" -
    // it always returns the closest `limit` vectors, however distant. This
    // floor is what turns "closest available junk" back into "no semantic
    // match" for a query with nothing genuinely relevant in the corpus -
    // see Settings::semantic_min_similarity's doc comment for why that
    // matters and how the default was chosen.
    let min_similarity = settings.semantic_min_similarity as f32;
    let semantic_candidates: Vec<(String, f32)> = semantic_candidates_result
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, similarity)| *similarity >= min_similarity)
        .collect();
    let semantic_similarity_by_url: std::collections::HashMap<String, f32> =
        semantic_candidates.iter().cloned().collect();

    let keyword_urls: Vec<String> = keyword_pages.iter().map(|p| p.url.clone()).collect();
    let semantic_urls: Vec<String> = semantic_candidates.into_iter().map(|(url, _)| url).collect();
    let rrf_scores = reciprocal_rank_fusion([keyword_urls.as_slice(), semantic_urls.as_slice()]);

    // Pages already fetched via the keyword search are reused directly; any
    // URL that only came back from semantic search still needs its full
    // document loaded from Mongo.
    let mut pages_by_url: std::collections::HashMap<String, StoredPage> =
        keyword_pages.into_iter().map(|p| (p.url.clone(), p)).collect();
    let missing_urls: Vec<String> = rrf_scores
        .keys()
        .filter(|url| !pages_by_url.contains_key(*url))
        .cloned()
        .collect();
    if !missing_urls.is_empty() {
        for page in db.find_by_urls(&missing_urls).await? {
            pages_by_url.insert(page.url.clone(), page);
        }
    }

    let mut ranked: Vec<ScoredPage> = rrf_scores
        .into_iter()
        .filter_map(|(url, rrf_score)| {
            let page = pages_by_url.remove(&url)?;
            if !matches_search_focus(&page, settings) {
                return None;
            }
            let final_score = if settings.quality_ranking_enabled {
                let weighted = weighted_quality_score(&page.analysis, settings);
                let quality = weighted_quality_norm(weighted, settings);
                rrf_score * (1.0 + settings.ranking_quality_influence * quality)
            } else {
                rrf_score
            };
            let semantic_similarity = semantic_similarity_by_url.get(&url).copied();
            Some(ScoredPage {
                page,
                relevance_score: rrf_score,
                final_score,
                semantic_similarity,
            })
        })
        .collect();

    ranked.sort_by(|a, b| b.final_score.partial_cmp(&a.final_score).unwrap_or(std::cmp::Ordering::Equal));
    ranked.truncate(limit);
    Ok(ranked)
}

/// Whether `page` passes `settings.search_focus_types`/`search_focus_topics`
/// (see their doc comments on `Settings`). Empty lists mean "no filtering" -
/// this is opt-in narrowing of search results, never a crawl/index-time
/// exclusion. A page missing `type`/`topic` entirely fails a non-empty
/// filter on that dimension, same as a confidently-known mismatch.
fn matches_search_focus(page: &StoredPage, settings: &crate::db::Settings) -> bool {
    settings.matches_focus(page.r#type.as_deref(), page.topic.as_deref())
}

#[cfg(test)]
mod hybrid_search_tests {
    use super::*;

    fn page(url: &str, quality_total: f64) -> StoredPage {
        use crate::models::{DocumentAnalysis, Quality};
        StoredPage {
            url: url.to_string(),
            title: Some("Title".to_string()),
            summary: Some("Summary".to_string()),
            r#type: None,
            topic: None,
            questions: vec![],
            answers: vec![],
            claims: vec![],
            analysis: DocumentAnalysis {
                quality: Quality {
                    answer_quality: Some((quality_total).clamp(0.0, 1.0)),
                    ..Default::default()
                },
                ..Default::default()
            },
            internal_links: vec![],
            external_links: vec![],
            fetched_at: chrono::Utc::now(),
            status: crate::db::STATUS_INDEXED.to_string(),
            score: None,
        }
    }

    #[test]
    fn weighted_quality_norm_maps_achievable_range_to_unit_interval() {
        // Derived from the settings rather than hardcoded, so this doesn't
        // silently stop testing anything real if the default weights change.
        let settings = crate::db::Settings::default();
        let max_possible = settings.ranking_weight_answer_quality
            + settings.ranking_weight_evidence_quality
            + settings.ranking_weight_solving_quality;
        let min_possible = -(settings.ranking_weight_unanswered_penalty
            + settings.ranking_weight_unsupported_claims_penalty
            + settings.ranking_weight_limitations
            + settings.ranking_weight_warnings);
        assert_eq!(weighted_quality_norm(min_possible, &settings), 0.0);
        assert_eq!(weighted_quality_norm(max_possible, &settings), 1.0);
        let midpoint = (min_possible + max_possible) / 2.0;
        assert!((weighted_quality_norm(midpoint, &settings) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn weighted_quality_norm_clamps_outside_the_achievable_range() {
        let settings = crate::db::Settings::default();
        assert_eq!(weighted_quality_norm(-100.0, &settings), 0.0);
        assert_eq!(weighted_quality_norm(100.0, &settings), 1.0);
    }

    #[test]
    fn weighted_quality_norm_is_neutral_when_every_weight_is_zero() {
        let settings = crate::db::Settings {
            ranking_weight_answer_quality: 0.0,
            ranking_weight_evidence_quality: 0.0,
            ranking_weight_solving_quality: 0.0,
            ranking_weight_unanswered_penalty: 0.0,
            ranking_weight_unsupported_claims_penalty: 0.0,
            ranking_weight_limitations: 0.0,
            ranking_weight_warnings: 0.0,
            ..Default::default()
        };
        assert_eq!(weighted_quality_norm(0.0, &settings), 0.5);
    }

    #[test]
    fn weighted_quality_score_excludes_a_zero_weighted_dimension() {
        use crate::models::{DocumentAnalysis, Quality};
        let analysis = DocumentAnalysis {
            quality: Quality {
                answer_quality: Some(0.8),
                evidence_quality: Some(0.6),
                ..Default::default()
            },
            ..Default::default()
        };
        let settings = crate::db::Settings {
            ranking_weight_evidence_quality: 0.0,
            ..Default::default()
        };
        assert_eq!(weighted_quality_score(&analysis, &settings), 0.8);
    }

    #[test]
    fn limitations_penalty_scales_with_count_and_caps_at_minus_one() {
        use crate::models::DocumentAnalysis;
        let none = DocumentAnalysis::default();
        assert_eq!(limitations_penalty(&none), 0.0);

        let some = DocumentAnalysis {
            limitations: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            ..Default::default()
        };
        assert!((limitations_penalty(&some) - (-0.3)).abs() < 1e-9);

        let many = DocumentAnalysis {
            limitations: (0..20).map(|i| i.to_string()).collect(),
            ..Default::default()
        };
        assert_eq!(limitations_penalty(&many), -1.0);
    }

    #[test]
    fn matches_search_focus_passes_everything_when_both_filters_are_empty() {
        let settings = crate::db::Settings::default();
        assert!(matches_search_focus(&page("u", 0.0), &settings));
    }

    #[test]
    fn matches_search_focus_rejects_a_type_not_in_the_focus_list() {
        let settings = crate::db::Settings {
            search_focus_types: vec!["blog".to_string()],
            ..Default::default()
        };
        let mut p = page("u", 0.0);
        p.r#type = Some("news".to_string());
        assert!(!matches_search_focus(&p, &settings));
    }

    #[test]
    fn matches_search_focus_rejects_a_page_with_no_type_when_type_focus_is_set() {
        let settings = crate::db::Settings {
            search_focus_types: vec!["blog".to_string()],
            ..Default::default()
        };
        assert!(!matches_search_focus(&page("u", 0.0), &settings));
    }

    #[test]
    fn matches_search_focus_matches_one_topic_in_a_comma_separated_list() {
        let settings = crate::db::Settings {
            search_focus_topics: vec!["psychology".to_string()],
            ..Default::default()
        };
        let mut p = page("u", 0.0);
        p.topic = Some("sociology, psychology".to_string());
        assert!(matches_search_focus(&p, &settings));
    }

    #[test]
    fn matches_search_focus_requires_both_type_and_topic_when_both_are_set() {
        let settings = crate::db::Settings {
            search_focus_types: vec!["blog".to_string()],
            search_focus_topics: vec!["psychology".to_string()],
            ..Default::default()
        };
        let mut p = page("u", 0.0);
        p.r#type = Some("blog".to_string());
        p.topic = Some("economics".to_string());
        assert!(!matches_search_focus(&p, &settings));
    }

    #[test]
    fn rrf_rewards_a_url_ranked_first_in_both_lists_most() {
        let a = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let b = vec!["a".to_string(), "c".to_string(), "b".to_string()];
        let scores = reciprocal_rank_fusion([a.as_slice(), b.as_slice()]);
        assert!(scores["a"] > scores["b"]);
        assert!(scores["a"] > scores["c"]);
    }

    #[test]
    fn rrf_gives_partial_credit_for_appearing_in_only_one_list() {
        let a = vec!["a".to_string(), "only_in_a".to_string()];
        let b = vec!["a".to_string(), "b".to_string()];
        let scores = reciprocal_rank_fusion([a.as_slice(), b.as_slice()]);
        // "a" appears first in both lists, so it should outscore anything
        // that only appears in one.
        assert!(scores["a"] > scores["only_in_a"]);
        assert!(scores["a"] > scores["b"]);
        // Appearing in only one list still contributes something, unlike
        // the old score-addition approach where a missing relevance score
        // defaulted to a neutral 1.0 indistinguishable from a real match.
        assert!(scores["only_in_a"] > 0.0);
    }

    #[test]
    fn embedding_text_composes_the_analysis_fields_not_raw_content() {
        let mut p = page("https://a.com", 1.0);
        p.claims = vec!["claim one".to_string()];
        p.questions = vec!["question one".to_string()];
        let text = embedding_text(&p);
        assert!(text.contains("Title"));
        assert!(text.contains("Summary"));
        assert!(text.contains("claim one"));
        assert!(text.contains("question one"));
    }
}

#[cfg(test)]
mod word_limit_tests {
    use super::*;

    #[test]
    fn exceeds_word_limit_is_false_when_unlimited() {
        assert!(!exceeds_word_limit(1_000_000, 0));
    }

    #[test]
    fn exceeds_word_limit_compares_against_max() {
        assert!(!exceeds_word_limit(100, 200));
        assert!(!exceeds_word_limit(200, 200));
        assert!(exceeds_word_limit(201, 200));
    }

    #[test]
    fn truncate_to_word_limit_keeps_only_the_first_n_words() {
        let text = "one two three four five";
        let truncated = truncate_to_word_limit(text, 3);
        assert!(truncated.starts_with("one two three"));
        assert!(!truncated.contains("four"));
        assert!(!truncated.contains("five"));
        assert!(truncated.contains("truncated"));
    }

    #[test]
    fn truncate_to_word_limit_is_utf8_boundary_safe() {
        // A byte-slice at a fixed offset could panic mid-character; a
        // word-based split never can, since split_whitespace only ever
        // breaks on ASCII whitespace.
        let text = "café münchen 日本語 emoji🎉 word ".repeat(50);
        let truncated = truncate_to_word_limit(&text, 10);
        assert!(truncated.split_whitespace().count() >= 10);
    }
}
