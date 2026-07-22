//! In-memory operational state for the admin area: request counters and a
//! rolling log of recent pipeline events (fetch/analyze/store steps, skips,
//! and failures) so it's possible to see - live - what the crawler and
//! `/analyze` are actually doing, without digging through server logs.
//!
//! The event log is in-memory only and resets on restart, the same
//! tradeoff already made for the in-memory crawl queue (see
//! `crawler::CrawlQueue`). Request counters are also in-memory atomics, but
//! are periodically flushed to and restored from MongoDB (see
//! `Store::load_stats`/`save_stats` and `run_stats_flush_loop` below), so a
//! restart resumes counting instead of dropping back to zero.

use axum::http::{header, HeaderMap};
use chrono::{DateTime, Duration, Utc};
use rand::Rng;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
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
    /// Cumulative LLM token usage across every backend (Anthropic, OpenAI,
    /// Mistral) - not to be confused with `tokens_issued` above, which
    /// counts auth access tokens handed out via `/api/token`. See
    /// `record_llm_usage`.
    pub llm_prompt_tokens: AtomicU64,
    pub llm_completion_tokens: AtomicU64,
    /// Of `llm_prompt_tokens`, how many were served from a provider's
    /// prompt cache rather than billed at full price - nonzero only when
    /// `Settings.llm_prompt_caching_enabled` is on and a call actually hit
    /// the cache.
    pub llm_cached_tokens: AtomicU64,
    /// Cumulative word count of document content actually sent for LLM
    /// analysis (the cleaned/extracted text, not the raw HTML) - lets an
    /// admin sanity-check `llm_prompt_tokens` against a words-in number
    /// they can reason about directly, independent of tokenizer specifics.
    pub words_analyzed: AtomicU64,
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
    pub llm_prompt_tokens: u64,
    pub llm_completion_tokens: u64,
    pub llm_cached_tokens: u64,
    pub words_analyzed: u64,
}

impl RequestStatsSnapshot {
    /// LLM spend implied by token usage since a *baseline* snapshot of the
    /// same three counters, at the given per-million prices - a direct sum
    /// over real, already-accumulated usage from actual provider responses
    /// (see `record_llm_usage`), not a projection. `0.0` if neither price
    /// is entered. Used both to display spend-to-date on `/admin/llm` and
    /// to enforce `Settings.llm_max_budget_usd` every crawler tick (see
    /// `crawler::bot::run_one_tick`).
    ///
    /// The baseline - not the app's entire lifetime - is what
    /// `Settings.llm_max_budget_usd` is measured from: see
    /// `Settings.llm_budget_baseline_prompt_tokens` for why. Spend is
    /// meant to cap starting from whenever the admin last told it to
    /// (saving LLM settings, or resuming the crawler), not retroactively
    /// price a corpus that already existed before any budget was
    /// configured. `saturating_sub` guards against a baseline that's
    /// somehow ahead of the current count (stats were reset after the
    /// baseline was taken) - treated as zero spend since, not a negative
    /// one. Pass `0, 0, 0` for the baseline to get all-time cumulative
    /// spend instead.
    ///
    /// Retroactively applies the *current* prices to every token recorded
    /// since the baseline, including ones analyzed before the price was
    /// entered or last changed - there's no per-call price history, so a
    /// price edit shifts the reported total immediately rather than only
    /// affecting tokens spent afterward. Same approximation
    /// `estimated_batch_cost` already makes for its per-page average; this
    /// just sums instead of averaging. Resetting stats
    /// (`/api/admin/stats/reset`) resets this back to zero too, since it's
    /// entirely derived from these same counters.
    ///
    /// `llm_prompt_tokens` and `llm_cached_tokens` are billed
    /// independently, not as a subset relationship (`llm_cached_tokens`
    /// worth of tokens *within* `llm_prompt_tokens`) - confirmed against a
    /// real Mistral invoice where `llm_cached_tokens` legitimately
    /// exceeded `llm_prompt_tokens` for a workload with heavy prompt-cache
    /// reuse, and the implied per-token price ratio between the two
    /// categories matched the documented ~10% cache discount only when
    /// both are billed against their own full counts, not when
    /// `llm_cached_tokens` is subtracted out of `llm_prompt_tokens` first.
    pub fn llm_cost_usd_since(
        &self,
        baseline_prompt_tokens: u64,
        baseline_completion_tokens: u64,
        baseline_cached_tokens: u64,
        price_per_million_input: f64,
        price_per_million_output: f64,
    ) -> f64 {
        Self::cost_from_tokens(
            self.llm_prompt_tokens.saturating_sub(baseline_prompt_tokens),
            self.llm_completion_tokens.saturating_sub(baseline_completion_tokens),
            self.llm_cached_tokens.saturating_sub(baseline_cached_tokens),
            price_per_million_input,
            price_per_million_output,
        )
    }

