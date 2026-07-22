//! In-memory crawl queue and seen-list, plus the background crawler bot.
//!
//! The queue state is intentionally not persisted: it's rebuilt from scratch
//! on every restart (seeded by whatever URLs get analyzed or discovered
//! next), keeping the crawler simple and bounded in memory.

pub mod batch;
pub mod bot;
pub mod robots;
pub mod sitemap;

use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::config::CrawlScope;

/// Hard cap on `VerifyQueue`, independent of `Settings::max_queue_size`.
/// Smaller, since this only ever protects against a pathological case
/// (nothing draining it - see `VerifyQueue`'s own doc comment) rather than
/// normal operation - not admin-configurable for that reason.
const MAX_VERIFY_QUEUE_SIZE: usize = 2_000;

/// Result of an `enqueue_links`/`seed`/`force_seed` call: how many URLs
/// were actually added, and (if any) how many were dropped and why - so a
/// caller can log something the admin will actually see, instead of a
/// truncation happening in total silence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnqueueReport {
    pub added: usize,
    /// Dropped because the queue was already at `Settings::max_queue_size`.
    pub dropped_queue_full: usize,
    /// The specific URLs counted in `dropped_queue_full` - only ever
    /// populated by `enqueue_links` (empty for `seed`/`force_seed`, which
    /// have their own `max_size` handling and no caller currently needing
    /// per-URL granularity there). Lets the caller store a `link_only` stub
    /// for each one instead of losing it with no trace - see
    /// `Store::store_link_stub_if_new`.
    pub dropped_queue_full_urls: Vec<String>,
    /// Dropped because the URL's domain isn't already represented in the
    /// queue and `Settings::max_queue_domains` was already reached - see
    /// that field's doc comment. Always 0 for `seed`/`force_seed` and
    /// `PriorityQueue::enqueue`, which deliberately bypass this cap.
    pub dropped_domain_cap: usize,
}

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

/// Rebuild the in-memory crawl queue from what's already indexed: every
/// indexed page's URL is marked seen (never re-crawled), and every link it
/// discovered gets enqueued unless it's already indexed, already queued, or
/// matches an exclusion pattern.
///
/// Lets the crawler resume after a restart wipes the in-memory queue,
/// without needing a fresh `/analyze` call to reseed it - the links were
/// already captured on each stored page when it was first crawled.
///
/// Skips re-enqueuing those stored links entirely when
/// `Settings::crawl_link_mode` is `"sitemap_only"` - a stored page's
/// `internal_links`/`external_links` are always captured at crawl time
/// regardless of this setting (see `crawl_one`), so without this check a
/// restart would silently reintroduce page-link-scraped URLs that
/// `"sitemap_only"` promises never to queue. Sitemap URLs themselves aren't
/// lost by this - they're rediscovered fresh (from `SitemapCache`, which
/// doesn't survive a restart either) the next time each domain is crawled.
pub async fn rebuild_queue_from_index(
    state: &crate::api::SharedState,
) -> Result<(usize, usize), String> {
    let db = state
        .db
        .as_ref()
        .ok_or_else(|| "No database configured".to_string())?;

    let pages = db.all_pages().await?;
    let exclusions = db.list_exclusions().await.unwrap_or_default();
    let settings = db.load_settings().await.unwrap_or_default();

    for page in &pages {
        state.crawl_queue.mark_seen(&page.url);
    }

    let before = state.crawl_queue.queue_len();
    if settings.crawl_link_mode != "sitemap_only" {
        let scope = crate::config::effective_scope(&settings, &state.config.crawler);
        for page in &pages {
            let internal: Vec<String> = page
                .internal_links
                .iter()
                .filter(|l| !is_excluded(l, &exclusions))
                .cloned()
                .collect();
            let external: Vec<String> = page
                .external_links
                .iter()
                .filter(|l| !is_excluded(l, &exclusions))
                .cloned()
                .collect();
            state.crawl_queue.enqueue_links(
                &internal,
                &external,
                scope,
                settings.max_queue_size,
                settings.max_queue_domains,
            );
        }
    }
    let queued = state.crawl_queue.queue_len().saturating_sub(before);

    Ok((pages.len(), queued))
}

/// In-memory crawl queue plus a seen-list (URL -> when it was marked seen).
pub struct CrawlQueue {
    todo: Mutex<VecDeque<String>>,
    seen: Mutex<HashMap<String, DateTime<Utc>>>,
    /// When true, the bot's tick loop skips *this* queue (contents are
    /// untouched, just frozen) until resumed - link-liveness checks
    /// (`state.verify_queue`) are paused along with it. Deliberately does
    /// NOT affect `state.priority_queue`: an admin-prioritized seed still
    /// gets crawled even while this is paused, and once it's fully
    /// drained the bot goes right back to doing nothing each tick - no
    /// separate "auto-pause" needed, since this flag was never actually
    /// cleared in the first place.
    paused: AtomicBool,
    /// Whether the crawler is currently blocked by `max_indexed_pages`
    /// (distinct from `paused` above, which is an admin's own deliberate,
    /// persisted choice - this is a transient, self-clearing condition
    /// re-derived from the live document count every tick). Not persisted:
    /// unlike `paused`, there's nothing to remember across a restart, since
    /// it's recomputed fresh from the same count/cap check either way.
    at_index_limit: AtomicBool,
    /// Same idea as `at_index_limit`, for `Settings.llm_max_budget_usd` -
    /// re-derived from cumulative real LLM spend every tick, not persisted.
    /// Kept as its own flag (rather than folded into `at_index_limit`) so
    /// the admin overview and event log can say *which* cap is currently
    /// binding.
    at_budget_limit: AtomicBool,
    /// Same idea as `at_budget_limit`, for `Settings.llm_daily_budget_usd` -
    /// re-derived every tick from `Settings::daily_budget_gate`, not
    /// persisted (unlike the daily *baseline*, which is - see
    /// `Settings.llm_daily_baseline_date`). Kept as its own flag rather than
    /// folded into `at_budget_limit` for the same reason that one is kept
    /// separate from `at_index_limit`: the admin overview and event log
    /// need to say *which* cap is currently binding, and this one
    /// self-clears at the next UTC day while `at_budget_limit` needs an
    /// admin to raise the lifetime cap or resume the crawler.
    at_daily_budget_limit: AtomicBool,
}

