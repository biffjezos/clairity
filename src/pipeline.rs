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
pub const USER_AGENT: &str = "Mozilla/5.0 (compatible; Clairity/1.0; +https://clairity.hammeley.info/bot)";

/// Cap on how much of a response body `fetch_html` will buffer, in bytes.
/// Without this, a URL serving an enormous or endless response body (a
/// misconfigured server, a deliberately hostile one given `/api/analyze`
/// and `/api/link-check` both accept arbitrary caller-supplied URLs) could
/// balloon memory use arbitrarily - readability/scraper extraction also
/// has no size limit of its own, so this is the one place that actually
/// bounds it. 5 MB comfortably covers any real article page (even an
/// image-heavy one, since inline images are typically separate requests,
/// not embedded in the HTML byte-for-byte) while still being small enough
/// that a hostile response can't do much damage before the cap kicks in.
const MAX_RESPONSE_BODY_BYTES: usize = 5_000_000;

/// Shared client for every outbound fetch (`fetch_html`, `is_reachable`) -
/// built once via `LazyLock`, not per call. Each `reqwest::Client` owns its
/// own connection pool and TLS session cache; rebuilding one per request
/// (the previous behavior) threw both away between otherwise-consecutive
/// requests to the same host for no benefit, and - worse - `fetch_html`'s
/// client had no timeout configured at all, so a server that accepted the
/// connection but then never responded (or trickled bytes forever) could
/// hang that request indefinitely.
///
/// `connect_timeout` bounds how long establishing the TCP/TLS connection
/// itself may take; the overall `timeout` bounds the entire request
/// including reading the response body. `is_reachable` layers its own
/// shorter per-request `.timeout(8s)` on top for its own reasons (see that
/// function) - a per-request timeout overrides the client default for that
/// one call without needing a second client.
///
/// `redirect`: reqwest follows redirects by default, which means a
/// same-origin-looking URL that SSRF-guards clean could still redirect to
/// an internal address mid-chain. This policy caps the chain at 10 hops
/// (reqwest's own default limit, made explicit since a custom policy
/// doesn't inherit it - see `redirect::Policy::custom`'s own doc comment)
/// and rejects any hop whose target host is a literal non-global IP. See
/// `url_is_publicly_routable`'s doc comment for why this - a literal-IP
/// check only, not full re-resolution - is what happens here, and what it
/// leaves unprotected.
static HTTP_CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            const MAX_REDIRECT_HOPS: usize = 10;
            if attempt.previous().len() >= MAX_REDIRECT_HOPS {
                return attempt.error(RedirectBlocked("too many redirects".to_string()));
            }
            // Owned, not borrowed from `attempt.url()` - `Attempt::error`
            // consumes `attempt` by value, which would otherwise conflict
            // with a borrow still alive from `host_str()`.
            let blocked_host: Option<String> = attempt.url().host_str().and_then(|host| {
                host.parse::<std::net::IpAddr>()
                    .ok()
                    .filter(|ip| ip_is_non_global(*ip))
                    .map(|_| host.to_string())
            });
            match blocked_host {
                Some(host) => attempt.error(RedirectBlocked(format!(
                    "redirect target {} is not publicly routable",
                    host
                ))),
                None => attempt.follow(),
            }
        }))
        .build()
        .expect("HTTP_CLIENT: static client configuration (timeouts + redirect policy) is always valid")
});

/// Error type for `HTTP_CLIENT`'s redirect policy - `redirect::Attempt::error`
/// requires a real `std::error::Error`, not a bare `String`.
#[derive(Debug)]
struct RedirectBlocked(String);

impl std::fmt::Display for RedirectBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for RedirectBlocked {}

/// Whether `ip` belongs to any address class that isn't really "the public
/// internet" - the set an SSRF guard needs to reject so a user-supplied URL
/// (via `/api/analyze` or the unauthenticated `/api/link-check` verify
/// queue) can't be used to probe or reach internal infrastructure: loopback,
/// RFC 1918 private ranges, link-local (which includes the 169.254.169.254
/// cloud metadata endpoint that AWS/Railway-style platforms expose to their
/// own instances), CGNAT (100.64.0.0/10), unspecified, broadcast,
/// multicast, and IETF-reserved space - plus the IPv6 equivalents. An
/// IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) is unwrapped to its embedded
/// IPv4 form first, so `::ffff:169.254.169.254` doesn't slip past as "just
/// some other IPv6 address".
fn ip_is_non_global(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => ipv4_is_non_global(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return ipv4_is_non_global(mapped);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // fc00::/7 - unique local addresses (IPv6's rough analog
                // of RFC 1918 private space).
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                // fe80::/10 - link-local.
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn ipv4_is_non_global(v4: std::net::Ipv4Addr) -> bool {
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local() // includes 169.254.169.254
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        // 100.64.0.0/10 - carrier-grade NAT space, not covered by any of
        // std's own `Ipv4Addr::is_*` classifiers.
        || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 0x40)
        // 240.0.0.0/4 - IETF reserved (not exposed as a stable std method).
        || v4.octets()[0] >= 240
}

/// SSRF guard: only allows a fetch to proceed if `url` uses `http`/`https`
/// and its host resolves to a publicly-routable address. Called at the top
/// of both `fetch_html` and `is_reachable`, the two functions that fetch a
/// caller-supplied URL - without this, either one is a general-purpose
/// internal port scanner/prober: `/api/analyze` accepts any URL from an
/// authenticated caller, and `/api/link-check`'s verify queue accepts one
/// from an *unauthenticated* one.
///
/// Resolves the host with `tokio::net::lookup_host` and rejects if *any*
/// returned address is non-global (see `ip_is_non_global`) - not just the
/// first - since a multi-A-record host could list a public address first
/// and a private one second specifically to defeat a check that only
/// looked at one. A literal IP host (`http://169.254.169.254/`) is checked
/// directly, skipping resolution entirely.
///
/// This is a pre-flight check against the *initial* URL, run once before
/// any request is sent - it does NOT close the DNS-rebinding gap: a
/// hostname that resolves to a public address here can, moments later when
/// `HTTP_CLIENT` performs its own independent DNS resolution to actually
/// connect, resolve to something else (a private address) instead, since
/// nothing pins the address this check observed to the one the connection
/// actually uses. Closing that fully would need a custom resolver/connector
/// that reuses the exact resolved address from this check, which reqwest
/// doesn't expose a way to do. `HTTP_CLIENT`'s redirect policy separately
/// guards every hop of a redirect chain against a literal-IP target (the far
/// more common real-world SSRF vector - a public URL that redirects
/// straight to an internal one) but, being synchronous, has the same
/// can't-re-resolve-a-hostname limitation for a redirect to a hostname
/// rather than a literal IP.
pub async fn url_is_publicly_routable(url: &url::Url) -> Result<(), String> {
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(format!("unsupported URL scheme: {}", url.scheme()));
    }
    let host = url.host_str().ok_or_else(|| "URL has no host".to_string())?;

    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if ip_is_non_global(ip) {
            return Err(format!("URL host {} is not publicly routable", host));
        }
        return Ok(());
    }

    // A hostname - resolve it the way the actual connection will, and
    // reject if any returned address is non-global. `lookup_host` takes a
    // "host:port" pair; the port value itself is irrelevant to resolution,
    // so falling back to 80 when the URL doesn't specify one is just
    // filler to satisfy the API shape.
    let port = url.port_or_known_default().unwrap_or(80);
    let mut addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("failed to resolve host {}: {}", host, e))?
        .peekable();
    if addrs.peek().is_none() {
        return Err(format!("host {} did not resolve to any address", host));
    }
    for addr in addrs {
        if ip_is_non_global(addr.ip()) {
            return Err(format!(
                "URL host {} resolves to a non-public address ({})",
                host,
                addr.ip()
            ));
        }
    }
    Ok(())
}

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

/// A `fetch_html` failure. `RateLimited` (HTTP 429) is distinguished from
/// everything else because it's the one failure mode worth retrying rather
/// than giving up on - see `crawler::bot::crawl_one`, which requeues a
/// rate-limited URL for a later tick instead of marking it permanently
/// failed the way every other fetch error is.
#[derive(Debug, Clone)]
pub enum FetchError {
    RateLimited,
    Other(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::RateLimited => write!(f, "HTTP 429: rate limited"),
            FetchError::Other(msg) => write!(f, "{}", msg),
        }
    }
}

