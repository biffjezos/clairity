//! In-memory operational state for the admin area: request counters and a
//! rolling log of recent pipeline events (fetch/analyze/store steps, skips,
//! and failures) so it's possible to see - live - what the crawler and
//! `/analyze` are actually doing, without digging through server logs.
//!
//! Neither is persisted; both reset on restart, the same tradeoff already
//! made for the in-memory crawl queue (see `crawler::CrawlQueue`).

use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tokio::sync::broadcast;

/// Request/outcome counters, incremented as things happen.
#[derive(Default)]
pub struct RequestStats {
    pub analyze_requests: AtomicU64,
    pub search_requests: AtomicU64,
    pub tokens_issued: AtomicU64,
    pub pages_indexed: AtomicU64,
    pub pages_skipped: AtomicU64,
    pub pages_failed: AtomicU64,
}

/// A point-in-time snapshot of `RequestStats`, suitable for serializing (or
/// persisting - see `Store::load_stats`/`save_stats`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct RequestStatsSnapshot {
    pub analyze_requests: u64,
    pub search_requests: u64,
    pub tokens_issued: u64,
    pub pages_indexed: u64,
    pub pages_skipped: u64,
    pub pages_failed: u64,
}

impl RequestStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> RequestStatsSnapshot {
        RequestStatsSnapshot {
            analyze_requests: self.analyze_requests.load(Ordering::Relaxed),
            search_requests: self.search_requests.load(Ordering::Relaxed),
            tokens_issued: self.tokens_issued.load(Ordering::Relaxed),
            pages_indexed: self.pages_indexed.load(Ordering::Relaxed),
            pages_skipped: self.pages_skipped.load(Ordering::Relaxed),
            pages_failed: self.pages_failed.load(Ordering::Relaxed),
        }
    }

    /// Seed the counters from a previously-persisted snapshot (see
    /// `Store::load_stats`), so a restart resumes counting instead of
    /// starting back at zero.
    pub fn restore(&self, snapshot: &RequestStatsSnapshot) {
        self.analyze_requests.store(snapshot.analyze_requests, Ordering::Relaxed);
        self.search_requests.store(snapshot.search_requests, Ordering::Relaxed);
        self.tokens_issued.store(snapshot.tokens_issued, Ordering::Relaxed);
        self.pages_indexed.store(snapshot.pages_indexed, Ordering::Relaxed);
        self.pages_skipped.store(snapshot.pages_skipped, Ordering::Relaxed);
        self.pages_failed.store(snapshot.pages_failed, Ordering::Relaxed);
    }
}

/// How often to flush the in-memory counters to the database.
const STATS_FLUSH_INTERVAL_SECS: u64 = 30;

/// Periodically persist request counters to the database's `meta`
/// collection, so a restart resumes counting instead of resetting to zero.
/// No-op if no database is configured.
pub async fn run_stats_flush_loop(state: crate::api::SharedState) {
    let Some(db) = state.db.clone() else {
        return;
    };

    let mut interval = tokio::time::interval(std::time::Duration::from_secs(STATS_FLUSH_INTERVAL_SECS));
    loop {
        interval.tick().await;
        if let Err(e) = db.save_stats(&state.stats.snapshot()).await {
            tracing::warn!("Failed to persist request stats: {}", e);
        }
    }
}

/// A single step or outcome in the fetch -> analyze -> store pipeline.
#[derive(Debug, Clone, Serialize)]
pub struct PipelineEvent {
    pub timestamp: DateTime<Utc>,
    pub url: String,
    pub step: String,
    pub detail: Option<String>,
}

/// Cap on the in-memory event history returned to a newly-connected client.
const MAX_EVENTS: usize = 200;

/// Rolling log of recent pipeline events, plus a broadcast channel so a
/// live (SSE) view can stream new events as they happen rather than
/// polling.
pub struct EventLog {
    events: Mutex<VecDeque<PipelineEvent>>,
    sender: broadcast::Sender<PipelineEvent>,
}

impl EventLog {
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(256);
        Self {
            events: Mutex::new(VecDeque::with_capacity(MAX_EVENTS)),
            sender,
        }
    }

    /// Record an event and broadcast it to any live subscribers.
    pub fn push(&self, url: impl Into<String>, step: impl Into<String>, detail: Option<String>) {
        let event = PipelineEvent {
            timestamp: Utc::now(),
            url: url.into(),
            step: step.into(),
            detail,
        };

        {
            let mut events = self.events.lock().unwrap();
            if events.len() >= MAX_EVENTS {
                events.pop_front();
            }
            events.push_back(event.clone());
        }

        // No subscribers is fine - the event is still in the history buffer.
        let _ = self.sender.send(event);
    }

    /// Most recent events, newest first.
    pub fn recent(&self, limit: usize) -> Vec<PipelineEvent> {
        let events = self.events.lock().unwrap();
        events.iter().rev().take(limit).cloned().collect()
    }

    /// Subscribe to new events as they're pushed, for a live SSE feed.
    pub fn subscribe(&self) -> broadcast::Receiver<PipelineEvent> {
        self.sender.subscribe()
    }
}

impl Default for EventLog {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_snapshot_reflects_increments() {
        let stats = RequestStats::new();
        stats.analyze_requests.fetch_add(3, Ordering::Relaxed);
        stats.pages_indexed.fetch_add(1, Ordering::Relaxed);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.analyze_requests, 3);
        assert_eq!(snapshot.pages_indexed, 1);
        assert_eq!(snapshot.search_requests, 0);
    }

    #[test]
    fn event_log_keeps_recent_events_newest_first() {
        let log = EventLog::new();
        log.push("https://a.com", "fetching", None);
        log.push("https://a.com", "analyzing", Some("120 words".to_string()));

        let recent = log.recent(10);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].step, "analyzing");
        assert_eq!(recent[1].step, "fetching");
    }

    #[test]
    fn event_log_caps_history_size() {
        let log = EventLog::new();
        for i in 0..(MAX_EVENTS + 10) {
            log.push("https://a.com", format!("step-{}", i), None);
        }
        assert_eq!(log.recent(MAX_EVENTS + 10).len(), MAX_EVENTS);
    }

    #[tokio::test]
    async fn subscribers_receive_pushed_events() {
        let log = EventLog::new();
        let mut rx = log.subscribe();
        log.push("https://a.com", "fetching", None);

        let event = rx.recv().await.unwrap();
        assert_eq!(event.step, "fetching");
    }
}