impl CrawlQueue {
    pub fn new() -> Self {
        Self {
            todo: Mutex::new(VecDeque::new()),
            seen: Mutex::new(HashMap::new()),
            paused: AtomicBool::new(false),
            at_index_limit: AtomicBool::new(false),
            at_budget_limit: AtomicBool::new(false),
            at_daily_budget_limit: AtomicBool::new(false),
        }
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Records whether this tick found the crawler blocked by
    /// `max_indexed_pages`, returning the *previous* value so the caller
    /// can tell whether this is a fresh transition (worth logging once) or
    /// a state that was already true/false last tick (not worth repeating
    /// every tick).
    pub fn set_at_index_limit(&self, at_limit: bool) -> bool {
        self.at_index_limit.swap(at_limit, Ordering::Relaxed)
    }

    pub fn is_at_index_limit(&self) -> bool {
        self.at_index_limit.load(Ordering::Relaxed)
    }

    /// Same idea as `set_at_index_limit`, for the LLM budget cap - see
    /// `at_budget_limit`.
    pub fn set_at_budget_limit(&self, at_limit: bool) -> bool {
        self.at_budget_limit.swap(at_limit, Ordering::Relaxed)
    }

    pub fn is_at_budget_limit(&self) -> bool {
        self.at_budget_limit.load(Ordering::Relaxed)
    }

    /// Same idea as `set_at_budget_limit`, for the daily LLM budget cap -
    /// see `at_daily_budget_limit`.
    pub fn set_at_daily_budget_limit(&self, at_limit: bool) -> bool {
        self.at_daily_budget_limit.swap(at_limit, Ordering::Relaxed)
    }

    pub fn is_at_daily_budget_limit(&self) -> bool {
        self.at_daily_budget_limit.load(Ordering::Relaxed)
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

    /// Clear a single URL's seen mark, if any - e.g. a force-re-index seed
    /// that's being routed to `PriorityQueue` instead of `force_seed`
    /// (which does this internally as part of re-adding to its own queue).
    pub fn clear_seen(&self, url: &str) {
        self.seen.lock().unwrap().remove(url);
    }

    /// Queue links for later crawling, respecting `scope`, `max_size` (see
    /// `Settings::max_queue_size`), and `max_domains` (see
    /// `Settings::max_queue_domains`, `0` = no domain cap). Already-seen or
    /// already-queued URLs are skipped. Returns a report of what happened,
    /// not just how many were added - see `EnqueueReport`.
    pub fn enqueue_links(
        &self,
        internal: &[String],
        external: &[String],
        scope: CrawlScope,
        max_size: usize,
        max_domains: usize,
    ) -> EnqueueReport {
        let candidates: Vec<&String> = match scope {
            CrawlScope::Internal => internal.iter().collect(),
            CrawlScope::External => external.iter().collect(),
            CrawlScope::Both => internal.iter().chain(external.iter()).collect(),
        };

        let mut todo = self.todo.lock().unwrap();
        let seen = self.seen.lock().unwrap();
        let already_queued: HashSet<String> = todo.iter().cloned().collect();
        let mut existing_hosts: HashSet<String> = if max_domains > 0 {
            todo.iter()
                .filter_map(|u| url::Url::parse(u).ok().and_then(|p| p.host_str().map(str::to_string)))
                .collect()
        } else {
            HashSet::new()
        };

        let mut report = EnqueueReport::default();

        for url in candidates {
            // Checked before the queue-full gate below (reordered from a
            // version that checked queue-full first): a URL that's already
            // seen or already queued was never going to be added regardless
            // of capacity, so counting it as "dropped for queue full" - and,
            // worse, writing it a stub as if it were genuinely lost - would
            // be wrong on both counts.
            if seen.contains_key(url) || already_queued.contains(url) {
                continue;
            }
            if todo.len() >= max_size.max(1) {
                report.dropped_queue_full += 1;
                report.dropped_queue_full_urls.push(url.clone());
                continue;
            }
            if max_domains > 0 {
                let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string));
                if let Some(host) = host {
                    if !existing_hosts.contains(&host) && existing_hosts.len() >= max_domains {
                        report.dropped_domain_cap += 1;
                        continue;
                    }
                    existing_hosts.insert(host);
                }
            }
            todo.push_back(url.clone());
            report.added += 1;
        }
        report
    }

    /// Pop the next URL to crawl, if any.
    pub fn dequeue(&self) -> Option<String> {
        self.todo.lock().unwrap().pop_front()
    }

    /// Pop up to `max` URLs, each from a distinct domain (host), preserving
    /// FIFO order among what's selected. Anything skipped (a same-domain
    /// duplicate this round, or an unparseable URL) stays in the queue in
    /// its original relative order for next time.
    ///
    /// With `max == 1` this is exactly equivalent to `dequeue()` - the
    /// existing one-page-per-tick behavior - since domain grouping only
    /// matters once more than one slot is available. `max > 1` prefers
    /// spreading across distinct domains first (so several different sites
    /// can be crawled in the same tick), but if there aren't enough
    /// distinct domains queued to fill every slot - most commonly while
    /// deep-crawling a single site, where every discovered URL shares one
    /// domain - the remaining slots are filled with more URLs from domains
    /// already picked, so `max` concurrent fetches actually happen every
    /// tick rather than silently capping out at however many domains
    /// happened to be available.
    pub fn dequeue_batch_distinct_domains(&self, max: usize) -> Vec<String> {
        let mut todo = self.todo.lock().unwrap();
        if max == 0 {
            return Vec::new();
        }

        let mut selected = Vec::with_capacity(max);
        let mut selected_hosts: HashSet<String> = HashSet::new();
        let mut remainder = VecDeque::with_capacity(todo.len());

        // First pass: one URL per distinct domain, preferring diversity.
        while let Some(url) = todo.pop_front() {
            if selected.len() >= max {
                remainder.push_back(url);
                continue;
            }
            let host = url::Url::parse(&url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_string()));
            match host {
                Some(h) if !selected_hosts.contains(&h) => {
                    selected_hosts.insert(h);
                    selected.push(url);
                }
                _ => remainder.push_back(url),
            }
        }