/// Fetch a URL's raw HTML body, following redirects. Doesn't do any content
/// extraction - see `process_html` for that.
pub async fn fetch_html(url: &str) -> Result<FetchedHtml, FetchError> {
    let parsed_url = url::Url::parse(url).map_err(|e| FetchError::Other(format!("invalid URL: {}", e)))?;
    url_is_publicly_routable(&parsed_url).await.map_err(FetchError::Other)?;

    let mut response = HTTP_CLIENT
        .get(url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .map_err(|e| FetchError::Other(format!("Failed to fetch URL: {}", e)))?;

    if !response.status().is_success() {
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(FetchError::RateLimited);
        }
        return Err(FetchError::Other(format!("HTTP {}: {}", response.status(), url)));
    }

    // Reject non-HTML responses before ever reading the body. URL-extension
    // filtering (see `preprocessing::links::has_non_html_extension`) catches
    // most of this before a request is even made, but an extensionless URL
    // serving a PDF or other binary resource slips past that - and feeding
    // one through readability/LLM analysis either fails outright or (for a
    // PDF, whose internal stream bytes often decode to superficially
    // plausible ASCII) produces enough garbage "text" to clear
    // MIN_CONTENT_WORDS and burn a real, billed LLM call analyzing binary
    // noise. Absent/unparseable Content-Type is let through - same
    // "default allow when unsure" stance as the rest of the crawler.
    if let Some(content_type) = response.headers().get(reqwest::header::CONTENT_TYPE) {
        if let Ok(content_type) = content_type.to_str() {
            let mime = content_type.split(';').next().unwrap_or("").trim().to_lowercase();
            if !mime.is_empty() && mime != "text/html" && mime != "application/xhtml+xml" {
                return Err(FetchError::Other(format!("not HTML (Content-Type: {}): {}", mime, url)));
            }
        }
    }

    // Capture the post-redirect URL before consuming the response body -
    // reqwest follows redirects by default, so this may differ from `url`.
    let resolved_url = crate::preprocessing::links::normalize_url(response.url());

    // Stream the body rather than `response.text()`'s single buffered read,
    // so an oversized (or endless) body can be aborted as soon as it
    // crosses `MAX_RESPONSE_BODY_BYTES` instead of being fully buffered
    // into memory first and rejected only afterward.
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| FetchError::Other(format!("Failed to read response body: {}", e)))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE_BODY_BYTES {
            return Err(FetchError::Other(format!(
                "response body exceeded {} byte cap: {}",
                MAX_RESPONSE_BODY_BYTES, url
            )));
        }
        body.extend_from_slice(&chunk);
    }
    let html = String::from_utf8(body)
        .map_err(|e| FetchError::Other(format!("response body wasn't valid UTF-8: {}", e)))?;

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
    // A URL that fails to parse, or fails the SSRF guard, isn't a
    // "confirmed gone" signal - it's ambiguous, and this function's whole
    // stance (see its own doc comment) is to treat ambiguity as "still
    // there" rather than prune on it. In practice this should be rare: any
    // URL reaching `is_reachable` was already fetched successfully once
    // (it's in the index) or came from `/api/link-check`'s own crawl, both
    // of which already require a routable target.
    let Ok(parsed_url) = url::Url::parse(url) else {
        return true;
    };
    if url_is_publicly_routable(&parsed_url).await.is_err() {
        return true;
    }

    let response = HTTP_CLIENT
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

/// Same as `process_html`, but run on tokio's blocking thread pool via
/// `spawn_blocking`. Readability's HTML parsing (and the `scraper`
/// fallback) is synchronous, CPU-bound work - left inline in an async
/// function, a slow/complex page here ties up one of the runtime's worker
/// threads, which also serve every other in-flight request (the search UI,
/// admin pages, `/api/analyze`), making unrelated requests visibly stall
/// while one page is being parsed. Every caller should use this, not
/// `process_html` directly.
pub async fn process_html_blocking(
    fetched: FetchedHtml,
    non_html_extensions: Vec<String>,
) -> Result<FetchedPage, String> {
    tokio::task::spawn_blocking(move || process_html(&fetched, &non_html_extensions))
        .await
        .map_err(|e| format!("Content extraction task panicked: {}", e))?
}

