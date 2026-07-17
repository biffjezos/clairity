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

/// Extract all `<a href>` links from raw HTML, resolved against `base` and
/// classified as internal (same host as `base`) or external.
///
/// Non-http(s) schemes (mailto:, tel:, javascript:) are dropped, links
/// matching `EXCLUDED_PATH_PREFIXES` are dropped, and fragments are
/// stripped so `#section` anchors don't look like distinct crawl targets.
pub fn extract_links(html: &str, base: &Url) -> LinkSet {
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

        resolved.set_fragment(None);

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

    #[test]
    fn classifies_internal_and_external_links() {
        let html = r#"
            <a href="/articles/two">Internal relative</a>
            <a href="https://example.com/about">Internal absolute</a>
            <a href="https://other.com/page">External</a>
        "#;

        let links = extract_links(html, &base());
        assert_eq!(links.internal.len(), 2);
        assert_eq!(links.external.len(), 1);
        assert!(links.internal.contains(&"https://example.com/articles/two".to_string()));
        assert!(links.external.contains(&"https://other.com/page".to_string()));
    }

    #[test]
    fn drops_non_http_schemes() {
        let html = r#"
            <a href="mailto:test@example.com">Email</a>
            <a href="javascript:void(0)">JS</a>
            <a href="tel:+1234567890">Phone</a>
        "#;

        let links = extract_links(html, &base());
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

        let links = extract_links(html, &base());
        assert_eq!(links.internal.len(), 1);
        assert_eq!(links.internal[0], "https://example.com/real-article");
    }

    #[test]
    fn strips_fragments_and_dedupes() {
        let html = r#"
            <a href="/page#section-a">A</a>
            <a href="/page#section-b">B</a>
            <a href="/page">C</a>
        "#;

        let links = extract_links(html, &base());
        assert_eq!(links.internal.len(), 1);
        assert_eq!(links.internal[0], "https://example.com/page");
    }
}
