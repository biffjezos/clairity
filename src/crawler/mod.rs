//! In-memory crawl queue and seen-list, plus the background crawler bot.
//!
//! The queue state is intentionally not persisted: it's rebuilt from scratch
//! on every restart (seeded by whatever URLs get analyzed or discovered
//! next), keeping the crawler simple and bounded in memory.

pub mod bot;

use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

use crate::config::CrawlScope;

/// Hard cap on the in-memory todo queue, independent of MAX_INDEXED_PAGES.
/// Protects memory usage if a page links to far more URLs than will ever
/// realistically be crawled.
const MAX_QUEUE_SIZE: usize = 10_000;

/// Whether `url` matches any admin-configured exclusion pattern (simple
/// case-insensitive substring match against the full URL - deliberately
/// unstructured so a pattern can be a domain, a path segment, or anything
/// else an admin recognizes as junk).
pub fn is_excluded(url: &str, patterns: &[String]) -> bool {
    let url_lower = url.to_lowercase();
    patterns
        .iter()
        .any(|p| !p.trim().is_empty() && url_lower.contains(&p.to_lowercase()))
}

/// In-memory crawl queue plus a seen-list (URL -> when it was marked seen).
pub struct CrawlQueue {
    todo: Mutex<VecDeque<String>>,
    seen: Mutex<HashMap<String, DateTime<Utc>>>,
}

impl CrawlQueue {
    pub fn new() -> Self {
        Self {
            todo: Mutex::new(VecDeque::new()),
            seen: Mutex::new(HashMap::new()),
        }
    }

    /// Mark a URL as seen (visited, errored, or otherwise handled).
    pub fn mark_seen(&self, url: &str) {
        self.seen
            .lock()
            .unwrap()
            .insert(url.to_string(), Utc::now());
    }

    /// Whether a URL has already been seen.
    pub fn is_seen(&self, url: &str) -> bool {
        self.seen.lock().unwrap().contains_key(url)
    }

    /// Queue links for later crawling, respecting `scope` and the bounded
    /// queue size. Already-seen or already-queued URLs are skipped.
    pub fn enqueue_links(&self, internal: &[String], external: &[String], scope: CrawlScope) {
        let candidates: Vec<&String> = match scope {
            CrawlScope::Internal => internal.iter().collect(),
            CrawlScope::External => external.iter().collect(),
            CrawlScope::Both => internal.iter().chain(external.iter()).collect(),
        };

        let mut todo = self.todo.lock().unwrap();
        let seen = self.seen.lock().unwrap();
        let already_queued: HashSet<String> = todo.iter().cloned().collect();

        for url in candidates {
            if todo.len() >= MAX_QUEUE_SIZE {
                break;
            }
            if seen.contains_key(url) || already_queued.contains(url) {
                continue;
            }
            todo.push_back(url.clone());
        }
    }

    /// Pop the next URL to crawl, if any.
    pub fn dequeue(&self) -> Option<String> {
        self.todo.lock().unwrap().pop_front()
    }

    /// Current queue length.
    pub fn queue_len(&self) -> usize {
        self.todo.lock().unwrap().len()
    }

    /// Number of URLs seen so far.
    pub fn seen_len(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

impl Default for CrawlQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn is_excluded_matches_substrings_case_insensitively() {
        let patterns = strings(&["wp-admin", "OTHERDOMAIN.com"]);

        assert!(is_excluded(
            "https://example.com/wp-admin/edit.php",
            &patterns
        ));
        assert!(is_excluded("https://otherdomain.com/page", &patterns));
        assert!(!is_excluded("https://example.com/articles/1", &patterns));
    }

    #[test]
    fn is_excluded_ignores_blank_patterns() {
        let patterns = strings(&["", "   "]);
        assert!(!is_excluded("https://example.com/anything", &patterns));
    }

    #[test]
    fn enqueues_only_matching_scope() {
        let queue = CrawlQueue::new();
        let internal = strings(&["https://a.com/1"]);
        let external = strings(&["https://b.com/1"]);

        queue.enqueue_links(&internal, &external, CrawlScope::Internal);
        assert_eq!(queue.queue_len(), 1);
        assert_eq!(queue.dequeue().as_deref(), Some("https://a.com/1"));

        queue.enqueue_links(&internal, &external, CrawlScope::External);
        assert_eq!(queue.queue_len(), 1);
        assert_eq!(queue.dequeue().as_deref(), Some("https://b.com/1"));

        queue.enqueue_links(&internal, &external, CrawlScope::Both);
        assert_eq!(queue.queue_len(), 2);
    }

    #[test]
    fn skips_seen_and_duplicate_urls() {
        let queue = CrawlQueue::new();
        let internal = strings(&["https://a.com/1", "https://a.com/2"]);

        queue.mark_seen("https://a.com/1");
        queue.enqueue_links(&internal, &[], CrawlScope::Internal);
        assert_eq!(queue.queue_len(), 1);

        // Enqueueing the same batch again should not duplicate the pending entry.
        queue.enqueue_links(&internal, &[], CrawlScope::Internal);
        assert_eq!(queue.queue_len(), 1);
    }

    #[test]
    fn dequeue_is_fifo_and_empties() {
        let queue = CrawlQueue::new();
        let internal = strings(&["https://a.com/1", "https://a.com/2"]);
        queue.enqueue_links(&internal, &[], CrawlScope::Internal);

        assert_eq!(queue.dequeue().as_deref(), Some("https://a.com/1"));
        assert_eq!(queue.dequeue().as_deref(), Some("https://a.com/2"));
        assert_eq!(queue.dequeue(), None);
    }
}