/// Extract internal/external links from already-fetched HTML, then extract
/// article content using readability (falling back to scraper, then raw
/// tag-stripped HTML).
pub fn process_html(fetched: &FetchedHtml, non_html_extensions: &[String]) -> Result<FetchedPage, String> {
    // Extract links from the raw HTML before readability strips everything
    // down to article content, resolving relative links against the actual
    // (post-redirect) location of the page.
    let links = extract_links(&fetched.html, &fetched.resolved_url, non_html_extensions);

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
            tracing::warn!("Readability extraction failed: {}, falling back to scraper", e);
            extract_with_scraper(html).or_else(|_| {
                tracing::warn!("Scraper extraction failed, using raw HTML with tag stripping");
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

/// Same as `preprocess_document`, but run on tokio's blocking thread pool -
/// same reasoning as `process_html_blocking`: the char-by-char HTML
/// stripping in `Preprocessor::clean_document` is synchronous CPU work,
/// and shouldn't tie up a worker thread that unrelated requests (the
/// search UI, admin pages) are also relying on. Every caller should use
/// this, not `preprocess_document` directly.
pub async fn preprocess_document_blocking(
    document: Document,
    strip_markup: Option<StripMarkupMode>,
) -> Document {
    let fallback = document.clone();
    match tokio::task::spawn_blocking(move || preprocess_document(&document, strip_markup)).await {
        Ok(cleaned) => cleaned,
        Err(e) => {
            tracing::error!("Preprocessing task panicked, using unprocessed text: {}", e);
            fallback
        }
    }
}

/// Whether a cleaned document's word count exceeds the configured limit.
/// `max_words == 0` means unlimited (never exceeded).
pub fn exceeds_word_limit(word_count: usize, max_words: usize) -> bool {
    max_words > 0 && word_count > max_words
}

/// Minimum number of already-indexed pages required before `"adaptive"`
/// mode's pooled budget kicks in (see `Settings::max_content_words_mode`) -
/// below this, adaptive mode is indistinguishable from a fixed cap at
/// `Settings::max_content_words`. Without a floor like this, a corpus that
/// happens to start with one huge page could hand out an enormous budget to
/// everything that follows, based on essentially no data.
pub const ADAPTIVE_MIN_INDEXED_PAGES: u64 = 100;

/// Ceiling on how large `Settings::adaptive_word_pool` may grow, expressed
/// as a multiple of the nominal per-page allowance
/// (`Settings::max_content_words`) - without this, a long run of naturally
/// short pages could let a single subsequent page balloon far past
/// anything reasonable to send to the LLM in one call.
pub const ADAPTIVE_POOL_CEILING_MULTIPLE: f64 = 10.0;

/// The word-count allowance available to a page under `"adaptive"` mode:
/// `nominal` (`Settings::max_content_words`, the target per-page average)
/// plus whatever unused allowance has rolled over from previous pages
/// (`pool` - see `Settings::adaptive_word_pool`) - but only once at least
/// `ADAPTIVE_MIN_INDEXED_PAGES` pages are already indexed; below that the
/// pool contributes nothing and this is just `nominal`.
pub fn adaptive_allowance(nominal: usize, pool: f64, indexed_page_count: u64) -> usize {
    if indexed_page_count < ADAPTIVE_MIN_INDEXED_PAGES {
        return nominal;
    }
    nominal.saturating_add(pool.max(0.0) as usize)
}

/// How `Settings::adaptive_word_pool` changes after a page of `word_count`
/// words is actually processed under a `nominal` allowance: unused
/// allowance rolls over (a short page leaves a surplus for a future long
/// one), clamped to `ADAPTIVE_POOL_CEILING_MULTIPLE * nominal` so it can't
/// grow unbounded, and never below zero. A page that didn't fit even
/// `nominal` plus the existing pool is deferred rather than processed (see
/// `crawler::bot::crawl_one`), so this never needs to represent a page that
/// overdrew the pool.
pub fn update_adaptive_pool(pool: f64, nominal: usize, word_count: usize) -> f64 {
    let delta = nominal as f64 - word_count as f64;
    let ceiling = (nominal as f64 * ADAPTIVE_POOL_CEILING_MULTIPLE).max(0.0);
    (pool + delta).clamp(0.0, ceiling)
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
    pub usage: Option<crate::llm::TokenUsage>,
}

/// Parse a raw LLM response into a `DocumentAnalysis`, tolerating a failure
/// by falling back to a default analysis plus a `parse_error` describing
/// what went wrong - shared by `run_analysis` (the synchronous path) and
/// the crawler's batch-result path (see `crawler::bot`), so a raw response
/// string is turned into a page the same way regardless of which path
/// produced it.
pub fn parse_analysis_response(response: &str) -> (DocumentAnalysis, Option<String>) {
    let cleaned_response = clean_json_response(response);
    match serde_json::from_str::<DocumentAnalysis>(&cleaned_response) {
        Ok(parsed) => (parsed, None),
        Err(e) => {
            tracing::error!("Failed to parse LLM response as JSON: {}", e);
            tracing::error!(
                "Raw response (first 500 chars): {}",
                &response[..response.len().min(500)]
            );
            tracing::error!(
                "Cleaned response (first 500 chars): {}",
                &cleaned_response[..cleaned_response.len().min(500)]
            );
            (
                DocumentAnalysis::default(),
                Some(format!("JSON parse error: {}", e)),
            )
        }
    }
}

/// Prompt, call the LLM, and parse the response for an already-preprocessed
/// document (see `preprocess_document`). `enable_prompt_caching` is
/// `Settings.llm_prompt_caching_enabled` - see
/// `prompt::PromptBuilder::cache_boundary`.
pub async fn run_analysis(
    llm_config: &LlmConfig,
    cleaned_document: &Document,
    analysis_config: &AnalysisConfig,
    enable_prompt_caching: bool,
) -> Result<AnalysisOutcome, String> {
    run_analysis_with_store(None, llm_config, cleaned_document, analysis_config, enable_prompt_caching).await
}

/// Stable per-process identity used to distinguish this instance's live
/// requests from stale running records left by a previous process. This also
/// prevents overlapping Railway deployments from misclassifying each other's
/// active requests as abandoned.
pub fn llm_execution_owner_id() -> &'static str {
    static OWNER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    OWNER.get_or_init(|| {
        let mut random_id = [0u8; 16];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut random_id);
        format!("{}-{}", std::process::id(), random_id.iter().map(|b| format!("{:02x}", b)).collect::<String>())
    })
}

/// Submit a durable one-request provider batch for Anthropic/Mistral and wait
/// for its terminal result. The durable job ID is the provider custom_id; Mistral
/// also receives it as batch metadata. Persist the provider batch ID before polling
/// so a process restart can resume without submitting duplicate work.
async fn run_durable_provider_batch(
    backend: &dyn crate::llm::LlmBackend,
    db: &crate::db::Store,
    job_id: &str,
    prompt: &str,
    cache_boundary: Option<usize>,
) -> Result<crate::llm::AnalyzeResult, String> {
    let metadata = serde_json::json!({ "clairity_job_id": job_id });
    let requests = [crate::llm::BatchRequest {
        custom_id: job_id.to_string(),
        prompt: prompt.to_string(),
        cache_boundary,
    }];
    let batch_id = backend.submit_batch_with_metadata(&requests, &metadata).await
        .map_err(|e| format!("Failed to submit durable provider batch: {}", e))?;
    db.record_llm_provider_batch_id(job_id, &batch_id).await?;

    loop {
        match backend.poll_batch(&batch_id).await
            .map_err(|e| format!("Failed to poll durable provider batch {}: {}", batch_id, e))? {
            crate::llm::BatchStatus::Pending => tokio::time::sleep(std::time::Duration::from_secs(2)).await,
            crate::llm::BatchStatus::Failed(reason) => {
                return Err(format!("Durable provider batch {} failed: {}", batch_id, reason));
            }
            crate::llm::BatchStatus::Completed => {
                let results = backend.fetch_batch_results(&batch_id).await
                    .map_err(|e| format!("Failed to fetch durable provider batch {}: {}", batch_id, e))?;
                let matches = results.into_iter().filter(|result| result.custom_id == job_id).collect::<Vec<_>>();
                if matches.len() != 1 {
                    return Err(format!(
                        "Durable provider batch {} returned {} results for job {}; expected exactly one",
                        batch_id, matches.len(), job_id
                    ));
                }
                let result = matches.into_iter().next().unwrap();
                let text = result.response.map_err(|e| format!("Provider batch request failed: {}", e))?;
                return Ok(crate::llm::AnalyzeResult {
                    text,
                    usage: result.usage,
                    provider_request_id: None,
                });
            }
        }
    }
}

/// Recover a durable Anthropic/Mistral batch after restart. Mistral's batch-level
/// metadata can identify even an in-progress batch. Anthropic does not expose
/// custom IDs until results exist, so only ended batches are candidates there.
async fn lookup_durable_provider_batch(
    backend: &dyn crate::llm::LlmBackend,
    db: &crate::db::Store,
    job: &crate::db::DurableLlmJob,
) -> Result<crate::llm::SyncRequestLookup, String> {
    let mut batch_id = job.provider_batch_id.clone();
    if batch_id.is_none() {
        let batches = backend.list_batches().await
            .map_err(|e| format!("Failed to list provider batches: {}", e))?;
        let mut candidates = Vec::new();
        if job.provider == "mistral" {
            for batch in batches {
                if batch.metadata.as_ref()
                    .and_then(|value| value.get("clairity_job_id"))
                    .and_then(serde_json::Value::as_str) == Some(job.job_id.as_str()) {
                    candidates.push(batch.id);
                }
            }
        } else if job.provider == "anthropic" {
            for batch in batches.into_iter().filter(|batch| batch.status == "ended") {
                if let Ok(results) = backend.fetch_batch_results(&batch.id).await {
                    if results.iter().any(|result| result.custom_id == job.job_id) {
                        candidates.push(batch.id);
                    }
                }
            }
        }
        candidates.sort();
        candidates.dedup();
        if candidates.len() != 1 {
            return Ok(crate::llm::SyncRequestLookup::Unknown);
        }
        batch_id = candidates.into_iter().next();
    }
    let batch_id = batch_id.unwrap();
    db.record_llm_provider_batch_id(&job.job_id, &batch_id).await?;
    match backend.poll_batch(&batch_id).await
        .map_err(|e| format!("Failed to poll recovered provider batch {}: {}", batch_id, e))? {
        crate::llm::BatchStatus::Pending => Ok(crate::llm::SyncRequestLookup::Pending),
        crate::llm::BatchStatus::Failed(_) => Ok(crate::llm::SyncRequestLookup::Unknown),
        crate::llm::BatchStatus::Completed => {
            let results = backend.fetch_batch_results(&batch_id).await
                .map_err(|e| format!("Failed to fetch recovered provider batch {}: {}", batch_id, e))?;
            let matches = results.into_iter().filter(|result| result.custom_id == job.job_id).collect::<Vec<_>>();
            if matches.len() != 1 {
                return Ok(crate::llm::SyncRequestLookup::Unknown);
            }
            let result = matches.into_iter().next().unwrap();
            match result.response {
                Ok(text) => Ok(crate::llm::SyncRequestLookup::Completed(crate::llm::AnalyzeResult {
                    text,
                    usage: result.usage,
                    provider_request_id: None,
                })),
                Err(_) => Ok(crate::llm::SyncRequestLookup::Unknown),
            }
        }
    }
}

/// Run a synchronous LLM request with a durable ledger entry when MongoDB is
/// configured. The full request is committed before the provider is called;
/// the raw response and parsed result are committed before success is returned.
pub async fn run_analysis_with_store(
    db: Option<&crate::db::Store>,
    llm_config: &LlmConfig,
    cleaned_document: &Document,
    analysis_config: &AnalysisConfig,
    enable_prompt_caching: bool,
) -> Result<AnalysisOutcome, String> {
    let backend = create_backend(llm_config)
        .await
        .map_err(|e| format!("Failed to create LLM backend: {}", e))?;

    let prompt_builder = PromptBuilder::new();
    let prompt = prompt_builder.build_prompt(cleaned_document, analysis_config);
    let cache_boundary = enable_prompt_caching.then(|| prompt_builder.cache_boundary(analysis_config));

    // Generate independent, collision-resistant durable job and correlation IDs.
    // The correlation key is persisted before dispatch; providers are only sent
    // an idempotency header if a backend later advertises that exact guarantee.
    let mut random_id = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut random_id);
    let job_id = format!("llm-{}", random_id.iter().map(|b| format!("{:02x}", b)).collect::<String>());
    let mut idempotency_bytes = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut idempotency_bytes);
    let idempotency_key = format!("clairity-{}", idempotency_bytes.iter().map(|b| format!("{:02x}", b)).collect::<String>());

    if let Some(db) = db {
        let request_doc = mongodb::bson::doc! {
            "prompt": prompt.clone(),
            "document": mongodb::bson::to_bson(cleaned_document)
                .map_err(|e| format!("Could not serialize durable LLM request document: {}", e))?,
            "analysis_config": mongodb::bson::to_bson(analysis_config)
                .map_err(|e| format!("Could not serialize durable LLM analysis config: {}", e))?,
            "cache_boundary": cache_boundary.map(|v| v as i64).unwrap_or(-1_i64),
            "prompt_caching_enabled": enable_prompt_caching,
        };
        db.save_llm_job(&job_id, &format!("{:?}", llm_config.backend_type).to_lowercase(),
            Some(&llm_config.model), &idempotency_key, &request_doc).await?;
        db.mark_llm_job_running(&job_id, llm_execution_owner_id()).await?;
    }

    let correlation_metadata = db.map(|_| {
        serde_json::json!({ "clairity_job_id": job_id })
    });
    let result = match if db.is_some()
        && matches!(llm_config.backend_type, crate::llm::BackendType::Anthropic | crate::llm::BackendType::Mistral) {
        run_durable_provider_batch(backend.as_ref(), db.unwrap(), &job_id, &prompt, cache_boundary).await
    } else {
        backend.analyze_with_metadata(
            &prompt,
            cleaned_document,
            analysis_config,
            cache_boundary,
            correlation_metadata.as_ref(),
        ).await.map_err(|error| error.to_string())
    } {
        Ok(result) => result,
        Err(error) => {
            let message = format!("LLM error: {}", error);
            if let Some(db) = db {
                let persist = if matches!(llm_config.backend_type, crate::llm::BackendType::Anthropic | crate::llm::BackendType::Mistral) {
                    db.mark_llm_job_ambiguous(&job_id, &message).await
                } else {
                    db.fail_llm_job(&job_id, &message).await
                };
                if let Err(persist_error) = persist {
                    return Err(format!("{}; additionally failed to persist job outcome: {}", message, persist_error));
                }
            }
            return Err(message);
        }
    };

    if let (Some(db), Some(provider_request_id)) = (db, result.provider_request_id.as_deref()) {
        db.record_llm_provider_request_id(&job_id, provider_request_id).await?;
    }

    let (parsed, parse_error) = parse_analysis_response(&result.text);
    let outcome = AnalysisOutcome {
        parsed,
        raw_response: result.text,
        usage: result.usage,
        parse_error,
    };

    if let Some(db) = db {
        let result_doc = mongodb::bson::doc! {
            "raw_response": outcome.raw_response.clone(),
            "provider_request_id": result.provider_request_id,
            "idempotency_key": idempotency_key,
            "parsed": mongodb::bson::to_bson(&outcome.parsed)
                .map_err(|e| format!("Could not serialize durable LLM result: {}", e))?,
            "usage": outcome.usage.map(|usage| mongodb::bson::to_bson(&usage)
                .unwrap_or(mongodb::bson::Bson::Null)).unwrap_or(mongodb::bson::Bson::Null),
            "parse_error": outcome.parse_error.clone(),
        };
        db.complete_llm_job(&job_id, &result_doc).await?;
    }

    Ok(outcome)
}