    fn cost_from_tokens(
        prompt_tokens: u64,
        completion_tokens: u64,
        cached_tokens: u64,
        price_per_million_input: f64,
        price_per_million_output: f64,
    ) -> f64 {
        if price_per_million_input <= 0.0 && price_per_million_output <= 0.0 {
            return 0.0;
        }
        let input_cost = prompt_tokens as f64 / 1_000_000.0 * price_per_million_input;
        let cached_cost = cached_tokens as f64 / 1_000_000.0 * price_per_million_input * 0.1;
        let output_cost = completion_tokens as f64 / 1_000_000.0 * price_per_million_output;
        input_cost + cached_cost + output_cost
    }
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
            llm_prompt_tokens: self.llm_prompt_tokens.load(Ordering::Relaxed),
            llm_completion_tokens: self.llm_completion_tokens.load(Ordering::Relaxed),
            llm_cached_tokens: self.llm_cached_tokens.load(Ordering::Relaxed),
            words_analyzed: self.words_analyzed.load(Ordering::Relaxed),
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
        self.llm_prompt_tokens.store(snapshot.llm_prompt_tokens, Ordering::Relaxed);
        self.llm_completion_tokens
            .store(snapshot.llm_completion_tokens, Ordering::Relaxed);
        self.llm_cached_tokens.store(snapshot.llm_cached_tokens, Ordering::Relaxed);
        self.words_analyzed.store(snapshot.words_analyzed, Ordering::Relaxed);
    }

    /// Zero every counter - an admin-triggered reset (see
    /// `admin::reset_stats_handler`), not something that happens on its own.
    pub fn reset(&self) {
        self.restore(&RequestStatsSnapshot::default());
    }

    /// Add one LLM call's token usage to the running totals - a no-op for
    /// `None` (the call's backend didn't report usage, or the call itself
    /// failed before any was returned).
    pub fn record_llm_usage(&self, usage: Option<&crate::llm::TokenUsage>) {
        let Some(usage) = usage else { return };
        self.llm_prompt_tokens.fetch_add(usage.prompt_tokens, Ordering::Relaxed);
        self.llm_completion_tokens
            .fetch_add(usage.completion_tokens, Ordering::Relaxed);
        self.llm_cached_tokens.fetch_add(usage.cached_tokens, Ordering::Relaxed);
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

/// Name of the cookie carrying the admin session token.
pub const SESSION_COOKIE: &str = "admin_session";

/// How long an issued session token stays valid server-side - matches the
/// login cookie's own `Max-Age=86400` (see `admin::admin_login_handler`).
/// Before this, a session token was valid forever once issued regardless of
/// the cookie's lifetime, so a leaked/logged token (or a stale browser
/// profile that somehow still had the cookie past what any browser would
/// normally retain it for) kept working indefinitely - server-side validity
/// now can't outlive what the cookie itself ever promised the browser.
const SESSION_TTL_SECS: i64 = 86400;

/// Login-attempt throttle window and cap - see `AdminSessions::login_attempts`.
/// 10 attempts/15 minutes is generous enough that a human mistyping their
/// token a few times never gets locked out, while still bounding a
/// brute-force script to a few guesses per window against a
/// (now constant-time, but not free) credential comparison on every one.
const LOGIN_ATTEMPT_WINDOW_SECS: i64 = 15 * 60;
const MAX_LOGIN_ATTEMPTS_PER_WINDOW: u32 = 10;

/// Server-side session store for the admin login (see `/admin/login`).
/// Replaces HTTP Basic Auth, which has a well-known bad UX: once a browser
/// caches a wrong password for a realm, several browsers either won't
/// re-prompt on the next 401 or silently keep resending the same wrong
/// credentials, leaving a user stuck with no way to retry short of clearing
/// site data. A normal login form + session cookie sidesteps all of that -
/// every attempt is a fresh page load.
///
/// In-memory only, like the crawl queue and event log: a restart logs
/// everyone out, which just means logging back in.
pub struct AdminSessions {
    /// Session token -> expiry. See `SESSION_TTL_SECS`/`is_valid`.
    tokens: Mutex<HashMap<String, DateTime<Utc>>>,
    /// Per-client login-attempt throttle: client identifier (see
    /// `api::handlers::client_id`) -> (window start, attempt count in that
    /// window) - the exact same window+count pattern as
    /// `auth::AuthStore`'s issuance throttle, applied to failed admin
    /// logins instead of token issuance. Only failed attempts are recorded
    /// (see `record_login_failure`), so a legitimate admin who mistypes a
    /// few times before getting it right is never at risk of locking
    /// themselves out on the attempt that actually succeeds.
    login_attempts: Mutex<HashMap<String, (DateTime<Utc>, u32)>>,
}

impl AdminSessions {
    pub fn new() -> Self {
        Self {
            tokens: Mutex::new(HashMap::new()),
            login_attempts: Mutex::new(HashMap::new()),
        }
    }

    /// Issue a new session token after a successful login, valid for
    /// `SESSION_TTL_SECS`.
    pub fn issue(&self) -> String {
        self.issue_with_ttl(SESSION_TTL_SECS)
    }

    /// Same as `issue`, but with an injectable TTL - factored out so a test
    /// can exercise expiry (a zero/negative TTL issues a token that's
    /// already expired the moment it's created) without an actual 24h wait.
    fn issue_with_ttl(&self, ttl_secs: i64) -> String {
        let token: String = rand::thread_rng()
            .sample_iter(&rand::distributions::Alphanumeric)
            .take(48)
            .map(char::from)
            .collect();
        let expires_at = Utc::now() + Duration::seconds(ttl_secs);

        let mut tokens = self.tokens.lock().unwrap();
        // Opportunistic pruning: every issuance is a convenient, free
        // moment to drop already-expired entries, so the map doesn't grow
        // unbounded from sessions that expired without an explicit logout
        // (`revoke`) ever being called for them. No background sweep task
        // needed for what would otherwise be an unbounded in-memory leak.
        let now = Utc::now();
        tokens.retain(|_, expiry| *expiry > now);
        tokens.insert(token.clone(), expires_at);
        token
    }

    /// Whether `token` is a currently-valid, unexpired session - and if
    /// it's present but expired, removes it (rather than leaving it for a
    /// future `issue_with_ttl` pruning pass to eventually clear), so a
    /// request arriving right at the expiry boundary can't observe a stale
    /// "still valid" answer from a second, concurrent check racing the
    /// removal.
    pub fn is_valid(&self, token: &str) -> bool {
        let mut tokens = self.tokens.lock().unwrap();
        match tokens.get(token) {
            Some(expiry) if *expiry > Utc::now() => true,
            Some(_) => {
                tokens.remove(token);
                false
            }
            None => false,
        }
    }

    /// Invalidate a session token (logout).
    pub fn revoke(&self, token: &str) {
        self.tokens.lock().unwrap().remove(token);
    }

    /// Whether `client_id` has already hit `MAX_LOGIN_ATTEMPTS_PER_WINDOW`
    /// failed logins within the last `LOGIN_ATTEMPT_WINDOW_SECS` - checked
    /// before any credential comparison happens, so a brute-force script
    /// gets a fast 429 instead of spending the (now constant-time) compare
    /// on every single guess.
    pub fn is_login_throttled(&self, client_id: &str) -> bool {
        let attempts = self.login_attempts.lock().unwrap();
        match attempts.get(client_id) {
            Some((window_start, count)) => {
                Utc::now() - *window_start <= Duration::seconds(LOGIN_ATTEMPT_WINDOW_SECS)
                    && *count >= MAX_LOGIN_ATTEMPTS_PER_WINDOW
            }
            None => false,
        }
    }

    /// Record one failed login attempt against `client_id`'s throttle
    /// window - same window-reset pattern as `AuthStore::issue`'s issuance
    /// throttle: a window older than `LOGIN_ATTEMPT_WINDOW_SECS` restarts
    /// from zero rather than accumulating forever.
    pub fn record_login_failure(&self, client_id: &str) {
        let now = Utc::now();
        let mut attempts = self.login_attempts.lock().unwrap();
        let entry = attempts.entry(client_id.to_string()).or_insert((now, 0));

        if now - entry.0 > Duration::seconds(LOGIN_ATTEMPT_WINDOW_SECS) {
            *entry = (now, 0);
        }
        entry.1 += 1;
    }
}

impl Default for AdminSessions {
    fn default() -> Self {
        Self::new()
    }
}

/// Extract the admin session token from the request's `Cookie` header, if
/// present.
pub fn session_token_from_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie_header = headers.get(header::COOKIE)?.to_str().ok()?;
    cookie_header.split(';').find_map(|part| {
        part.trim()
            .strip_prefix(&format!("{}=", SESSION_COOKIE))
            .map(|v| v.to_string())
    })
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
    fn record_llm_usage_accumulates_across_calls() {
        let stats = RequestStats::new();
        stats.record_llm_usage(Some(&crate::llm::TokenUsage {
            prompt_tokens: 100,
            completion_tokens: 20,
            cached_tokens: 0,
        }));
        stats.record_llm_usage(Some(&crate::llm::TokenUsage {
            prompt_tokens: 100,
            completion_tokens: 25,
            cached_tokens: 90,
        }));

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.llm_prompt_tokens, 200);
        assert_eq!(snapshot.llm_completion_tokens, 45);
        assert_eq!(snapshot.llm_cached_tokens, 90);
    }

    #[test]
    fn words_analyzed_accumulates_across_calls() {
        let stats = RequestStats::new();
        stats.words_analyzed.fetch_add(150, Ordering::Relaxed);
        stats.words_analyzed.fetch_add(300, Ordering::Relaxed);

        assert_eq!(stats.snapshot().words_analyzed, 450);
    }

    #[test]
    fn llm_cost_usd_since_zero_baseline_is_zero_without_any_price_entered() {
        let snapshot = RequestStatsSnapshot {
            llm_prompt_tokens: 10_000,
            llm_completion_tokens: 5_000,
            ..Default::default()
        };
        assert_eq!(snapshot.llm_cost_usd_since(0, 0, 0, 0.0, 0.0), 0.0);
    }

    #[test]
    fn llm_cost_usd_since_zero_baseline_bills_prompt_and_cached_tokens_independently() {
        let snapshot = RequestStatsSnapshot {
            llm_prompt_tokens: 10_000,
            llm_cached_tokens: 8_000, // billed on top of prompt_tokens, not subtracted from it
            llm_completion_tokens: 5_000,
            ..Default::default()
        };
        // input: 10_000/1e6 * 10.0 = 0.1
        // cached: 8_000/1e6 * 10.0 * 0.1 = 0.008
        // output: 5_000/1e6 * 30.0 = 0.15
        let expected = (10_000.0 / 1_000_000.0) * 10.0
            + (8_000.0 / 1_000_000.0) * 10.0 * 0.1
            + (5_000.0 / 1_000_000.0) * 30.0;
        assert_eq!(snapshot.llm_cost_usd_since(0, 0, 0, 10.0, 30.0), expected);
    }

    #[test]
    fn llm_cost_usd_since_zero_baseline_handles_cached_tokens_exceeding_prompt_tokens() {
        // Real-world case (confirmed against an actual Mistral invoice):
        // heavy prompt-cache reuse can make cached_tokens exceed
        // prompt_tokens, since they're independent counters, not a subset
        // relationship. Must not panic, go negative, or clamp away real
        // spend.
        let snapshot = RequestStatsSnapshot {
            llm_prompt_tokens: 7_906_965,
            llm_completion_tokens: 1_546_478,
            llm_cached_tokens: 8_321_280,
            ..Default::default()
        };
        // Prices implied by the real invoice (EUR): input ~0.032379/1M,
        // output ~0.278665/1M. cost should reproduce the real total
        // (0.71614 EUR) closely - the small remaining gap is expected: our
        // formula uses a flat 10% cache-discount approximation, while the
        // real invoice implies Mistral's actual rate was closer to 10.83%
        // for this workload.
        let cost = snapshot.llm_cost_usd_since(0, 0, 0, 0.032379, 0.278665);
        assert!((cost - 0.71614).abs() < 0.01, "expected ~0.71614, got {cost}");
    }

    #[test]
    fn llm_cost_usd_since_zero_baseline_is_zero_with_no_usage_yet() {
        let snapshot = RequestStatsSnapshot::default();
        assert_eq!(snapshot.llm_cost_usd_since(0, 0, 0, 10.0, 30.0), 0.0);
    }

    #[test]
    fn llm_cost_usd_since_ignores_usage_recorded_before_the_baseline() {
        // A corpus that already had 10_000/8_000/5_000 tokens' worth of
        // usage before the baseline was taken - a budget set now should
        // see zero spend, not price the entire pre-existing corpus at
        // once (the exact bug this method exists to avoid).
        let snapshot = RequestStatsSnapshot {
            llm_prompt_tokens: 10_000,
            llm_cached_tokens: 8_000,
            llm_completion_tokens: 5_000,
            ..Default::default()
        };
        // (baseline_prompt, baseline_completion, baseline_cached), matching
        // the method's parameter order - identical to the snapshot's own
        // counts, so every delta is zero.
        assert_eq!(snapshot.llm_cost_usd_since(10_000, 5_000, 8_000, 10.0, 30.0), 0.0);
    }

    #[test]
    fn llm_cost_usd_since_counts_only_usage_past_the_baseline() {
        // (prompt, completion, cached) baseline, matching the method's
        // parameter order.
        let baseline = (10_000u64, 5_000u64, 8_000u64);
        // 1_000 more prompt tokens (all fresh, cached baseline unchanged),
        // 500 more completion tokens, since the baseline was taken.
        let snapshot = RequestStatsSnapshot {
            llm_prompt_tokens: 11_000,
            llm_cached_tokens: 8_000,
            llm_completion_tokens: 5_500,
            ..Default::default()
        };
        let expected = (1_000.0 / 1_000_000.0) * 10.0 + (500.0 / 1_000_000.0) * 30.0;
        assert_eq!(
            snapshot.llm_cost_usd_since(baseline.0, baseline.1, baseline.2, 10.0, 30.0),
            expected
        );
    }

    #[test]
    fn llm_cost_usd_since_saturates_when_baseline_is_ahead_of_current_counts() {
        // Stats got reset (e.g. via /api/admin/stats/reset) after the
        // baseline was taken, so current counts are now lower - treated
        // as zero spend since, not a negative one.
        let snapshot = RequestStatsSnapshot {
            llm_prompt_tokens: 100,
            llm_cached_tokens: 0,
            llm_completion_tokens: 50,
            ..Default::default()
        };
        assert_eq!(snapshot.llm_cost_usd_since(10_000, 8_000, 5_000, 10.0, 30.0), 0.0);
    }

    #[test]
    fn record_llm_usage_is_a_no_op_for_none() {
        let stats = RequestStats::new();
        stats.record_llm_usage(None);
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.llm_prompt_tokens, 0);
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

    #[test]
    fn admin_sessions_issued_tokens_are_valid_until_revoked() {
        let sessions = AdminSessions::new();
        let token = sessions.issue();
        assert!(sessions.is_valid(&token));

        sessions.revoke(&token);
        assert!(!sessions.is_valid(&token));
    }

    #[test]
    fn admin_sessions_rejects_unknown_token() {
        let sessions = AdminSessions::new();
        assert!(!sessions.is_valid("not-a-real-token"));
    }

    #[test]
    fn admin_sessions_rejects_and_removes_an_expired_token() {
        let sessions = AdminSessions::new();
        // Already expired the instant it's issued.
        let token = sessions.issue_with_ttl(-1);
        assert!(!sessions.is_valid(&token));

        // A second check behaves identically - confirms it was actually
        // removed on the first check, not just rejected while still
        // sitting in the map.
        assert!(!sessions.is_valid(&token));
    }

    #[test]
    fn admin_sessions_issue_opportunistically_prunes_expired_entries() {
        let sessions = AdminSessions::new();
        let expired = sessions.issue_with_ttl(-1);
        // A later issuance's own pruning pass should have dropped `expired`
        // from the map already, before `is_valid` ever gets a chance to
        // remove it itself - this exercises `issue`'s pruning specifically,
        // not `is_valid`'s own expired-token removal (covered above).
        let fresh = sessions.issue_with_ttl(3600);

        assert!(sessions.is_valid(&fresh));
        assert!(!sessions.is_valid(&expired));
    }

    #[test]
    fn admin_sessions_accepts_a_token_still_within_its_ttl() {
        let sessions = AdminSessions::new();
        let token = sessions.issue_with_ttl(3600);
        assert!(sessions.is_valid(&token));
    }

    #[test]
    fn login_throttle_allows_attempts_under_the_cap() {
        let sessions = AdminSessions::new();
        for _ in 0..(MAX_LOGIN_ATTEMPTS_PER_WINDOW - 1) {
            assert!(!sessions.is_login_throttled("1.2.3.4"));
            sessions.record_login_failure("1.2.3.4");
        }
        assert!(!sessions.is_login_throttled("1.2.3.4"));
    }

    #[test]
    fn login_throttle_blocks_once_the_cap_is_reached() {
        let sessions = AdminSessions::new();
        for _ in 0..MAX_LOGIN_ATTEMPTS_PER_WINDOW {
            sessions.record_login_failure("1.2.3.4");
        }
        assert!(sessions.is_login_throttled("1.2.3.4"));
    }

    #[test]
    fn login_throttle_is_scoped_per_client() {
        let sessions = AdminSessions::new();
        for _ in 0..MAX_LOGIN_ATTEMPTS_PER_WINDOW {
            sessions.record_login_failure("1.2.3.4");
        }
        assert!(sessions.is_login_throttled("1.2.3.4"));
        assert!(!sessions.is_login_throttled("5.6.7.8"));
    }

    #[test]
    fn session_token_from_cookie_finds_the_named_cookie_among_others() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "foo=bar; admin_session=abc123; other=1".parse().unwrap(),
        );
        assert_eq!(session_token_from_cookie(&headers), Some("abc123".to_string()));
    }

    #[test]
    fn session_token_from_cookie_returns_none_when_absent() {
        let headers = HeaderMap::new();
        assert_eq!(session_token_from_cookie(&headers), None);

        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, "foo=bar".parse().unwrap());
        assert_eq!(session_token_from_cookie(&headers), None);
    }
}
