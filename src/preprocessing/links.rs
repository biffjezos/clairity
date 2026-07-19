//! Extraction of internal/external links from raw HTML, done before
//! readability strips markup away for the analysis text.

use scraper::{Html, Selector};
use std::collections::HashSet;
use url::Url;

/// Links discovered on a page, classified relative to the page's own host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkSet {
    pub internal: Vec<String>,
    pub external: Vec<String>,
}

/// URL path prefixes that are never real content, regardless of host -
/// reserved namespaces injected by hosting/CDN infrastructure rather than
/// the site itself. `/cdn-cgi/` is Cloudflare's reserved path on every
/// proxied site (bot challenges, email obfuscation, analytics beacons,
/// etc.) - links to it can end up in a page's raw HTML without ever being
/// something a visitor would click, and crawling it wastes an LLM call on
/// non-content (or worse, repeatedly hits Cloudflare's own infrastructure).
const EXCLUDED_PATH_PREFIXES: &[&str] = &["/cdn-cgi/"];

/// File extensions that are never a real HTML page this pipeline can
/// analyze - readability/LLM analysis expects article text, and feeding a
/// PDF, image, or other binary resource through it either fails outright
/// or (worse, for a PDF, whose internal stream bytes often decode to
/// superficially plausible ASCII) produces enough garbage "text" to clear
/// MIN_CONTENT_WORDS and burn a real, billed LLM call analyzing binary
/// noise instead of content. Applies to sitemap-discovered URLs and
/// admin-submitted seeds too, not just scraped page links - see
/// `CrawlQueue::seed`/`force_seed`. This is only the *default* list now -
/// see `Settings.non_html_extensions`, which starts out as exactly this set
/// but is admin-editable at runtime (e.g. to allow PDFs back in, if a real
/// PDF-extraction feature is ever built, without a code change/redeploy).
pub const DEFAULT_NON_HTML_EXTENSIONS: &[&str] = &[
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv", "zip", "rar", "7z", "tar", "gz",
    "jpg", "jpeg", "png", "gif", "webp", "svg", "bmp", "ico", "tiff", "mp3", "mp4", "wav", "avi",
    "mov", "webm", "ogg", "css", "js", "json", "xml", "rss", "woff", "woff2", "ttf", "eot", "exe",
    "dmg", "apk",
];

/// Whether `url_or_path` ends in a file extension from `extensions` (see
/// `Settings.non_html_extensions`, `DEFAULT_NON_HTML_EXTENSIONS`) - works on
/// either a full URL string or a bare `Url::path()`, since it strips any
/// query string/fragment first and only looks at the last path segment.
/// Extensionless paths (the overwhelming majority of real pages) and
/// unrecognized extensions both pass through - this only rejects
/// confidently-non-HTML resources, the same "default allow when unsure"
/// stance as the rest of the crawler (robots.txt, exclusions, etc.).
pub fn has_non_html_extension(url_or_path: &str, extensions: &[String]) -> bool {
    let without_fragment = url_or_path.split('#').next().unwrap_or(url_or_path);
    let without_query = without_fragment.split('?').next().unwrap_or(without_fragment);
    let last_segment = without_query.rsplit('/').next().unwrap_or(without_query);
    match last_segment.rsplit_once('.') {
        Some((_, ext)) => {
            let ext = ext.to_lowercase();
            extensions.iter().any(|e| e == &ext)
        }
        None => false,
    }
}

/// Query parameter names that are pure tracking/analytics noise, carrying no
/// information about the page's identity - stripping them means the same
/// page shared with different campaign tags normalizes to one index entry
/// instead of a duplicate.
const TRACKING_QUERY_EXACT: &[&str] = &[
    "fbclid", "gclid", "gclsrc", "dclid", "msclkid", "mc_cid", "mc_eid", "igshid", "_ga", "_gl",
    "ref_src", "vero_id", "yclid", "si", "feature",
];

fn is_tracking_param(key: &str) -> bool {
    let key_lower = key.to_lowercase();
    key_lower.starts_with("utm_") || TRACKING_QUERY_EXACT.contains(&key_lower.as_str())
}