        // Second pass: diversity is exhausted (or was never possible) but
        // there's room left and more queued - fill up to `max` regardless
        // of domain, so the configured concurrency is fully used.
        if selected.len() < max {
            let mut still_remaining = VecDeque::with_capacity(remainder.len());
            while let Some(url) = remainder.pop_front() {
                if selected.len() < max {
                    selected.push(url);
                } else {
                    still_remaining.push_back(url);
                }
            }
            remainder = still_remaining;
        }

        *todo = remainder;
        selected
    }

    /// Pop up to `max` URLs for this tick, one per distinct domain -
    /// `random_order` picks `dequeue_batch_random_distinct_domains` (which
    /// domain to pick, then which of its queued URLs) or
    /// `dequeue_batch_distinct_domains` (strict FIFO). Either way, the
    /// queue's own order is otherwise untouched.
    pub fn dequeue_batch(&self, max: usize, random_order: bool) -> Vec<String> {
        if random_order {
            self.dequeue_batch_random_distinct_domains(max)
        } else {
            self.dequeue_batch_distinct_domains(max)
        }
    }

    /// Like `dequeue_batch_distinct_domains`, but both which domains and
    /// which URL within each chosen domain are picked at random rather than
    /// FIFO order, and the same diversity-first-then-fill-to-max behavior
    /// applies when there aren't enough distinct domains queued. The
    /// queue's own order is unchanged - everything not selected stays
    /// exactly where it was, in its original relative order.
    pub fn dequeue_batch_random_distinct_domains(&self, max: usize) -> Vec<String> {
        use rand::seq::SliceRandom;

        let mut todo = self.todo.lock().unwrap();
        if max == 0 || todo.is_empty() {
            return Vec::new();
        }

        // Group queue indices by host, preserving each host's original
        // relative order.
        let mut by_host: HashMap<String, Vec<usize>> = HashMap::new();
        let mut hosts: Vec<String> = Vec::new();
        for (i, url) in todo.iter().enumerate() {
            let Some(host) = url::Url::parse(url).ok().and_then(|u| u.host_str().map(|h| h.to_string())) else {
                continue;
            };
            if !by_host.contains_key(&host) {
                hosts.push(host.clone());
            }
            by_host.entry(host).or_default().push(i);
        }

        let mut rng = rand::thread_rng();
        hosts.shuffle(&mut rng);

        let mut selected_indices: HashSet<usize> = hosts
            .into_iter()
            .take(max)
            .filter_map(|host| by_host.get(&host).and_then(|indices| indices.choose(&mut rng)).copied())
            .collect();

        // Diversity is exhausted (or was never possible - e.g. a
        // single-domain deep crawl) but there's still room and more queued
        // parseable URLs - fill up to `max` regardless of domain, same
        // reasoning as `dequeue_batch_distinct_domains`.
        if selected_indices.len() < max {
            let mut remaining_indices: Vec<usize> = by_host
                .values()
                .flatten()
                .copied()
                .filter(|i| !selected_indices.contains(i))
                .collect();
            remaining_indices.shuffle(&mut rng);
            for idx in remaining_indices {
                if selected_indices.len() >= max {
                    break;
                }
                selected_indices.insert(idx);
            }
        }

        let mut selected = Vec::with_capacity(selected_indices.len());
        let mut remainder = VecDeque::with_capacity(todo.len());
        for (i, url) in todo.drain(..).enumerate() {
            if selected_indices.contains(&i) {
                selected.push(url);
            } else {
                remainder.push_back(url);
            }
        }
        *todo = remainder;
        selected
    }

    /// Current queue length.
    pub fn queue_len(&self) -> usize {
        self.todo.lock().unwrap().len()
    }

    /// Remove any pending entries from the to-do queue whose URL host
    /// matches `domain` (case-insensitive). Used by admin bulk-delete-by-
    /// domain so the delete can't be silently undone by other not-yet-
    /// crawled URLs from that domain, still sitting in the queue, getting
    /// crawled (and the domain re-indexed) right afterward. Doesn't touch
    /// the seen-list or already-indexed pages - an already-crawled URL
    /// isn't in this queue to begin with. Returns how many were removed.
    pub fn remove_domain(&self, domain: &str) -> usize {
        let domain_lower = domain.to_lowercase();
        let mut todo = self.todo.lock().unwrap();
        let before = todo.len();
        todo.retain(|url| {
            url::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
                .is_none_or(|h| h != domain_lower)
        });
        before - todo.len()
    }

    /// Remove any pending entries from the to-do queue whose URL contains
    /// `pattern` as a case-insensitive substring - the same matching
    /// `crawler::is_excluded` uses for crawl exclusions. Used by admin
    /// bulk-delete-by-URL-pattern for the same reason as `remove_domain`:
    /// a sibling not-yet-crawled URL matching the same pattern, still
    /// sitting in the queue, shouldn't get crawled (and re-add matching
    /// pages to the corpus) right after the delete. Returns how many were
    /// removed.
    pub fn remove_matching(&self, pattern: &str) -> usize {
        let pattern_lower = pattern.to_lowercase();
        let mut todo = self.todo.lock().unwrap();
        let before = todo.len();
        todo.retain(|url| !url.to_lowercase().contains(&pattern_lower));
        before - todo.len()
    }

    /// Remove specific pending URLs from the to-do queue. Used by admin
    /// bulk-delete (low-quality/stale) for the same reason as
    /// `remove_domain` - a just-deleted page's own URL might already be
    /// sitting in the queue from before the delete. Returns how many were
    /// removed.
    pub fn remove_urls(&self, urls: &[String]) -> usize {
        let set: HashSet<&String> = urls.iter().collect();
        let mut todo = self.todo.lock().unwrap();
        let before = todo.len();
        todo.retain(|url| !set.contains(url));
        before - todo.len()
    }

    /// Number of URLs seen so far.
    pub fn seen_len(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// Reset the queue and seen-list to empty. Used alongside wiping the
    /// index, so a fresh crawl doesn't start out thinking every page it
    /// used to know about is still "seen".
    pub fn clear(&self) {
        self.todo.lock().unwrap().clear();
        self.seen.lock().unwrap().clear();
    }

    /// Unconditionally queue specific URLs for crawling (an admin-provided
    /// seed list), skipping any already seen or already queued. Unlike
    /// `enqueue_links`, this ignores `CrawlScope` and `Settings::max_queue_domains`
    /// - there's no source page to classify these as internal/external
    /// relative to, and an admin adding a seed means "crawl this," full
    /// stop, not subject to the automatic breadth throttle. Still respects
    /// `max_size` (see `Settings::max_queue_size`) as a hard memory bound.
    /// Returns a report of what happened - see `EnqueueReport`.
    pub fn seed(&self, urls: &[String], max_size: usize, non_html_extensions: &[String]) -> EnqueueReport {
        let mut todo = self.todo.lock().unwrap();
        let seen = self.seen.lock().unwrap();
        let mut already_queued: HashSet<String> = todo.iter().cloned().collect();

        let mut report = EnqueueReport::default();
        for url in urls {
            if todo.len() >= max_size.max(1) {
                report.dropped_queue_full += 1;
                continue;
            }
            if crate::preprocessing::links::has_non_html_extension(url, non_html_extensions) {
                continue;
            }
            if seen.contains_key(url) || already_queued.contains(url) {
                continue;
            }
            todo.push_back(url.clone());
            already_queued.insert(url.clone());
            report.added += 1;
        }
        report
    }

    /// Like `seed`, but for a forced re-index: clears each URL from the
    /// seen-list first, so a URL crawled earlier in this process's lifetime
    /// (and therefore still marked seen) gets dequeued and processed again
    /// instead of being silently skipped. Still avoids adding the same URL
    /// twice within the same call or on top of what's already queued.
    /// Respects `max_size` (see `Settings::max_queue_size`) same as `seed`.
    pub fn force_seed(&self, urls: &[String], max_size: usize, non_html_extensions: &[String]) -> EnqueueReport {
        let mut todo = self.todo.lock().unwrap();
        let mut seen = self.seen.lock().unwrap();
        let mut already_queued: HashSet<String> = todo.iter().cloned().collect();

        let mut report = EnqueueReport::default();
        for url in urls {
            if crate::preprocessing::links::has_non_html_extension(url, non_html_extensions) {
                continue;
            }
            seen.remove(url);
            if todo.len() >= max_size.max(1) {
                report.dropped_queue_full += 1;
                continue;
            }
            if already_queued.contains(url) {
                continue;
            }
            todo.push_back(url.clone());
            already_queued.insert(url.clone());
            report.added += 1;
        }
        report
    }
}

