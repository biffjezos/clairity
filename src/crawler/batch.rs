//! Runtime buffer for LLM batch-processing mode (see
//! `Settings.batch_processing_enabled`). Pending pages are checkpointed in
//! MongoDB by `Store` before they enter this in-memory queue, and restored by
//! the crawler on startup. Submitted jobs are separately persisted with their
//! provider IDs and full page payloads.
//!
//! `Mutex`-protected throughout, same as `CrawlQueue`: multiple concurrent
//! crawl workers (however many `Settings.max_concurrent_domains` allows to
//! run at once) push into the same buffer concurrently.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// One page's fetched-and-preprocessed content, waiting to be included in a
/// batch submission - everything `crawl_one` needs to finish storing the
/// page once a result comes back, since the page itself isn't stored yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPage {
    /// The originally-queued URL (for event logging).
    pub url: String,
    /// The post-redirect, normalized URL - the actual storage key.
    pub canonical_url: String,
    pub internal_links: Vec<String>,
    pub external_links: Vec<String>,
    pub word_count: usize,
    /// The fully-built prompt, ready to submit - built once at buffering
    /// time rather than re-derived later, so a mid-buffer settings change
    /// (e.g. `document_types`) can't produce a mismatched prompt/schema
    /// pair between submission and result parsing.
    pub prompt: String,
    /// See `llm::LlmBackend::analyze`'s `cache_boundary` parameter - `None`
    /// unless `Settings.llm_prompt_caching_enabled` was on when this page
    /// was buffered. Captured alongside `prompt` for the same
    /// no-mid-buffer-drift reason.
    pub cache_boundary: Option<usize>,
    pub queued_at: DateTime<Utc>,
}

/// A batch job already submitted to the LLM provider, awaiting results.
#[derive(Debug, Clone)]
pub struct InFlightBatch {
    /// Local MongoDB key for the durable job record.
    pub job_key: String,
    pub batch_id: String,
    pub pages: Vec<PendingPage>,
    /// Zero-based result indices durably processed and checkpointed in MongoDB.
    pub completed_page_indices: Vec<usize>,
    pub submitted_at: DateTime<Utc>,
}

/// Thread-safe buffer of pages awaiting batch submission, plus a record of
/// batch jobs already submitted and awaiting results.
pub struct BatchQueue {
    pending: Mutex<Vec<PendingPage>>,
    in_flight: Mutex<Vec<InFlightBatch>>,
}

impl BatchQueue {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(Vec::new()),
            in_flight: Mutex::new(Vec::new()),
        }
    }

    /// Add a page to the buffer.
    pub fn push(&self, page: PendingPage) {
        self.pending.lock().unwrap().push(page);
    }

    pub fn pending_len(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    /// The oldest pending page's age, if any - used to decide whether
    /// `Settings.batch_timeout_hours` should force a submission of a
    /// not-yet-full buffer.
    pub fn oldest_pending_age(&self) -> Option<chrono::Duration> {
        self.pending
            .lock()
            .unwrap()
            .iter()
            .map(|p| Utc::now() - p.queued_at)
            .max()
    }

    /// Atomically drain the whole buffer if it has at least `size` pages -
    /// used to submit a full batch. Returns `None` (buffer untouched) if
    /// there aren't enough pages yet.
    pub fn drain_if_full(&self, size: usize) -> Option<Vec<PendingPage>> {
        let mut pending = self.pending.lock().unwrap();
        if size == 0 || pending.len() < size {
            None
        } else {
            Some(std::mem::take(&mut *pending))
        }
    }

    /// Drain the whole buffer regardless of size - used for the
    /// `batch_timeout_hours` fallback (submit whatever's waiting rather
    /// than let it sit indefinitely if traffic is too slow to ever fill a
    /// batch).
    pub fn drain_all(&self) -> Vec<PendingPage> {
        std::mem::take(&mut *self.pending.lock().unwrap())
    }

    pub fn record_in_flight(&self, batch: InFlightBatch) {
        self.in_flight.lock().unwrap().push(batch);
    }

    /// Remove any not-yet-submitted pending pages whose URL contains
    /// `pattern` as a case-insensitive substring - same matching
    /// `crawler::is_excluded` uses. Used when a new crawl exclusion is
    /// added, so a domain already sitting in the batch buffer (fetched,
    /// prompt-built, awaiting submission) doesn't still get analyzed and
    /// stored just because it beat the exclusion into the buffer.
    /// Deliberately doesn't touch `in_flight` batches - those are already
    /// submitted to the provider and can't be recalled. Returns how many
    /// were removed.
    pub fn remove_pending_matching(&self, pattern: &str) -> usize {
        let pattern_lower = pattern.to_lowercase();
        let mut pending = self.pending.lock().unwrap();
        let before = pending.len();
        pending.retain(|p| !p.canonical_url.to_lowercase().contains(&pattern_lower));
        before - pending.len()
    }

    /// Remove and return every in-flight batch `predicate` matches,
    /// leaving the rest untouched - used to pull out batches that just
    /// completed, or that have timed out.
    pub fn take_matching<F: Fn(&InFlightBatch) -> bool>(&self, predicate: F) -> Vec<InFlightBatch> {
        let mut in_flight = self.in_flight.lock().unwrap();
        let mut taken = Vec::new();
        let mut kept = Vec::new();
        for batch in in_flight.drain(..) {
            if predicate(&batch) {
                taken.push(batch);
            } else {
                kept.push(batch);
            }
        }
        *in_flight = kept;
        taken
    }

    pub fn in_flight_batch_ids(&self) -> Vec<String> {
        self.in_flight
            .lock()
            .unwrap()
            .iter()
            .map(|b| b.batch_id.clone())
            .collect()
    }

    /// Total pages across every in-flight batch - distinct from
    /// `in_flight_batch_ids().len()`, which counts *batches*, not the
    /// (usually much larger) number of individual pages awaiting results
    /// within them.
    pub fn in_flight_page_count(&self) -> usize {
        self.in_flight.lock().unwrap().iter().map(|b| b.pages.len()).sum()
    }
}