/// Canonicalize a URL for use as an identity key, so cosmetic or
/// tracking-only differences between two links to the same page don't
/// produce duplicate index entries:
/// - lowercases the host (`Example.com` and `example.com` are one host)
/// - strips a leading `www.` (`www.example.com` and `example.com` are
///   treated as the same site - true for the overwhelming majority of real
///   sites, where `www.` is just an alias for the bare domain rather than a
///   materially different origin. Without this, a site reachable at both
///   forms gets crawled as two separate "domains": every page fetched
///   twice under two different canonical URLs, sitemap.xml fetched twice,
///   and `max_concurrent_domains`'s distinct-domain accounting doubled up
///   for no reason - all of which was seen in production before this
///   existed)
/// - strips a default port (`:80` on http, `:443` on https)
/// - collapses duplicate slashes in the path and strips a trailing slash
///   (except for the root path `/`) - `/post/` and `/post//` are the same
///   resource on almost every server
/// - drops tracking-only query params (utm_*, fbclid, gclid, ...) and sorts
///   what's left, so `?utm_source=x` or reordered params don't fork the key
pub fn normalize_url(url: &Url) -> Url {
    let mut normalized = url.clone();

    if let Some(host) = url.host_str() {
        let mut canonical_host = host.to_lowercase();
        if let Some(bare) = canonical_host.strip_prefix("www.") {
            canonical_host = bare.to_string();
        }
        if canonical_host != host {
            let _ = normalized.set_host(Some(&canonical_host));
        }
    }

    let default_port = match url.scheme() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    if url.port() == default_port {
        let _ = normalized.set_port(None);
    }

    let mut collapsed = String::with_capacity(url.path().len());
    let mut prev_was_slash = false;
    for c in url.path().chars() {
        if c == '/' {
            if !prev_was_slash {
                collapsed.push(c);
            }
            prev_was_slash = true;
        } else {
            collapsed.push(c);
            prev_was_slash = false;
        }
    }
    if collapsed.len() > 1 && collapsed.ends_with('/') {
        collapsed.pop();
    }
    normalized.set_path(&collapsed);

    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_tracking_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    pairs.sort();

    if pairs.is_empty() {
        normalized.set_query(None);
    } else {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs.iter())
            .finish();
        normalized.set_query(Some(&query));
    }

    normalized
}