impl Default for CrawlQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// A small, separate queue for link-liveness checks (see
/// `pipeline::is_reachable`/`pipeline::verify_and_prune_if_dead`), fed by
/// `POST /api/link-check` when a searcher clicks through to a result.
///
/// Deliberately kept apart from `CrawlQueue` rather than tagging entries in
/// it: a verify job targets a URL that's already indexed, which is exactly
/// what `CrawlQueue`'s seen-list exists to exclude, and a verify job is
/// cheap (one `HEAD` request) rather than `CrawlQueue`'s
/// per-domain-concurrency, LLM-cost-bound scheduling. Drained by the same
/// crawler bot tick (`crawler::bot::run`), a handful of URLs per tick, so
/// pacing comes for free.
pub struct VerifyQueue {
    pending: Mutex<VecDeque<String>>,
    /// Membership set mirroring `pending`, so `enqueue` can reject a URL
    /// that's already waiting to be checked in O(1) - this is what makes
    /// repeatedly clicking (or otherwise hammering `/api/link-check` for)
    /// the same URL a no-op instead of growing the queue without bound.
    queued: Mutex<HashSet<String>>,
}

impl VerifyQueue {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
            queued: Mutex::new(HashSet::new()),
        }
    }

    /// Queue a URL for a liveness check, unless one is already pending for
    /// it.
    pub fn enqueue(&self, url: &str) {
        let mut queued = self.queued.lock().unwrap();
        if queued.len() >= MAX_VERIFY_QUEUE_SIZE || !queued.insert(url.to_string()) {
            return;
        }
        self.pending.lock().unwrap().push_back(url.to_string());
    }

    /// Pop up to `max` URLs to check this tick, FIFO.
    pub fn dequeue_batch(&self, max: usize) -> Vec<String> {
        let mut pending = self.pending.lock().unwrap();
        let mut queued = self.queued.lock().unwrap();
        let mut batch = Vec::with_capacity(max);
        while batch.len() < max {
            let Some(url) = pending.pop_front() else { break };
            queued.remove(&url);
            batch.push(url);
        }
        batch
    }

    pub fn len(&self) -> usize {
        self.pending.lock().unwrap().len()
    }
}

impl Default for VerifyQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// A small, separate queue for admin-prioritized seeds (see
/// `Settings::priority_seed_mode`) and, depending on that mode, links
/// discovered while crawling them.
///
/// Deliberately kept apart from `CrawlQueue` rather than tagging entries
/// in it: prioritization here means "always drain this queue completely
/// before touching the regular one at all," which is a different
/// scheduling model from `CrawlQueue`'s per-domain-fairness dequeue - and
/// keeping them separate is what guarantees the regular queue's own
/// contents and order are never touched while a priority crawl is in
/// progress, exactly as `Settings::priority_seed_mode` promises.
pub struct PriorityQueue {
    pending: Mutex<VecDeque<String>>,
    /// Membership set mirroring `pending` - `enqueue` uses this to reject
    /// a URL that's already pending in O(1), so a link discovered on
    /// multiple prioritized pages only ever gets one entry.
    queued: Mutex<HashSet<String>>,
}