/// Resume requests which were durably queued but had not yet entered the
/// provider call when the previous process stopped. Only queued records are
/// eligible: running records are marked ambiguous during startup and are
/// deliberately excluded to avoid duplicate billable submissions.
pub async fn resume_queued_single_llm_jobs(
    db: &crate::db::Store,
    llm_config: &LlmConfig,
) -> Result<usize, String> {
    let jobs = db.load_unresolved_llm_jobs().await?;
    let backend = create_backend(llm_config).await
        .map_err(|e| format!("Failed to create recovery LLM backend: {}", e))?;
    let owner = llm_execution_owner_id();
    let mut resumed = 0usize;

    for job in jobs.into_iter().filter(|job| job.status == "queued") {
        let expected_provider = format!("{:?}", llm_config.backend_type).to_lowercase();
        if job.provider != expected_provider || job.model.as_deref() != Some(llm_config.model.as_str()) {
            tracing::warn!("Leaving queued LLM job {} untouched: persisted provider/model ({}/{:?}) does not match configured backend/model ({}/{})",
                job.job_id, job.provider, job.model, expected_provider, llm_config.model);
            continue;
        }
        let prompt = job.request.get_str("prompt")
            .map_err(|e| format!("Queued LLM job {} has no valid prompt: {}", job.job_id, e))?;
        let document: Document = mongodb::bson::from_bson(job.request.get("document").cloned()
            .ok_or_else(|| format!("Queued LLM job {} has no document", job.job_id))?)
            .map_err(|e| format!("Queued LLM job {} has invalid document: {}", job.job_id, e))?;
        let analysis_config: AnalysisConfig = mongodb::bson::from_bson(job.request.get("analysis_config").cloned()
            .ok_or_else(|| format!("Queued LLM job {} has no analysis config", job.job_id))?)
            .map_err(|e| format!("Queued LLM job {} has invalid analysis config: {}", job.job_id, e))?;
        let cache_boundary = job.request.get_i64("cache_boundary").ok()
            .filter(|value| *value >= 0).map(|value| value as usize);

        // Only one overlapping process can claim a queued record. If a
        // different process won the race, leave the job to that worker.
        if !db.claim_queued_llm_job(&job.job_id, owner).await? {
            continue;
        }
        let correlation_metadata = serde_json::json!({
            "clairity_job_id": job.job_id,
        });
        match if matches!(llm_config.backend_type, crate::llm::BackendType::Anthropic | crate::llm::BackendType::Mistral) {
            run_durable_provider_batch(backend.as_ref(), db, &job.job_id, prompt, cache_boundary).await
        } else {
            backend.analyze_with_metadata(
                prompt,
                &document,
                &analysis_config,
                cache_boundary,
                Some(&correlation_metadata),
            ).await.map_err(|error| error.to_string())
        } {
            Ok(result) => {
                if let Some(provider_request_id) = result.provider_request_id.as_deref() {
                    db.record_llm_provider_request_id(&job.job_id, provider_request_id).await?;
                }
                let (parsed, parse_error) = parse_analysis_response(&result.text);
                let result_doc = mongodb::bson::doc! {
                    "raw_response": result.text,
                    "provider_request_id": result.provider_request_id,
                    "idempotency_key": job.idempotency_key,
                    "parsed": mongodb::bson::to_bson(&parsed)
                        .map_err(|e| format!("Could not serialize recovered LLM result: {}", e))?,
                    "usage": result.usage.map(|usage| mongodb::bson::to_bson(&usage)
                        .unwrap_or(mongodb::bson::Bson::Null)).unwrap_or(mongodb::bson::Bson::Null),
                    "parse_error": parse_error,
                    "recovered_after_restart": true,
                };
                db.complete_llm_job(&job.job_id, &result_doc).await?;
                resumed += 1;
            }
            Err(error) => {
                let message = format!("Recovery batch/request interrupted: {}", error);
                if matches!(llm_config.backend_type, crate::llm::BackendType::Anthropic | crate::llm::BackendType::Mistral) {
                    db.mark_llm_job_ambiguous(&job.job_id, &message).await?;
                } else {
                    db.fail_llm_job(&job.job_id, &format!("Recovery retry failed: {}", error)).await?;
                }
                tracing::warn!("Queued LLM job {} did not reach a durable terminal result: {}", job.job_id, error);
            }
        }
    }
    Ok(resumed)
}