/// Extract all `<a href>` links from raw HTML, resolved against `base` and
/// classified as internal (same host as `base`) or external.
///
/// Non-http(s) schemes (mailto:, tel:, javascript:) are dropped, links
/// matching `EXCLUDED_PATH_PREFIXES` are dropped, links with a file
/// extension in `non_html_extensions` (PDFs, images, etc. - see
/// `has_non_html_extension`, `Settings.non_html_extensions`) are dropped,
/// fragments are stripped so `#section` anchors don't look like distinct
/// crawl targets, and URLs are normalized (see `normalize_url`) so cosmetic
/// differences like a duplicate trailing slash don't produce duplicate
/// crawl targets.
pub fn extract_links(html: &str, base: &Url, non_html_extensions: &[String]) -> LinkSet {
    let document = Html::parse_document(html);
    let selector = match Selector::parse("a[href]") {
        Ok(s) => s,
        Err(_) => return LinkSet::default(),
    };

    let mut internal = Vec::new();
    let mut external = Vec::new();
    let mut seen = HashSet::new();

    for element in document.select(&selector) {
        let Some(href) = element.value().attr("href") else {
            continue;
        };

        let Ok(mut resolved) = base.join(href) else {
            continue;
        };

        if resolved.scheme() != "http" && resolved.scheme() != "https" {
            continue;
        }

        if EXCLUDED_PATH_PREFIXES
            .iter()
            .any(|prefix| resolved.path().starts_with(prefix))
        {
            continue;
        }

        if has_non_html_extension(resolved.path(), non_html_extensions) {
            continue;
        }

        resolved.set_fragment(None);
        let resolved = normalize_url(&resolved);

        let url_string = resolved.to_string();
        if !seen.insert(url_string.clone()) {
            continue;
        }

        if resolved.host_str() == base.host_str() {
            internal.push(url_string);
        } else {
            external.push(url_string);
        }
    }

    LinkSet { internal, external }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://example.com/articles/one").unwrap()
    }

    fn default_extensions() -> Vec<String> {
        DEFAULT_NON_HTML_EXTENSIONS.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn normalize_url_collapses_duplicate_trailing_slashes() {
        let url = Url::parse("https://example.com/blog/post//").unwrap();
        assert_eq!(normalize_url(&url).as_str(), "https://example.com/blog/post");
    }

    #[test]
    fn normalize_url_strips_single_trailing_slash() {
        let url = Url::parse("https://example.com/blog/post/").unwrap();
        assert_eq!(normalize_url(&url).as_str(), "https://example.com/blog/post");
    }

    #[test]
    fn normalize_url_preserves_root_path() {
        let url = Url::parse("https://example.com/").unwrap();
        assert_eq!(normalize_url(&url).as_str(), "https://example.com/");
    }

    #[test]
    fn normalize_url_collapses_internal_duplicate_slashes() {
        let url = Url::parse("https://example.com/blog//post").unwrap();
        assert_eq!(normalize_url(&url).as_str(), "https://example.com/blog/post");
    }

    #[test]
    fn normalize_url_lowercases_host() {
        let url = Url::parse("https://Example.COM/Post").unwrap();
        assert_eq!(normalize_url(&url).as_str(), "https://example.com/Post");
    }

    #[test]
    fn normalize_url_strips_leading_www() {
        let url = Url::parse("https://www.example.com/post").unwrap();
        assert_eq!(normalize_url(&url).as_str(), "https://example.com/post");
    }

    #[test]
    fn normalize_url_treats_www_and_bare_domain_as_identical() {
        let www = Url::parse("https://www.example.com/post").unwrap();
        let bare = Url::parse("https://example.com/post").unwrap();
        assert_eq!(normalize_url(&www), normalize_url(&bare));
    }

    #[test]
    fn normalize_url_does_not_strip_a_non_www_subdomain() {
        let url = Url::parse("https://www2.example.com/post").unwrap();
        assert_eq!(normalize_url(&url).as_str(), "https://www2.example.com/post");
    }

    #[test]
    fn normalize_url_strips_default_ports() {
        let http = Url::parse("http://example.com:80/post").unwrap();
        assert_eq!(normalize_url(&http).as_str(), "http://example.com/post");

        let https = Url::parse("https://example.com:443/post").unwrap();
        assert_eq!(normalize_url(&https).as_str(), "https://example.com/post");
    }

    #[test]
    fn normalize_url_keeps_non_default_ports() {
        let url = Url::parse("http://example.com:8080/post").unwrap();
        assert_eq!(normalize_url(&url).as_str(), "http://example.com:8080/post");
    }

    #[test]
    fn normalize_url_strips_tracking_query_params() {
        let url =
            Url::parse("https://example.com/post?utm_source=x&utm_medium=y&fbclid=abc").unwrap();
        assert_eq!(normalize_url(&url).as_str(), "https://example.com/post");
    }

    #[test]
    fn normalize_url_sorts_remaining_query_params() {
        let a = Url::parse("https://example.com/post?b=2&a=1").unwrap();
        let b = Url::parse("https://example.com/post?a=1&b=2").unwrap();
        assert_eq!(normalize_url(&a), normalize_url(&b));
        assert_eq!(normalize_url(&a).as_str(), "https://example.com/post?a=1&b=2");
    }

    #[test]
    fn normalize_url_keeps_meaningful_query_params_alongside_tracking() {
        let url = Url::parse("https://example.com/post?id=42&utm_source=x").unwrap();
        assert_eq!(normalize_url(&url).as_str(), "https://example.com/post?id=42");
    }

    #[test]
    fn extract_links_dedupes_cosmetically_different_urls() {
        let html = r#"
            <a href="/post/">A</a>
            <a href="/post//">Same page, malformed link</a>
        "#;

        let links = extract_links(html, &base(), &default_extensions());
        assert_eq!(links.internal.len(), 1);
        assert_eq!(links.internal[0], "https://example.com/post");
    }

    #[test]
    fn classifies_internal_and_external_links() {
        let html = r#"
            <a href="/articles/two">Internal relative</a>
            <a href="https://example.com/about">Internal absolute</a>
            <a href="https://other.com/page">External</a>
        "#;

        let links = extract_links(html, &base(), &default_extensions());
        assert_eq!(links.internal.len(), 2);
        assert_eq!(links.external.len(), 1);
        assert!(links.internal.contains(&"https://example.com/articles/two".to_string()));
        assert!(links.external.contains(&"https://other.com/page".to_string()));
    }

    #[test]
    fn classifies_a_www_link_as_internal_to_a_bare_domain_base() {
        // A link to the www. form of the same site a bare-domain page was
        // fetched from should be internal, not external - both normalize
        // to the same host, so they're the same domain.
        let html = r#"<a href="https://www.example.com/about">Same site, www form</a>"#;

        let links = extract_links(html, &base(), &default_extensions());
        assert_eq!(links.internal, vec!["https://example.com/about".to_string()]);
        assert!(links.external.is_empty());
    }

    #[test]
    fn drops_non_http_schemes() {
        let html = r#"
            <a href="mailto:test@example.com">Email</a>
            <a href="javascript:void(0)">JS</a>
            <a href="tel:+1234567890">Phone</a>
        "#;

        let links = extract_links(html, &base(), &default_extensions());
        assert!(links.internal.is_empty());
        assert!(links.external.is_empty());
    }

    #[test]
    fn drops_cdn_cgi_paths() {
        let html = r#"
            <a href="/cdn-cgi/content?id=abc123">Cloudflare-injected junk</a>
            <a href="https://example.com/cdn-cgi/l/email-protection">Email protection</a>
            <a href="/real-article">Real content</a>
        "#;

        let links = extract_links(html, &base(), &default_extensions());
        assert_eq!(links.internal.len(), 1);
        assert_eq!(links.internal[0], "https://example.com/real-article");
    }

    #[test]
    fn drops_links_with_non_html_extensions() {
        let html = r#"
            <a href="/paper.pdf">Read the paper</a>
            <a href="/photo.JPG">A photo</a>
            <a href="/real-article">Real content</a>
        "#;

        let links = extract_links(html, &base(), &default_extensions());
        assert_eq!(links.internal.len(), 1);
        assert_eq!(links.internal[0], "https://example.com/real-article");
    }

    #[test]
    fn has_non_html_extension_matches_case_insensitively_and_ignores_query_and_fragment() {
        assert!(has_non_html_extension("https://example.com/paper.pdf", &default_extensions()));
        assert!(has_non_html_extension("https://example.com/paper.PDF", &default_extensions()));
        assert!(has_non_html_extension("https://example.com/paper.pdf?ref=abc", &default_extensions()));
        assert!(has_non_html_extension("https://example.com/paper.pdf#section-1", &default_extensions()));
    }

    #[test]
    fn has_non_html_extension_allows_extensionless_and_html_paths() {
        assert!(!has_non_html_extension("https://example.com/articles/one", &default_extensions()));
        assert!(!has_non_html_extension("https://example.com/v1.2/page", &default_extensions()));
        assert!(!has_non_html_extension("https://example.com/index.html", &default_extensions()));
    }

    #[test]
    fn strips_fragments_and_dedupes() {
        let html = r#"
            <a href="/page#section-a">A</a>
            <a href="/page#section-b">B</a>
            <a href="/page">C</a>
        "#;

        let links = extract_links(html, &base(), &default_extensions());
        assert_eq!(links.internal.len(), 1);
        assert_eq!(links.internal[0], "https://example.com/page");
    }
}