impl PriorityQueue {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
            queued: Mutex::new(HashSet::new()),
        }
    }

    /// Queue a URL for prioritized crawling, unless it's already pending
    /// here or already seen by the regular queue (i.e. already indexed or
    /// otherwise handled) - mirrors the seen-check `CrawlQueue::enqueue_links`
    /// does internally, since this is a substitute for that path, not an
    /// addition to it. Respects `max_size` (see `Settings::max_queue_size`)
    /// as a hard memory bound, but never `Settings::max_queue_domains` - a
    /// priority crawl is a deliberate admin override, same reasoning as
    /// `seed`/`force_seed`. Returns whether the URL was actually added.
    pub fn enqueue(&self, url: &str, crawl_queue: &CrawlQueue, max_size: usize, non_html_extensions: &[String]) -> bool {
        if crate::preprocessing::links::has_non_html_extension(url, non_html_extensions) {
            return false;
        }
        if crawl_queue.is_seen(url) {
            return false;
        }
        let mut queued = self.queued.lock().unwrap();
        if queued.len() >= max_size.max(1) || !queued.insert(url.to_string()) {
            return false;
        }
        self.pending.lock().unwrap().push_back(url.to_string());
        true
    }

    /// Pop up to `max` URLs to crawl this tick. FIFO, unless `random_order`
    /// (mirroring `Settings::random_order`, reused here rather than adding
    /// a second setting just for this queue's own order).
    pub fn dequeue_batch(&self, max: usize, random_order: bool) -> Vec<String> {
        let mut pending = self.pending.lock().unwrap();
        let mut queued = self.queued.lock().unwrap();
        if max == 0 {
            return Vec::new();
        }

        if random_order {
            use rand::seq::SliceRandom;
            let mut rng = rand::thread_rng();
            let mut items: Vec<String> = pending.drain(..).collect();
            items.shuffle(&mut rng);
            let split = max.min(items.len());
            let selected: Vec<String> = items[..split].to_vec();
            for url in &selected {
                queued.remove(url);
            }
            *pending = items[split..].iter().cloned().collect();
            selected
        } else {
            let mut batch = Vec::with_capacity(max);
            while batch.len() < max {
                let Some(url) = pending.pop_front() else { break };
                queued.remove(&url);
                batch.push(url);
            }
            batch
        }
    }

    pub fn len(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    /// Remove any pending entries whose URL contains `pattern` as a
    /// case-insensitive substring - same matching `crawler::is_excluded`
    /// uses, and the same reasoning as `CrawlQueue::remove_matching`: a
    /// freshly-added exclusion should purge what's already queued here too,
    /// not just block future entries. Returns how many were removed.
    pub fn remove_matching(&self, pattern: &str) -> usize {
        let pattern_lower = pattern.to_lowercase();
        let mut pending = self.pending.lock().unwrap();
        let mut queued = self.queued.lock().unwrap();
        let before = pending.len();
        pending.retain(|url| {
            let keep = !url.to_lowercase().contains(&pattern_lower);
            if !keep {
                queued.remove(url);
            }
            keep
        });
        before - pending.len()
    }

    /// Reset to empty - used alongside wiping the index, same reasoning as
    /// `CrawlQueue::clear`.
    pub fn clear(&self) {
        self.pending.lock().unwrap().clear();
        self.queued.lock().unwrap().clear();
    }
}

impl Default for PriorityQueue {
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

    fn default_extensions() -> Vec<String> {
        crate::preprocessing::links::DEFAULT_NON_HTML_EXTENSIONS
            .iter()
            .map(|s| s.to_string())
            .collect()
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

        queue.enqueue_links(&internal, &external, CrawlScope::Internal, 10_000, 0);
        assert_eq!(queue.queue_len(), 1);
        assert_eq!(queue.dequeue().as_deref(), Some("https://a.com/1"));

        queue.enqueue_links(&internal, &external, CrawlScope::External, 10_000, 0);
        assert_eq!(queue.queue_len(), 1);
        assert_eq!(queue.dequeue().as_deref(), Some("https://b.com/1"));

        queue.enqueue_links(&internal, &external, CrawlScope::Both, 10_000, 0);
        assert_eq!(queue.queue_len(), 2);
    }

    #[test]
    fn skips_seen_and_duplicate_urls() {
        let queue = CrawlQueue::new();
        let internal = strings(&["https://a.com/1", "https://a.com/2"]);

        queue.mark_seen("https://a.com/1");
        queue.enqueue_links(&internal, &[], CrawlScope::Internal, 10_000, 0);
        assert_eq!(queue.queue_len(), 1);

        // Enqueueing the same batch again should not duplicate the pending entry.
        queue.enqueue_links(&internal, &[], CrawlScope::Internal, 10_000, 0);
        assert_eq!(queue.queue_len(), 1);
    }

    #[test]
    fn enqueue_links_reports_drops_when_the_size_cap_is_hit() {
        let queue = CrawlQueue::new();
        let internal = strings(&["https://a.com/1", "https://a.com/2", "https://a.com/3"]);

        let report = queue.enqueue_links(&internal, &[], CrawlScope::Internal, 2, 0);
        assert_eq!(report.added, 2);
        assert_eq!(report.dropped_queue_full, 1);
        assert_eq!(report.dropped_domain_cap, 0);
        assert_eq!(queue.queue_len(), 2);
    }

    #[test]
    fn enqueue_links_collects_the_urls_dropped_for_queue_full() {
        let queue = CrawlQueue::new();
        let internal = strings(&["https://a.com/1", "https://a.com/2", "https://a.com/3"]);

        let report = queue.enqueue_links(&internal, &[], CrawlScope::Internal, 2, 0);
        assert_eq!(report.dropped_queue_full_urls, vec!["https://a.com/3".to_string()]);
    }

    #[test]
    fn enqueue_links_does_not_count_an_already_queued_duplicate_as_a_queue_full_drop() {
        let queue = CrawlQueue::new();
        // Queue is already exactly at the cap with a.com/1 - re-offering it
        // alongside a genuinely new URL should not count a.com/1 as a
        // queue-full drop (it was never going to be added either way,
        // regardless of capacity), only the new one.
        queue.enqueue_links(&strings(&["https://a.com/1"]), &[], CrawlScope::Internal, 1, 0);

        let report = queue.enqueue_links(
            &strings(&["https://a.com/1", "https://b.com/1"]),
            &[],
            CrawlScope::Internal,
            1,
            0,
        );
        assert_eq!(report.dropped_queue_full, 1);
        assert_eq!(report.dropped_queue_full_urls, vec!["https://b.com/1".to_string()]);
    }