/// Reconcile ambiguous synchronous requests without resubmitting them.
/// Only a provider's authoritative NotAccepted response returns a job to the
/// queued retry path. Pending, unsupported, missing identifiers and lookup
/// errors remain ambiguous and are explicitly recorded as still unknown.
pub async fn reconcile_ambiguous_single_llm_jobs(
    db: &crate::db::Store,
    llm_config: &LlmConfig,
) -> Result<(usize, usize, usize), String> {
    let jobs = db.load_unresolved_llm_jobs().await?;
    let backend = match create_backend(llm_config).await {
        Ok(backend) => backend,
        Err(error) => {
            for job in jobs.iter().filter(|job| job.status == "ambiguous") {
                db.record_llm_reconciliation_outcome(&job.job_id, "still_unknown").await?;
            }
            return Err(format!("Failed to create reconciliation LLM backend: {}", error));
        }
    };
    let capabilities = backend.sync_request_capabilities();
    let mut completed = 0usize;
    let mut not_accepted = 0usize;
    let mut still_unknown = 0usize;

    for job in jobs.into_iter().filter(|job| job.status == "ambiguous") {
        let expected_provider = format!("{:?}", llm_config.backend_type).to_lowercase();
        if job.provider != expected_provider || job.model.as_deref() != Some(llm_config.model.as_str()) {
            tracing::warn!("Leaving ambiguous LLM job {} unknown: persisted provider/model does not match configured backend/model", job.job_id);
            db.record_llm_reconciliation_outcome(&job.job_id, "still_unknown").await?;
            still_unknown += 1;
            continue;
        }

        let provider_request_id = job.provider_request_id.as_deref()
            .filter(|id| !id.trim().is_empty());
        let lookup = if matches!(llm_config.backend_type, crate::llm::BackendType::Anthropic | crate::llm::BackendType::Mistral) {
            lookup_durable_provider_batch(backend.as_ref(), db, &job).await
        } else if (provider_request_id.is_some() && capabilities.lookup_by_request_id)
            || capabilities.lookup_by_metadata {
            backend.lookup_sync_request(crate::llm::SyncRequestLookupQuery {
                provider_request_id,
                clairity_job_id: capabilities.lookup_by_metadata.then_some(job.job_id.as_str()),
                idempotency_key: None,
            }).await.map_err(|error| error.to_string())
        } else {
            db.record_llm_reconciliation_outcome(&job.job_id, "still_unknown").await?;
            still_unknown += 1;
            continue;
        };

        match lookup {
            Ok(crate::llm::SyncRequestLookup::Completed(result)) => {
                let (parsed, parse_error) = parse_analysis_response(&result.text);
                let result_doc = mongodb::bson::doc! {
                    "raw_response": result.text,
                    "provider_request_id": result.provider_request_id.or(job.provider_request_id.clone()),
                    "idempotency_key": job.idempotency_key,
                    "parsed": mongodb::bson::to_bson(&parsed)
                        .map_err(|e| format!("Could not serialize reconciled LLM result: {}", e))?,
                    "usage": result.usage.map(|usage| mongodb::bson::to_bson(&usage)
                        .unwrap_or(mongodb::bson::Bson::Null)).unwrap_or(mongodb::bson::Bson::Null),
                    "parse_error": parse_error,
                    "reconciled_after_restart": true,
                };
                db.complete_reconciled_llm_job(&job.job_id, &result_doc).await?;
                completed += 1;
            }
            Ok(crate::llm::SyncRequestLookup::NotAccepted) => {
                db.mark_ambiguous_llm_job_not_accepted(&job.job_id).await?;
                not_accepted += 1;
            }
            Ok(crate::llm::SyncRequestLookup::Pending) => {
                db.record_llm_reconciliation_outcome(&job.job_id, "pending").await?;
                still_unknown += 1;
            }
            Ok(crate::llm::SyncRequestLookup::Unknown) | Err(_) => {
                db.record_llm_reconciliation_outcome(&job.job_id, "still_unknown").await?;
                still_unknown += 1;
            }
        }
    }

    Ok((completed, not_accepted, still_unknown))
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

/// Whether `page` (already analyzed and built, not yet stored) is an
/// unwanted repeat of something already in the corpus - checked per
/// `Settings.near_duplicate_detection`. Returns a short, human-readable
/// reason if so, for the caller to log and use to downgrade `page.status`
/// to `link_only` before upserting (the page is still stored - kept for
/// its links, just never surfaced as a search result, same treatment as
/// thin/oversized content). A no-op (returns `None`) unless `page.status`
/// is already `STATUS_INDEXED` - a page headed for `link_only` for some
/// other reason doesn't need this.
///
/// Title match (see `Store::find_url_with_title`): always checked, not
/// gated by `Settings.near_duplicate_detection` at all - it's a single
/// indexed-field lookup, cheap enough to run unconditionally, unlike the
/// two mode-gated checks below.
///
/// `"llm"`/`"both"`: trusts `page.analysis.is_aggregator`, populated by the
/// LLM only when that field was actually asked for at analysis time (see
/// `AnalysisConfig::detect_aggregator_pages`) - free to check here, no
/// extra cost.
///
/// `"embeddings"`/`"both"`: embeds `page` and checks Qdrant's single
/// nearest neighbor against `Settings.near_duplicate_similarity_threshold`.
/// Requires semantic search to be configured - a no-op otherwise. Costs one
/// Voyage call regardless of the outcome, and - if `page` isn't a
/// duplicate after all - `embed_and_index` will embed it again later (a
/// second Voyage call). Accepted as a simplicity/cost tradeoff: Voyage
/// calls are cheap, and this keeps the duplicate check and the indexing
/// embedding fully independent rather than threading a precomputed vector
/// through both call sites.
pub async fn near_duplicate_reason(
    db: Option<&crate::db::Store>,
    semantic: Option<&SemanticServices>,
    page: &StoredPage,
    settings: &crate::db::Settings,
) -> Option<String> {
    if page.status != crate::db::STATUS_INDEXED {
        return None;
    }

    // Title match: a single indexed-field lookup, no embedding/LLM call, so
    // it runs unconditionally regardless of `near_duplicate_detection`'s
    // mode - see `Store::find_url_with_title`. `db` is `Option` purely so
    // this stays unit-testable without a live MongoDB connection; every
    // real caller always has one.
    if let (Some(db), Some(title)) = (db, page.title.as_deref()) {
        if let Ok(Some(dup_url)) = db.find_url_with_title(title, &page.url).await {
            return Some(format!("same title as {} (exact match)", dup_url));
        }
    }

    let mode = settings.near_duplicate_detection.as_str();

    if matches!(mode, "llm" | "both") && page.analysis.is_aggregator == Some(true) {
        return Some("flagged by the LLM as a listicle/aggregator entry".to_string());
    }
    if !matches!(mode, "embeddings" | "both") {
        return None;
    }
    let semantic = semantic?;
    let text = embedding_text(page);
    if text.trim().is_empty() {
        return None;
    }
    let vector = semantic.voyage.embed(&text, InputType::Document).await.ok()?;
    let neighbors = semantic.qdrant.search(vector, 1).await.ok()?;
    let (dup_url, similarity) = neighbors.into_iter().next()?;
    if similarity as f64 >= settings.near_duplicate_similarity_threshold {
        Some(format!("near-duplicate of {} (similarity {:.3})", dup_url, similarity))
    } else {
        None
    }
}

/// Whether `page` (already headed for `STATUS_INDEXED`) should be
/// downgraded to `link_only` for scoring below `Settings::min_quality_total`
/// - the quality-floor counterpart to `near_duplicate_reason` above,
/// deliberately mirroring its shape (same "one shared helper, checked at
/// both places a page is finished" pattern - `crawler::bot::finish_page` and
/// `handlers::analyze_handler`) so the two downgrade checks can't drift on
/// what "not fit for search" means between the crawler and `/analyze`.
///
/// A no-op (`None`) unless `page.status` is already `STATUS_INDEXED` (a page
/// already headed for `link_only` for some other reason - missing title,
/// overview page, a near-duplicate, etc. - doesn't need a second downgrade
/// or a second event) or unless `Settings::min_quality_total_enabled` is
/// `false` (the default - see that field's doc comment for why this is a
/// separate bool rather than a magic sentinel on `min_quality_total`
/// itself). Purely synchronous, unlike `near_duplicate_reason`: no DB
/// lookup, no embedding call, just arithmetic already available on `page`.
pub fn quality_floor_reason(page: &StoredPage, settings: &crate::db::Settings) -> Option<String> {
    if page.status != crate::db::STATUS_INDEXED || !settings.min_quality_total_enabled {
        return None;
    }
    let total = page.analysis.quality.total();
    if total < settings.min_quality_total {
        Some(format!("total {:.2} < {:.2}", total, settings.min_quality_total))
    } else {
        None
    }
}

/// One near-duplicate pair found by `find_near_duplicate_clusters`, most
/// similar first.
#[derive(Debug, Clone, PartialEq)]
pub struct DuplicatePair {
    pub url_a: String,
    pub url_b: String,
    pub similarity: f32,
}

/// Scan the *already-indexed* corpus for near-duplicate pairs, using each
/// page's existing Qdrant embedding - a post-index maintenance action
/// (`GET /admin/corpus/duplicates`), distinct from `near_duplicate_reason`'s
/// at-crawl-time prevention gate: this is what catches duplicates that
/// slipped through before that gate was turned on, or after a threshold
/// change, or from a corpus that predates the feature entirely.
///
/// For each indexed page with a stored vector, asks Qdrant for its two
/// nearest neighbors (itself, always rank 1 at similarity 1.0, plus the
/// next-closest other point) and keeps the pair if that second point's
/// similarity clears `threshold`. One Qdrant query per indexed page - fine
/// for a manually-triggered admin action, but scales linearly with corpus
/// size, so this can take a while on a large one.
///
/// Symmetric pairs (A's nearest neighbor is B, and B's is A) are only
/// reported once. Returns `Vec::new()` if semantic search isn't configured
/// - there's nothing to scan without embeddings.
pub async fn find_near_duplicate_clusters(
    db: &crate::db::Store,
    semantic: Option<&SemanticServices>,
    threshold: f64,
) -> Result<Vec<DuplicatePair>, String> {
    let Some(semantic) = semantic else {
        return Ok(Vec::new());
    };
    let urls = db.indexed_urls().await?;
    let vectors = semantic.qdrant.get_vectors(&urls).await?;

    let mut seen_pairs: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut pairs = Vec::new();
    for (url, vector) in &vectors {
        let neighbors = match semantic.qdrant.search(vector.clone(), 2).await {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!("Duplicate scan: Qdrant search failed for {}: {}", url, e);
                continue;
            }
        };
        let Some((other_url, similarity)) = neighbors.into_iter().find(|(u, _)| u != url) else {
            continue;
        };
        if (similarity as f64) < threshold {
            continue;
        }
        let pair_key = if *url < other_url {
            (url.clone(), other_url.clone())
        } else {
            (other_url.clone(), url.clone())
        };
        if !seen_pairs.insert(pair_key.clone()) {
            continue;
        }
        pairs.push(DuplicatePair {
            url_a: pair_key.0,
            url_b: pair_key.1,
            similarity,
        });
    }

    pairs.sort_by(|a, b| b.similarity.partial_cmp(&a.similarity).unwrap_or(std::cmp::Ordering::Equal));
    Ok(pairs)
}

/// A dual-list match (a page found by *both* keyword and semantic search)
/// gets this much extra credit on top of the plain max of its two
/// normalized scores - two independent signals agreeing is worth
/// something, without requiring it (a single very strong signal, e.g. an
/// exact title match, should still be able to rank highly on its own).
const DUAL_LIST_BONUS: f64 = 0.1;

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

/// Flat `-1.0` when `DocumentAnalysis.is_paywalled` is `true`, `0.0`
/// otherwise (including `None`, for pages analyzed before this field
/// existed). A structured, always-cheap-to-check counterpart to the LLM's
/// freeform `meta.warnings` - see `is_paywalled`'s own doc comment for why
/// this stays a derived signal rather than something the LLM reports via
/// prose. Excluded from ranking by default (`Settings::ranking_weight_paywall`
/// is `0.0`) - same opt-in reasoning as `limitations_penalty`/
/// `warnings_penalty`.
pub(crate) fn paywall_penalty(analysis: &DocumentAnalysis) -> f64 {
    if analysis.is_paywalled == Some(true) {
        -1.0
    } else {
        0.0
    }
}

/// Flat `-0.3` when `DocumentAnalysis.citation_count` is exactly `Some(0)`,
/// `0.0` otherwise (including `None`) - deliberately narrow (zero citations
/// only, not "fewer than some number"): plenty of legitimate content
/// (opinion, personal essays, humor) cites nothing and isn't worse for it,
/// so this only fires on the one case that's unambiguous either way.
/// Excluded from ranking by default (`Settings::ranking_weight_low_citations`
/// is `0.0`).
pub(crate) fn low_citation_penalty(analysis: &DocumentAnalysis) -> f64 {
    if analysis.citation_count == Some(0) {
        -0.3
    } else {
        0.0
    }
}