impl Default for BatchQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(url: &str) -> PendingPage {
        PendingPage {
            url: url.to_string(),
            canonical_url: url.to_string(),
            internal_links: vec![],
            external_links: vec![],
            word_count: 100,
            prompt: "prompt".to_string(),
            cache_boundary: None,
            queued_at: Utc::now(),
        }
    }

    #[test]
    fn drain_if_full_returns_none_below_the_threshold() {
        let queue = BatchQueue::new();
        queue.push(page("https://a.com"));
        assert!(queue.drain_if_full(2).is_none());
        assert_eq!(queue.pending_len(), 1);
    }

    #[test]
    fn drain_if_full_drains_once_the_threshold_is_met() {
        let queue = BatchQueue::new();
        queue.push(page("https://a.com"));
        queue.push(page("https://b.com"));
        let drained = queue.drain_if_full(2).expect("should be full");
        assert_eq!(drained.len(), 2);
        assert_eq!(queue.pending_len(), 0);
    }

    #[test]
    fn drain_if_full_with_zero_size_never_drains() {
        let queue = BatchQueue::new();
        queue.push(page("https://a.com"));
        assert!(queue.drain_if_full(0).is_none());
    }

    #[test]
    fn take_matching_removes_only_matching_batches() {
        let queue = BatchQueue::new();
        queue.record_in_flight(InFlightBatch {
            job_key: "keep-job".to_string(),
            batch_id: "keep".to_string(),
            pages: vec![],
            completed_page_indices: vec![],
            submitted_at: Utc::now(),
        });
        queue.record_in_flight(InFlightBatch {
            job_key: "take-job".to_string(),
            batch_id: "take".to_string(),
            pages: vec![],
            completed_page_indices: vec![],
            submitted_at: Utc::now(),
        });
        let taken = queue.take_matching(|b| b.batch_id == "take");
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].batch_id, "take");
        assert_eq!(queue.in_flight_batch_ids(), vec!["keep".to_string()]);
    }

    #[test]
    fn oldest_pending_age_is_none_when_empty() {
        let queue = BatchQueue::new();
        assert!(queue.oldest_pending_age().is_none());
    }

    #[test]
    fn in_flight_page_count_sums_pages_across_every_in_flight_batch() {
        let queue = BatchQueue::new();
        assert_eq!(queue.in_flight_page_count(), 0);

        queue.record_in_flight(InFlightBatch {
            job_key: "one-job".to_string(),
            batch_id: "one".to_string(),
            pages: vec![page("https://a.com"), page("https://b.com")],
            completed_page_indices: vec![],
            submitted_at: Utc::now(),
        });
        queue.record_in_flight(InFlightBatch {
            job_key: "two-job".to_string(),
            batch_id: "two".to_string(),
            pages: vec![page("https://c.com")],
            completed_page_indices: vec![],
            submitted_at: Utc::now(),
        });
        assert_eq!(queue.in_flight_page_count(), 3);
        assert_eq!(queue.in_flight_batch_ids().len(), 2);
    }
}