    #[test]
    fn enqueue_links_admits_more_links_from_a_domain_already_in_the_queue_past_the_domain_cap() {
        let queue = CrawlQueue::new();
        let first = strings(&["https://a.com/1"]);
        queue.enqueue_links(&first, &[], CrawlScope::Internal, 10_000, 1);

        // b.com is a brand new domain and the cap (1) is already reached -
        // it should be rejected, while more a.com links (already
        // represented) should still be admitted freely.
        let more = strings(&["https://a.com/2", "https://b.com/1"]);
        let report = queue.enqueue_links(&more, &[], CrawlScope::Internal, 10_000, 1);
        assert_eq!(report.added, 1);
        assert_eq!(report.dropped_domain_cap, 1);
        assert_eq!(queue.queue_len(), 2);
    }

    #[test]
    fn enqueue_links_domain_cap_of_zero_means_unlimited() {
        let queue = CrawlQueue::new();
        let urls = strings(&["https://a.com/1", "https://b.com/1", "https://c.com/1"]);
        let report = queue.enqueue_links(&urls, &[], CrawlScope::Internal, 10_000, 0);
        assert_eq!(report.added, 3);
        assert_eq!(report.dropped_domain_cap, 0);
    }

    #[test]
    fn seed_queues_urls_ignoring_scope() {
        let queue = CrawlQueue::new();
        let urls = strings(&["https://a.com/1", "https://b.com/2"]);

        assert_eq!(queue.seed(&urls, 10_000, &default_extensions()).added, 2);
        assert_eq!(queue.queue_len(), 2);
        assert_eq!(queue.dequeue().as_deref(), Some("https://a.com/1"));
        assert_eq!(queue.dequeue().as_deref(), Some("https://b.com/2"));
    }

    #[test]
    fn seed_skips_seen_and_already_queued_including_within_the_same_batch() {
        let queue = CrawlQueue::new();
        queue.mark_seen("https://a.com/1");

        let urls = strings(&["https://a.com/1", "https://a.com/2", "https://a.com/2"]);
        assert_eq!(queue.seed(&urls, 10_000, &default_extensions()).added, 1);
        assert_eq!(queue.queue_len(), 1);
    }

    #[test]
    fn force_seed_bypasses_seen_but_not_already_queued() {
        let queue = CrawlQueue::new();
        queue.mark_seen("https://a.com/1");

        let urls = strings(&["https://a.com/1", "https://a.com/2", "https://a.com/2"]);
        assert_eq!(queue.force_seed(&urls, 10_000, &default_extensions()).added, 2);
        assert_eq!(queue.queue_len(), 2);
        assert!(!queue.is_seen("https://a.com/1"));
    }

    #[test]
    fn seed_skips_non_html_extensions() {
        let queue = CrawlQueue::new();
        let urls = strings(&["https://a.com/paper.pdf", "https://a.com/real-page"]);
        assert_eq!(queue.seed(&urls, 10_000, &default_extensions()).added, 1);
        assert_eq!(queue.dequeue().as_deref(), Some("https://a.com/real-page"));
    }

    #[test]
    fn force_seed_skips_non_html_extensions_and_leaves_their_seen_state_untouched() {
        let queue = CrawlQueue::new();
        queue.mark_seen("https://a.com/paper.pdf");

        let urls = strings(&["https://a.com/paper.pdf", "https://a.com/real-page"]);
        assert_eq!(queue.force_seed(&urls, 10_000, &default_extensions()).added, 1);
        assert_eq!(queue.queue_len(), 1);
        assert!(queue.is_seen("https://a.com/paper.pdf"));
    }

    #[test]
    fn dequeue_batch_with_max_one_matches_plain_dequeue() {
        let queue = CrawlQueue::new();
        let urls = strings(&["https://a.com/1", "https://a.com/2", "https://b.com/1"]);
        queue.seed(&urls, 10_000, &default_extensions());

        let batch = queue.dequeue_batch_distinct_domains(1);
        assert_eq!(batch, vec!["https://a.com/1".to_string()]);
        assert_eq!(queue.queue_len(), 2);
    }

    #[test]
    fn dequeue_batch_picks_one_url_per_distinct_domain() {
        let queue = CrawlQueue::new();
        let urls = strings(&[
            "https://a.com/1",
            "https://a.com/2",
            "https://b.com/1",
            "https://c.com/1",
        ]);
        queue.seed(&urls, 10_000, &default_extensions());

        let batch = queue.dequeue_batch_distinct_domains(2);
        assert_eq!(batch, vec!["https://a.com/1".to_string(), "https://b.com/1".to_string()]);
        // a.com/2 stayed behind (same-domain dup this round), c.com/1 stayed
        // behind (past the max), both preserved for next time.
        assert_eq!(queue.queue_len(), 2);
        assert_eq!(queue.dequeue().as_deref(), Some("https://a.com/2"));
        assert_eq!(queue.dequeue().as_deref(), Some("https://c.com/1"));
    }

    #[test]
    fn dequeue_batch_returns_fewer_than_max_when_queue_is_short() {
        let queue = CrawlQueue::new();
        queue.seed(&strings(&["https://a.com/1"]), 10_000, &default_extensions());

        assert_eq!(queue.dequeue_batch_distinct_domains(5).len(), 1);
        assert_eq!(queue.queue_len(), 0);
    }

    #[test]
    fn dequeue_batch_fills_to_max_with_same_domain_when_diversity_is_exhausted() {
        // A single-domain deep crawl (e.g. indexing one site via its
        // sitemap) should still use the full configured concurrency,
        // not silently cap out at one URL per tick just because there's
        // only one domain in the queue.
        let queue = CrawlQueue::new();
        queue.seed(&strings(&[
            "https://a.com/1",
            "https://a.com/2",
            "https://a.com/3",
            "https://a.com/4",
        ]), 10_000, &default_extensions());

        let batch = queue.dequeue_batch_distinct_domains(4);
        assert_eq!(batch.len(), 4);
        assert_eq!(queue.queue_len(), 0);
    }