/// The ranking-relevant quality signal for one document: a weighted sum of
/// `Quality`'s five dimensions plus `limitations_penalty`/`warnings_penalty`/
/// `paywall_penalty`/`low_citation_penalty`, using the per-dimension weights
/// in `settings` (see their doc comments on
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
        + settings.ranking_weight_paywall * paywall_penalty(analysis)
        + settings.ranking_weight_low_citations * low_citation_penalty(analysis)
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
/// (answer/evidence/solving) each range `0.0..1.0` natively; the penalty
/// dimensions (unanswered/unsupported/limitations/warnings/paywall) each
/// range `-1.0..0.0` natively, and `low_citations` ranges `-0.3..0.0`
/// (matching `low_citation_penalty`'s flat magnitude). Summing each
/// dimension's min/max contribution across all of them gives the true
/// achievable range regardless of sign. Returns a neutral `0.5` if that
/// range collapses to a point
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
        (settings.ranking_weight_paywall, -1.0, 0.0),
        (settings.ranking_weight_low_citations, -0.3, 0.0),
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

/// Rescale a raw score to `0.0..1.0` relative to `floor` (the minimum score
/// already required to be considered a candidate at all - see
/// `Settings.semantic_min_similarity`/`keyword_min_score`) and `best` (the
/// strongest score seen for this query, on this same list): `floor..best`
/// maps to `0.0..1.0`, and anything at or above `best` is `1.0`.
///
/// If `best <= floor` (every passing candidate tied at the floor, or a
/// single candidate) there's no useful spread to normalize against -
/// returns `1.0` rather than dividing by zero, since having cleared the
/// floor at all already means it's a real match, not a marginal one.
fn normalize_relative_to_floor(score: f64, floor: f64, best: f64) -> f64 {
    if best <= floor {
        return 1.0;
    }
    ((score - floor) / (best - floor)).clamp(0.0, 1.0)
}

/// Combine a keyword-side and/or semantic-side normalized relevance
/// (`0.0..1.0` each, see `normalize_relative_to_floor`) into one relevance
/// score per URL. A URL found by only one side keeps that side's score
/// unchanged - a single strong signal (e.g. an exact title match) can still
/// rank at the top on its own. A URL found by *both* sides takes the larger
/// of the two, plus `DUAL_LIST_BONUS` - two independent signals agreeing is
/// worth a little extra, without punishing a page that only one side could
/// find (e.g. a semantic-only paraphrase match with no shared keywords).
fn combine_relevance(keyword_norm: Option<f64>, semantic_norm: Option<f64>) -> f64 {
    match (keyword_norm, semantic_norm) {
        (Some(k), Some(s)) => k.max(s) * (1.0 + DUAL_LIST_BONUS),
        (Some(k), None) => k,
        (None, Some(s)) => s,
        (None, None) => 0.0,
    }
}

/// A "quality dominates the sort key" multiplier for `"quality_first"` -
/// large enough that any two distinct `quality_norm` values (which differ
/// by at least a few hundredths in practice, given `weighted_quality_norm`'s
/// continuous 0.0..1.0 range) produce a bigger swing than the entire
/// relevance range (`combine_relevance`'s own roughly `0.0..1.1`) ever
/// could - so relevance only breaks a tie between two pages of otherwise
/// equal quality, never overrides a real quality difference.
const QUALITY_FIRST_SCALE: f64 = 10.0;

