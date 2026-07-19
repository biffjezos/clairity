//! Minimal sitemap.xml fetching, parsing, and per-domain caching.
//!
//! Supports the common subset: a plain `<urlset>` of `<url><loc>` entries,
//! and one level of `<sitemapindex>` of `<sitemap><loc>` entries pointing at
//! further (assumed leaf) sitemaps - real-world sitemap indexes (e.g.
//! WordPress's `sitemap_index.xml`) are almost always exactly two levels
//! deep. No XML crate dependency: `<loc>` extraction is a narrow enough
//! format that a small tag scan is enough, matching `robots.rs`'s own
//! "just parse the subset we need" approach.

use std::collections::HashMap;
use std::sync::Mutex;

/// Hard cap on URLs pulled from a single domain's sitemap(s) - protects
/// memory/queue size the same way `crawler::MAX_QUEUE_SIZE` does, since a
/// pathological sitemap (or an index fanning out to many children)
/// shouldn't be able to flood the queue.
const MAX_SITEMAP_URLS: usize = 5_000;

/// Hard cap on child sitemaps followed from one `<sitemapindex>`.
const MAX_CHILD_SITEMAPS: usize = 50;

/// Extract every `<loc>...</loc>` value from an XML body - shared by both
/// `<urlset>` (page URLs) and `<sitemapindex>` (child sitemap URLs), since
/// syntactically a `<loc>` means the same thing in either.
fn extract_locs(body: &str) -> Vec<String> {
    let mut locs = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("<loc>") {
        let after = &rest[start + 5..];
        let Some(end) = after.find("</loc>") else { break };
        let loc = after[..end].trim();
        if !loc.is_empty() {
            locs.push(unescape_xml(loc));
        }
        rest = &after[end + 6..];
    }
    locs
}

fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// Per-domain sitemap cache. Fetches and parses a domain's `/sitemap.xml`
/// on first use, then reuses the resolved URL list for the lifetime of the
/// process - same not-persisted-across-restarts tradeoff as `RobotsCache`
/// and the crawl queue itself.
pub struct SitemapCache {
    client: reqwest::Client,
    user_agent: String,
    cache: Mutex<HashMap<String, Vec<String>>>,
}

impl SitemapCache {
    pub fn new(user_agent: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            user_agent: user_agent.into(),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Resolve `url`'s domain's sitemap URLs, but only the first time this
    /// domain is seen - returns `None` on every later call for the same
    /// domain (nothing new to do), `Some(urls)` (possibly empty, if no
    /// sitemap exists or it couldn't be fetched/parsed) exactly once.
    pub async fn discover(&self, url: &str) -> Option<Vec<String>> {
        let parsed = url::Url::parse(url).ok()?;
        // Normalized (not just parsed) so `www.example.com` and
        // `example.com` share one cache entry/one sitemap fetch, same as
        // everywhere else host identity matters - see `normalize_url`'s own
        // doc comment for why this isn't optional.
        let normalized = crate::preprocessing::links::normalize_url(&parsed);
        let host = normalized.host_str()?;
        let origin = format!("{}://{}", normalized.scheme(), host);

        {
            let mut cache = self.cache.lock().unwrap();
            if cache.contains_key(&origin) {
                return None;
            }
            // Reserve this origin immediately, before the network round-trip
            // below - otherwise several concurrent same-domain crawls (see
            // `CrawlQueue::dequeue_batch_distinct_domains`'s same-domain
            // fill) can all pass the check above while the first fetch is
            // still in flight, and each redundantly fetch sitemap.xml for a
            // domain that's only supposed to ever be checked once.
            cache.insert(origin.clone(), Vec::new());
        }

        let urls = self.fetch_and_parse(&origin).await;
        self.cache.lock().unwrap().insert(origin, urls.clone());
        Some(urls)
    }

    async fn fetch_and_parse(&self, origin: &str) -> Vec<String> {
        let mut urls = Vec::new();
        let Some(body) = self.fetch_text(&format!("{}/sitemap.xml", origin)).await else {
            return urls;
        };

        if body.contains("<sitemapindex") {
            for child in extract_locs(&body).into_iter().take(MAX_CHILD_SITEMAPS) {
                if urls.len() >= MAX_SITEMAP_URLS {
                    break;
                }
                if let Some(child_body) = self.fetch_text(&child).await {
                    urls.extend(extract_locs(&child_body));
                }
            }
        } else {
            urls.extend(extract_locs(&body));
        }

        urls.truncate(MAX_SITEMAP_URLS);
        urls
    }

    async fn fetch_text(&self, url: &str) -> Option<String> {
        let resp = self
            .client
            .get(url)
            .header("User-Agent", &self.user_agent)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.text().await.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_locs_from_a_plain_urlset() {
        let body = r#"<?xml version="1.0"?>
<urlset><url><loc>https://example.com/a</loc></url><url><loc>https://example.com/b</loc></url></urlset>"#;
        assert_eq!(
            extract_locs(body),
            vec!["https://example.com/a".to_string(), "https://example.com/b".to_string()]
        );
    }

    #[test]
    fn extracts_locs_from_a_sitemapindex() {
        let body = r#"<sitemapindex><sitemap><loc>https://example.com/sitemap-1.xml</loc></sitemap></sitemapindex>"#;
        assert_eq!(extract_locs(body), vec!["https://example.com/sitemap-1.xml".to_string()]);
    }

    #[test]
    fn ignores_empty_and_malformed_loc_tags() {
        let body = "<urlset><url><loc></loc></url><url><loc>https://example.com/ok</loc></url><url><loc>unterminated";
        assert_eq!(extract_locs(body), vec!["https://example.com/ok".to_string()]);
    }

    #[test]
    fn unescapes_common_xml_entities() {
        let body = "<urlset><url><loc>https://example.com/a?x=1&amp;y=2</loc></url></urlset>";
        assert_eq!(extract_locs(body), vec!["https://example.com/a?x=1&y=2".to_string()]);
    }

    #[test]
    fn returns_empty_vec_for_a_body_with_no_locs() {
        assert_eq!(extract_locs("<urlset></urlset>"), Vec::<String>::new());
    }
}