    #[test]
    fn dequeue_batch_fills_to_max_across_mixed_diversity() {
        // 2 distinct domains but max=4 - diversity alone only reaches 2,
        // the rest should be filled from whichever domain has more queued.
        let queue = CrawlQueue::new();
        queue.seed(&strings(&[
            "https://a.com/1",
            "https://a.com/2",
            "https://a.com/3",
            "https://b.com/1",
        ]), 10_000, &default_extensions());

        let batch = queue.dequeue_batch_distinct_domains(4);
        assert_eq!(batch.len(), 4);
        assert_eq!(queue.queue_len(), 0);
    }

    #[test]
    fn dequeue_batch_random_picks_one_url_per_distinct_domain_and_preserves_the_rest() {
        let queue = CrawlQueue::new();
        let urls = strings(&[
            "https://a.com/1",
            "https://a.com/2",
            "https://b.com/1",
            "https://c.com/1",
        ]);
        queue.seed(&urls, 10_000, &default_extensions());

        let batch = queue.dequeue_batch_random_distinct_domains(2);
        assert_eq!(batch.len(), 2);
        let hosts: HashSet<String> = batch
            .iter()
            .map(|u| url::Url::parse(u).unwrap().host_str().unwrap().to_string())
            .collect();
        assert_eq!(hosts.len(), 2, "each selected URL should be from a distinct domain");
        assert_eq!(queue.queue_len(), 2);
    }

    #[test]
    fn dequeue_batch_random_fills_to_max_with_same_domain_when_diversity_is_exhausted() {
        let queue = CrawlQueue::new();
        queue.seed(&strings(&[
            "https://a.com/1",
            "https://a.com/2",
            "https://a.com/3",
            "https://a.com/4",
        ]), 10_000, &default_extensions());

        let batch = queue.dequeue_batch_random_distinct_domains(4);
        assert_eq!(batch.len(), 4);
        assert_eq!(queue.queue_len(), 0);
    }

    #[test]
    fn dequeue_batch_random_with_max_zero_or_empty_queue_returns_nothing() {
        let queue = CrawlQueue::new();
        assert_eq!(queue.dequeue_batch_random_distinct_domains(3), Vec::<String>::new());

        queue.seed(&strings(&["https://a.com/1"]), 10_000, &default_extensions());
        assert_eq!(queue.dequeue_batch_random_distinct_domains(0), Vec::<String>::new());
        assert_eq!(queue.queue_len(), 1);
    }

    #[test]
    fn dequeue_batch_dispatches_to_random_or_fifo_by_flag() {
        let queue = CrawlQueue::new();
        queue.seed(&strings(&["https://a.com/1", "https://b.com/1"]), 10_000, &default_extensions());

        assert_eq!(queue.dequeue_batch(1, false), vec!["https://a.com/1".to_string()]);
        assert_eq!(queue.dequeue_batch(1, true).len(), 1);
    }