/// Combine `relevance` (see `combine_relevance`, roughly `0.0..1.1`) and
/// `quality_norm` (`weighted_quality_norm`, `0.0..1.0`) into the single
/// number `hybrid_search` sorts by, per `settings.ranking_strategy` - see
/// that field's doc comment on `Settings` for what each mode means and why
/// you'd pick it. Only called when `settings.quality_ranking_enabled` is
/// true; the caller uses plain `relevance` unchanged otherwise.
fn combine_with_quality(relevance: f64, quality_norm: f64, settings: &crate::db::Settings) -> f64 {
    match settings.ranking_strategy.as_str() {
        "quality_first" => quality_norm * QUALITY_FIRST_SCALE + relevance,
        "fusion" => {
            let quality_share = settings.ranking_quality_influence.clamp(0.0, 1.0);
            let relevance_norm = relevance.min(1.0);
            relevance_norm * (1.0 - quality_share) + quality_norm * quality_share
        }
        // "relevance_first" (the default) and anything unrecognized: a
        // bounded multiplier - quality can move the score by at most
        // `ranking_quality_influence` as a fraction of relevance itself,
        // so it can reorder within a relevance tier but never let a
        // lower-relevance page beat a clearly more relevant one.
        _ => relevance * (1.0 + settings.ranking_quality_influence * quality_norm),
    }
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
/// Both sides are floored before anything else happens - `settings.
/// keyword_min_score` against MongoDB's `textScore`, `settings.
/// semantic_min_similarity` against Qdrant's cosine similarity - so a
/// candidate that only weakly overlaps the query on either side never
/// becomes a result at all, regardless of how it ranks relative to other
/// candidates. What clears the floor is then rescaled to `0.0..1.0`
/// relative to that floor and the strongest match this query actually
/// found (`normalize_relative_to_floor`), and combined via
/// `combine_relevance`: a page found by only one side keeps that side's
/// score, a page found by both takes the larger score plus a small bonus.
/// This replaces an earlier Reciprocal-Rank-Fusion scheme that discarded
/// match *strength* entirely and used only rank position - which flattened
/// every single-list result to a near-identical, tiny relevance number
/// (topping out around 0.016) regardless of whether it was an exact title
/// match or one incidental shared word, and had no way to say "nothing
/// here is actually relevant."
///
/// A bounded LLM-quality multiplier is applied on top of the combined
/// relevance (see `Settings.ranking_quality_influence`/`ranking_weight_*`) -
/// it can reorder among already-relevant results, but can never pull a
/// result up from below the floor or invert relevance order, so quality
/// alone can never make an irrelevant page outrank a relevant one.
///
/// `settings.search_mode`: `"keyword_only"` skips the semantic side
/// entirely (regardless of whether it's configured); `"semantic_only"`
/// skips the keyword side up front as a performance optimization, but
/// falls back to a keyword search if that leaves nothing above
/// `semantic_min_similarity` - whether because semantic search isn't
/// configured at all, or because it's configured but this particular query
/// has no close-enough match - so `"semantic_only"` never silently returns
/// zero results in either case. Anything else (including the default,
/// `"hybrid"`) uses both up front. `settings.quality_ranking_enabled`
/// controls whether the quality multiplier below is applied at all.
/// A search result alongside the score components that produced its rank -
/// kept separate from `StoredPage` since these are query-time, not a
/// property of the page itself. Callers that don't care about the
/// breakdown (e.g. the JSON API) just use `.page`.
#[derive(Debug, Clone)]
pub struct ScoredPage {
    pub page: StoredPage,
    /// Combined keyword/semantic relevance (see `combine_relevance`),
    /// before any quality multiplier. Roughly `0.0..1.1` - `1.0` is the
    /// strongest single-side match this query found, `1.1` a
    /// dual-list match at that same strength (see `DUAL_LIST_BONUS`).
    pub relevance_score: f64,
    /// `relevance_score` after `settings.quality_ranking_enabled`'s bounded
    /// quality multiplier - equal to `relevance_score` when that's off.
    /// This is what results are actually sorted by.
    pub final_score: f64,
    /// Raw Qdrant cosine similarity between the query and this page, if it
    /// came back from semantic search (already cleared
    /// `settings.semantic_min_similarity`, since anything below that was
    /// dropped before ranking ever saw it). `None` if this result only
    /// matched on keyword search, or semantic search isn't
    /// configured/enabled.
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
            db.search(query, candidate_limit as i64, settings.keyword_min_score).await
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
    // Already floored by `min_score` inside `Store::text_search` - a
    // substring-fallback result (see `Store::search`) has no `score` at
    // all, which is handled below, not here.
    let mut keyword_pages = keyword_result?;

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

    // `"semantic_only"` skips keyword search up front (see `use_keyword`
    // above) purely as a performance optimization when semantic search is
    // configured - but that previously meant a query with nothing above
    // `semantic_min_similarity` returned zero results outright, silently
    // contradicting the "never returns zero results" guarantee that
    // otherwise only covered the *unconfigured*-semantic case. Falling back
    // to keyword search here, once, closes that gap: `"semantic_only"` now
    // only truly returns nothing when neither side found anything at all,
    // same as every other search_mode.
    if !use_keyword && semantic_candidates.is_empty() {
        keyword_pages = db.search(query, candidate_limit as i64, settings.keyword_min_score).await?;
    }

    let semantic_similarity_by_url: std::collections::HashMap<String, f32> =
        semantic_candidates.iter().cloned().collect();

    // Keyword side: normalize each matched page's raw textScore relative to
    // the floor already applied and the strongest score this query's
    // keyword search actually found. A substring-fallback match (`score:
    // None` - see `Store::search`/`Store::substring_search`) matched the
    // *entire query* verbatim, a stronger signal than any partial `$text`
    // term overlap, so it's treated as a full-strength `1.0` directly
    // rather than compared against a scale it was never scored on.
    let top_keyword_score = keyword_pages
        .iter()
        .filter_map(|p| p.score)
        .fold(f64::MIN, f64::max);
    let keyword_norm_by_url: std::collections::HashMap<String, f64> = keyword_pages
        .iter()
        .map(|p| {
            let norm = match p.score {
                Some(score) => {
                    normalize_relative_to_floor(score, settings.keyword_min_score, top_keyword_score)
                }
                None => 1.0,
            };
            (p.url.clone(), norm)
        })
        .collect();

    // Semantic side: same idea, relative to `min_similarity` and this
    // query's own best cosine similarity.
    let top_similarity = semantic_candidates
        .iter()
        .map(|(_, s)| *s as f64)
        .fold(f64::MIN, f64::max);
    let semantic_norm_by_url: std::collections::HashMap<String, f64> = semantic_candidates
        .iter()
        .map(|(url, similarity)| {
            let norm =
                normalize_relative_to_floor(*similarity as f64, min_similarity as f64, top_similarity);
            (url.clone(), norm)
        })
        .collect();

    let all_urls: std::collections::HashSet<String> = keyword_norm_by_url
        .keys()
        .chain(semantic_norm_by_url.keys())
        .cloned()
        .collect();
    let relevance_by_url: std::collections::HashMap<String, f64> = all_urls
        .into_iter()
        .map(|url| {
            let relevance =
                combine_relevance(keyword_norm_by_url.get(&url).copied(), semantic_norm_by_url.get(&url).copied());
            (url, relevance)
        })
        .collect();

    // Pages already fetched via the keyword search are reused directly; any
    // URL that only came back from semantic search still needs its full
    // document loaded from Mongo.
    let mut pages_by_url: std::collections::HashMap<String, StoredPage> =
        keyword_pages.into_iter().map(|p| (p.url.clone(), p)).collect();
    let missing_urls: Vec<String> = relevance_by_url
        .keys()
        .filter(|url| !pages_by_url.contains_key(*url))
        .cloned()
        .collect();
    if !missing_urls.is_empty() {
        for page in db.find_by_urls(&missing_urls).await? {
            pages_by_url.insert(page.url.clone(), page);
        }
    }

    let mut ranked: Vec<ScoredPage> = relevance_by_url
        .into_iter()
        .filter_map(|(url, relevance_score)| {
            let page = pages_by_url.remove(&url)?;
            if !matches_search_focus(&page, settings) {
                return None;
            }
            let final_score = if settings.quality_ranking_enabled {
                let weighted = weighted_quality_score(&page.analysis, settings);
                let quality = weighted_quality_norm(weighted, settings);
                combine_with_quality(relevance_score, quality, settings)
            } else {
                relevance_score
            };
            let semantic_similarity = semantic_similarity_by_url.get(&url).copied();
            Some(ScoredPage {
                page,
                relevance_score,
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
mod ssrf_guard_tests {
    use super::*;

    // DNS resolution needs a live network/runtime resolver that isn't
    // available (or reliable) in a unit test sandbox - every case below
    // exercises the guard's synchronous, no-resolution-needed paths
    // (scheme rejection and literal-IP hosts) rather than the hostname
    // branch, which is only reachable by integration/live tests.

    #[tokio::test]
    async fn rejects_non_http_schemes() {
        let url = url::Url::parse("ftp://example.com/file.txt").unwrap();
        assert!(url_is_publicly_routable(&url).await.is_err());
    }

    #[tokio::test]
    async fn rejects_loopback_ip_literal() {
        let url = url::Url::parse("http://127.0.0.1/").unwrap();
        assert!(url_is_publicly_routable(&url).await.is_err());
    }

    #[tokio::test]
    async fn rejects_private_ip_literal() {
        let url = url::Url::parse("http://10.0.0.5/").unwrap();
        assert!(url_is_publicly_routable(&url).await.is_err());
    }

    #[tokio::test]
    async fn rejects_cloud_metadata_ip_literal() {
        // 169.254.169.254 - the AWS/Railway-style instance metadata
        // endpoint, the single most consequential SSRF target this guard
        // exists to block.
        let url = url::Url::parse("http://169.254.169.254/latest/meta-data/").unwrap();
        assert!(url_is_publicly_routable(&url).await.is_err());
    }

    #[tokio::test]
    async fn rejects_ipv6_loopback_literal() {
        let url = url::Url::parse("http://[::1]/").unwrap();
        assert!(url_is_publicly_routable(&url).await.is_err());
    }

    #[test]
    fn a_normal_public_url_parses_with_an_http_scheme_and_host() {
        // Confirms the happy path parses the way `url_is_publicly_routable`
        // expects (scheme + host present) - the resolution step itself
        // needs live DNS, so it isn't exercised here.
        let url = url::Url::parse("https://example.com/article").unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("example.com"));
    }

    #[test]
    fn ip_is_non_global_accepts_ordinary_public_addresses() {
        assert!(!ip_is_non_global("8.8.8.8".parse().unwrap()));
        assert!(!ip_is_non_global("93.184.216.34".parse().unwrap()));
    }

    #[test]
    fn ip_is_non_global_flags_cgnat_range() {
        assert!(ip_is_non_global("100.64.0.1".parse().unwrap()));
        // Just outside the /10 on either side should NOT be flagged by the
        // CGNAT check specifically (100.63.x.x is ordinary space,
        // 100.128.x.x likewise) - guards against an overly broad mask.
        assert!(!ip_is_non_global("100.63.255.255".parse().unwrap()));
        assert!(!ip_is_non_global("100.128.0.1".parse().unwrap()));
    }

    #[test]
    fn ip_is_non_global_flags_ipv4_mapped_metadata_address() {
        let ip: std::net::IpAddr = "::ffff:169.254.169.254".parse().unwrap();
        assert!(ip_is_non_global(ip));
    }

    #[test]
    fn ip_is_non_global_flags_ipv6_unique_local_and_link_local() {
        assert!(ip_is_non_global("fc00::1".parse().unwrap()));
        assert!(ip_is_non_global("fe80::1".parse().unwrap()));
        // A real public IPv6 address (Google DNS) should not be flagged.
        assert!(!ip_is_non_global("2001:4860:4860::8888".parse().unwrap()));
    }
}

#[cfg(test)]
mod fetch_error_tests {
    use super::*;

    #[test]
    fn rate_limited_displays_as_http_429() {
        assert_eq!(FetchError::RateLimited.to_string(), "HTTP 429: rate limited");
    }

    #[test]
    fn other_displays_its_message_verbatim() {
        assert_eq!(FetchError::Other("boom".to_string()).to_string(), "boom");
    }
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
            word_count: None,
            reasoning_model: None,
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
    fn paywall_penalty_is_flat_minus_one_when_paywalled() {
        use crate::models::DocumentAnalysis;
        assert_eq!(paywall_penalty(&DocumentAnalysis::default()), 0.0);
        let not_paywalled = DocumentAnalysis {
            is_paywalled: Some(false),
            ..Default::default()
        };
        assert_eq!(paywall_penalty(&not_paywalled), 0.0);
        let paywalled = DocumentAnalysis {
            is_paywalled: Some(true),
            ..Default::default()
        };
        assert_eq!(paywall_penalty(&paywalled), -1.0);
    }

    #[test]
    fn low_citation_penalty_only_fires_on_exactly_zero_citations() {
        use crate::models::DocumentAnalysis;
        assert_eq!(low_citation_penalty(&DocumentAnalysis::default()), 0.0);
        let some_citations = DocumentAnalysis {
            citation_count: Some(3),
            ..Default::default()
        };
        assert_eq!(low_citation_penalty(&some_citations), 0.0);
        let zero_citations = DocumentAnalysis {
            citation_count: Some(0),
            ..Default::default()
        };
        assert_eq!(low_citation_penalty(&zero_citations), -0.3);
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
    fn normalize_relative_to_floor_maps_floor_to_zero_and_best_to_one() {
        assert_eq!(normalize_relative_to_floor(1.0, 1.0, 3.0), 0.0);
        assert_eq!(normalize_relative_to_floor(3.0, 1.0, 3.0), 1.0);
        assert!((normalize_relative_to_floor(2.0, 1.0, 3.0) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn normalize_relative_to_floor_clamps_and_avoids_division_by_zero() {
        // best <= floor (a single candidate, or every candidate tied at the
        // floor) - no useful spread, so anything that cleared the floor at
        // all counts as a full-strength match.
        assert_eq!(normalize_relative_to_floor(1.0, 1.0, 1.0), 1.0);
        // A score above `best` (shouldn't happen, `best` is the max by
        // construction, but defensively clamped) still tops out at 1.0.
        assert_eq!(normalize_relative_to_floor(5.0, 1.0, 3.0), 1.0);
    }

    #[test]
    fn combine_relevance_keeps_a_single_sided_strong_match_high() {
        // An exact keyword-only match (normalized to 1.0, the strongest
        // this query found) isn't diluted just because semantic search
        // found nothing for it - this is what fixes "an exact title match
        // still shows a tiny, near-constant relevance score."
        assert_eq!(combine_relevance(Some(1.0), None), 1.0);
        assert_eq!(combine_relevance(None, Some(1.0)), 1.0);
    }

    #[test]
    fn combine_relevance_rewards_agreement_between_both_sides() {
        let dual = combine_relevance(Some(1.0), Some(1.0));
        let single = combine_relevance(Some(1.0), None);
        assert!(dual > single);
    }

    #[test]
    fn combine_relevance_is_zero_when_neither_side_matched() {
        assert_eq!(combine_relevance(None, None), 0.0);
    }

    #[test]
    fn relevance_first_never_lets_quality_beat_a_much_more_relevant_page() {
        let settings = crate::db::Settings {
            ranking_strategy: "relevance_first".to_string(),
            ranking_quality_influence: 0.5,
            ..Default::default()
        };
        // A highly relevant but zero-quality page...
        let high_relevance_low_quality = combine_with_quality(1.0, 0.0, &settings);
        // ...still beats a barely-relevant, maximum-quality page, since the
        // multiplier is capped at 1.0 + influence (1.5x here).
        let low_relevance_high_quality = combine_with_quality(0.1, 1.0, &settings);
        assert!(high_relevance_low_quality > low_relevance_high_quality);
    }

    #[test]
    fn quality_first_lets_a_higher_quality_page_beat_a_more_relevant_one() {
        let settings = crate::db::Settings {
            ranking_strategy: "quality_first".to_string(),
            ..Default::default()
        };
        let more_relevant_lower_quality = combine_with_quality(1.0, 0.3, &settings);
        let less_relevant_higher_quality = combine_with_quality(0.5, 0.9, &settings);
        assert!(less_relevant_higher_quality > more_relevant_lower_quality);
    }

    #[test]
    fn quality_first_breaks_ties_on_relevance_when_quality_is_equal() {
        let settings = crate::db::Settings {
            ranking_strategy: "quality_first".to_string(),
            ..Default::default()
        };
        let a = combine_with_quality(0.8, 0.5, &settings);
        let b = combine_with_quality(0.3, 0.5, &settings);
        assert!(a > b);
    }

    #[test]
    fn fusion_blends_relevance_and_quality_by_the_configured_share() {
        let settings = crate::db::Settings {
            ranking_strategy: "fusion".to_string(),
            ranking_quality_influence: 0.5,
            ..Default::default()
        };
        // Equal weight: a page with relevance 1.0/quality 0.0 and a page
        // with relevance 0.0/quality 1.0 should score identically.
        let a = combine_with_quality(1.0, 0.0, &settings);
        let b = combine_with_quality(0.0, 1.0, &settings);
        assert!((a - b).abs() < 1e-9);
        assert!((a - 0.5).abs() < 1e-9);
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

    #[tokio::test]
    async fn near_duplicate_reason_is_none_when_detection_is_off() {
        let mut p = page("https://a.com", 1.0);
        p.analysis.is_aggregator = Some(true);
        let settings = crate::db::Settings {
            near_duplicate_detection: "off".to_string(),
            ..Default::default()
        };
        assert_eq!(near_duplicate_reason(None, None, &p, &settings).await, None);
    }

    #[tokio::test]
    async fn near_duplicate_reason_flags_an_llm_judged_aggregator_page() {
        let mut p = page("https://a.com", 1.0);
        p.analysis.is_aggregator = Some(true);
        let settings = crate::db::Settings {
            near_duplicate_detection: "llm".to_string(),
            ..Default::default()
        };
        assert!(near_duplicate_reason(None, None, &p, &settings).await.is_some());
    }

    #[tokio::test]
    async fn near_duplicate_reason_is_none_when_llm_did_not_flag_it() {
        let mut p = page("https://a.com", 1.0);
        p.analysis.is_aggregator = Some(false);
        let settings = crate::db::Settings {
            near_duplicate_detection: "llm".to_string(),
            ..Default::default()
        };
        assert_eq!(near_duplicate_reason(None, None, &p, &settings).await, None);

        // Also None when the field was never populated at all (analyzed
        // before this feature existed, or detection wasn't "llm"/"both" at
        // analysis time) - `Some(true)` is required, not just non-`Some(false)`.
        let mut p2 = page("https://b.com", 1.0);
        p2.analysis.is_aggregator = None;
        assert_eq!(near_duplicate_reason(None, None, &p2, &settings).await, None);
    }

    #[tokio::test]
    async fn near_duplicate_reason_ignores_a_page_not_headed_for_indexed() {
        let mut p = page("https://a.com", 1.0);
        p.status = crate::db::STATUS_LINK_ONLY.to_string();
        p.analysis.is_aggregator = Some(true);
        let settings = crate::db::Settings {
            near_duplicate_detection: "both".to_string(),
            ..Default::default()
        };
        assert_eq!(near_duplicate_reason(None, None, &p, &settings).await, None);
    }

    #[tokio::test]
    async fn near_duplicate_reason_embeddings_mode_is_a_noop_without_semantic_search() {
        let p = page("https://a.com", 1.0);
        let settings = crate::db::Settings {
            near_duplicate_detection: "embeddings".to_string(),
            ..Default::default()
        };
        assert_eq!(near_duplicate_reason(None, None, &p, &settings).await, None);
    }

    #[test]
    fn quality_floor_reason_is_none_when_disabled() {
        let p = page("https://a.com", 0.1); // total 0.1, would fail any real floor
        let settings = crate::db::Settings {
            min_quality_total_enabled: false,
            min_quality_total: 0.5,
            ..Default::default()
        };
        assert_eq!(quality_floor_reason(&p, &settings), None);
    }

    #[test]
    fn quality_floor_reason_downgrades_a_page_below_the_floor() {
        let p = page("https://a.com", 0.2); // total = 0.2 (only answer_quality set)
        let settings = crate::db::Settings {
            min_quality_total_enabled: true,
            min_quality_total: 0.5,
            ..Default::default()
        };
        assert!(quality_floor_reason(&p, &settings).is_some());
    }

    #[test]
    fn quality_floor_reason_is_none_when_at_or_above_the_floor() {
        let p = page("https://a.com", 0.5);
        let settings = crate::db::Settings {
            min_quality_total_enabled: true,
            min_quality_total: 0.5,
            ..Default::default()
        };
        // Exactly at the floor should NOT be downgraded - only strictly
        // below it (`total < min_quality_total`, not `<=`).
        assert_eq!(quality_floor_reason(&p, &settings), None);

        let p_above = page("https://a.com", 0.9);
        assert_eq!(quality_floor_reason(&p_above, &settings), None);
    }

    #[test]
    fn quality_floor_reason_ignores_a_page_not_headed_for_indexed() {
        let mut p = page("https://a.com", 0.0);
        p.status = crate::db::STATUS_LINK_ONLY.to_string();
        let settings = crate::db::Settings {
            min_quality_total_enabled: true,
            min_quality_total: 0.5,
            ..Default::default()
        };
        assert_eq!(quality_floor_reason(&p, &settings), None);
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

    #[test]
    fn adaptive_allowance_is_nominal_only_below_the_minimum_indexed_pages() {
        assert_eq!(adaptive_allowance(5000, 4900.0, ADAPTIVE_MIN_INDEXED_PAGES - 1), 5000);
    }

    #[test]
    fn adaptive_allowance_adds_the_pool_once_the_minimum_is_met() {
        assert_eq!(adaptive_allowance(5000, 4900.0, ADAPTIVE_MIN_INDEXED_PAGES), 9900);
    }

    #[test]
    fn adaptive_allowance_ignores_a_negative_pool() {
        assert_eq!(adaptive_allowance(5000, -100.0, ADAPTIVE_MIN_INDEXED_PAGES), 5000);
    }

    #[test]
    fn update_adaptive_pool_grows_when_a_page_uses_less_than_nominal() {
        // The user's own example: a 100-word page against a 5000-word
        // nominal allowance leaves 4900 words of surplus for later pages.
        assert_eq!(update_adaptive_pool(0.0, 5000, 100), 4900.0);
    }

    #[test]
    fn update_adaptive_pool_shrinks_when_a_page_uses_more_than_nominal() {
        assert_eq!(update_adaptive_pool(4900.0, 5000, 9900), 0.0);
    }

    #[test]
    fn update_adaptive_pool_never_goes_negative() {
        assert_eq!(update_adaptive_pool(100.0, 5000, 5050), 50.0);
        assert_eq!(update_adaptive_pool(100.0, 5000, 5200), 0.0);
    }

    #[test]
    fn update_adaptive_pool_is_capped_at_the_ceiling_multiple() {
        let ceiling = 5000.0 * ADAPTIVE_POOL_CEILING_MULTIPLE;
        // Already near the ceiling - a further zero-word page's surplus
        // pushes past it and should be clamped, not allowed to keep growing.
        let pool = update_adaptive_pool(ceiling - 1000.0, 5000, 0);
        assert_eq!(pool, ceiling);
        // Another zero-word page shouldn't push it any higher.
        assert_eq!(update_adaptive_pool(pool, 5000, 0), pool);
    }
}