    #[test]
    fn verify_queue_dedupes_pending_urls() {
        let queue = VerifyQueue::new();
        queue.enqueue("https://a.com/1");
        queue.enqueue("https://a.com/1");
        queue.enqueue("https://a.com/1");
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn verify_queue_dequeue_batch_is_fifo_and_capped() {
        let queue = VerifyQueue::new();
        queue.enqueue("https://a.com/1");
        queue.enqueue("https://a.com/2");
        queue.enqueue("https://a.com/3");

        let batch = queue.dequeue_batch(2);
        assert_eq!(batch, vec!["https://a.com/1".to_string(), "https://a.com/2".to_string()]);
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn verify_queue_allows_re_enqueue_after_dequeue() {
        let queue = VerifyQueue::new();
        queue.enqueue("https://a.com/1");
        queue.dequeue_batch(1);
        queue.enqueue("https://a.com/1");
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn priority_queue_dedupes_pending_urls() {
        let crawl_queue = CrawlQueue::new();
        let priority_queue = PriorityQueue::new();
        priority_queue.enqueue("https://a.com/1", &crawl_queue, 10_000, &default_extensions());
        priority_queue.enqueue("https://a.com/1", &crawl_queue, 10_000, &default_extensions());
        assert_eq!(priority_queue.len(), 1);
    }

    #[test]
    fn priority_queue_skips_already_seen_urls() {
        let crawl_queue = CrawlQueue::new();
        crawl_queue.mark_seen("https://a.com/1");
        let priority_queue = PriorityQueue::new();
        priority_queue.enqueue("https://a.com/1", &crawl_queue, 10_000, &default_extensions());
        assert_eq!(priority_queue.len(), 0);
    }

    #[test]
    fn priority_queue_skips_non_html_extensions() {
        let crawl_queue = CrawlQueue::new();
        let priority_queue = PriorityQueue::new();
        priority_queue.enqueue("https://a.com/paper.pdf", &crawl_queue, 10_000, &default_extensions());
        assert_eq!(priority_queue.len(), 0);
    }

    #[test]
    fn priority_queue_dequeue_batch_is_fifo_and_capped() {
        let crawl_queue = CrawlQueue::new();
        let priority_queue = PriorityQueue::new();
        priority_queue.enqueue("https://a.com/1", &crawl_queue, 10_000, &default_extensions());
        priority_queue.enqueue("https://a.com/2", &crawl_queue, 10_000, &default_extensions());
        priority_queue.enqueue("https://a.com/3", &crawl_queue, 10_000, &default_extensions());

        let batch = priority_queue.dequeue_batch(2, false);
        assert_eq!(batch, vec!["https://a.com/1".to_string(), "https://a.com/2".to_string()]);
        assert_eq!(priority_queue.len(), 1);
    }

    #[test]
    fn priority_queue_random_dequeue_batch_returns_requested_count() {
        let crawl_queue = CrawlQueue::new();
        let priority_queue = PriorityQueue::new();
        priority_queue.enqueue("https://a.com/1", &crawl_queue, 10_000, &default_extensions());
        priority_queue.enqueue("https://a.com/2", &crawl_queue, 10_000, &default_extensions());
        priority_queue.enqueue("https://a.com/3", &crawl_queue, 10_000, &default_extensions());

        let batch = priority_queue.dequeue_batch(2, true);
        assert_eq!(batch.len(), 2);
        assert_eq!(priority_queue.len(), 1);
    }

    #[test]
    fn priority_queue_clear_empties_pending_and_allows_re_enqueue() {
        let crawl_queue = CrawlQueue::new();
        let priority_queue = PriorityQueue::new();
        priority_queue.enqueue("https://a.com/1", &crawl_queue, 10_000, &default_extensions());
        priority_queue.clear();
        assert_eq!(priority_queue.len(), 0);
        priority_queue.enqueue("https://a.com/1", &crawl_queue, 10_000, &default_extensions());
        assert_eq!(priority_queue.len(), 1);
    }

    #[test]
    fn clear_seen_allows_a_url_to_be_prioritized_again() {
        let crawl_queue = CrawlQueue::new();
        crawl_queue.mark_seen("https://a.com/1");
        let priority_queue = PriorityQueue::new();
        priority_queue.enqueue("https://a.com/1", &crawl_queue, 10_000, &default_extensions());
        assert_eq!(priority_queue.len(), 0);

        crawl_queue.clear_seen("https://a.com/1");
        priority_queue.enqueue("https://a.com/1", &crawl_queue, 10_000, &default_extensions());
        assert_eq!(priority_queue.len(), 1);
    }

    #[test]
    fn pause_and_resume_toggle_is_paused() {
        let queue = CrawlQueue::new();
        assert!(!queue.is_paused());
        queue.pause();
        assert!(queue.is_paused());
        queue.resume();
        assert!(!queue.is_paused());
    }

    #[test]
    fn set_at_index_limit_returns_the_previous_value_and_updates_is_at_index_limit() {
        let queue = CrawlQueue::new();
        assert!(!queue.is_at_index_limit());

        // First transition into the limited state: previous value was false.
        assert!(!queue.set_at_index_limit(true));
        assert!(queue.is_at_index_limit());

        // Staying in the limited state: previous value is now true, so a
        // caller can tell this isn't a fresh transition worth logging again.
        assert!(queue.set_at_index_limit(true));
        assert!(queue.is_at_index_limit());

        // Clearing it: previous value was true.
        assert!(queue.set_at_index_limit(false));
        assert!(!queue.is_at_index_limit());
    }

    #[test]
    fn set_at_budget_limit_returns_the_previous_value_and_updates_is_at_budget_limit_independently_of_index_limit() {
        let queue = CrawlQueue::new();
        assert!(!queue.is_at_budget_limit());

        assert!(!queue.set_at_budget_limit(true));
        assert!(queue.is_at_budget_limit());
        // The two caps are tracked independently - hitting one doesn't
        // imply the other.
        assert!(!queue.is_at_index_limit());

        assert!(queue.set_at_budget_limit(false));
        assert!(!queue.is_at_budget_limit());
    }

    #[test]
    fn set_at_daily_budget_limit_returns_the_previous_value_and_is_independent_of_the_other_two_caps() {
        let queue = CrawlQueue::new();
        assert!(!queue.is_at_daily_budget_limit());

        assert!(!queue.set_at_daily_budget_limit(true));
        assert!(queue.is_at_daily_budget_limit());
        assert!(!queue.is_at_index_limit());
        assert!(!queue.is_at_budget_limit());

        assert!(queue.set_at_daily_budget_limit(false));
        assert!(!queue.is_at_daily_budget_limit());
    }

    #[test]
    fn remove_domain_purges_only_matching_pending_urls() {
        let queue = CrawlQueue::new();
        queue.seed(&strings(&["https://a.com/1", "https://a.com/2", "https://b.com/1"]), 10_000, &default_extensions());

        assert_eq!(queue.remove_domain("a.com"), 2);
        assert_eq!(queue.queue_len(), 1);
        assert_eq!(queue.dequeue().as_deref(), Some("https://b.com/1"));
    }

    #[test]
    fn remove_domain_is_case_insensitive_and_returns_zero_for_no_match() {
        let queue = CrawlQueue::new();
        queue.seed(&strings(&["https://A.com/1"]), 10_000, &default_extensions());

        assert_eq!(queue.remove_domain("a.COM"), 1);
        assert_eq!(queue.remove_domain("c.com"), 0);
    }

    #[test]
    fn remove_matching_purges_only_urls_containing_the_pattern() {
        let queue = CrawlQueue::new();
        queue.seed(&strings(&[
            "https://shortform.com/best-books/genre/business",
            "https://shortform.com/best-books/genre/career",
            "https://shortform.com/blog/some-article",
        ]), 10_000, &default_extensions());

        assert_eq!(queue.remove_matching("best-books/genre"), 2);
        assert_eq!(queue.queue_len(), 1);
        assert_eq!(queue.dequeue().as_deref(), Some("https://shortform.com/blog/some-article"));
    }

    #[test]
    fn remove_matching_is_case_insensitive_and_returns_zero_for_no_match() {
        let queue = CrawlQueue::new();
        queue.seed(&strings(&["https://example.com/Best-Books/Genre/x"]), 10_000, &default_extensions());

        assert_eq!(queue.remove_matching("best-books/genre"), 1);
        assert_eq!(queue.remove_matching("nope"), 0);
    }

    #[test]
    fn remove_urls_purges_only_the_listed_urls() {
        let queue = CrawlQueue::new();
        queue.seed(&strings(&["https://a.com/1", "https://a.com/2", "https://b.com/1"]), 10_000, &default_extensions());

        let removed = queue.remove_urls(&strings(&["https://a.com/1", "https://nope.com/x"]));
        assert_eq!(removed, 1);
        assert_eq!(queue.queue_len(), 2);
        assert_eq!(queue.dequeue().as_deref(), Some("https://a.com/2"));
    }

    #[test]
    fn dequeue_is_fifo_and_empties() {
        let queue = CrawlQueue::new();
        let internal = strings(&["https://a.com/1", "https://a.com/2"]);
        queue.enqueue_links(&internal, &[], CrawlScope::Internal, 10_000, 0);

        assert_eq!(queue.dequeue().as_deref(), Some("https://a.com/1"));
        assert_eq!(queue.dequeue().as_deref(), Some("https://a.com/2"));
        assert_eq!(queue.dequeue(), None);
    }
}
