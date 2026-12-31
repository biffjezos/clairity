//! Background crawler bot.
//!
//! Periodically pops one URL off the crawl queue, runs it through the same
//! analysis pipeline as `/analyze`, stores the result, and enqueues newly
//! discovered links. Intended to be spawned as a background tokio task.

use std::sync::atomic::Ordering;
use std::time::Duration;

use scraper::{Html, Selector};

use crate::api::SharedState;
use crate::config::CrawlScope;
use crate::db::{Store, StoredPage};
use crate::models::{AnalysisConfig, Document, DocumentAnalysis};
use crate::pipeline;
use crate::prompt::PromptBuilder;

/// Read the declared language from the document's root <html lang="...">
/// attribute. This deliberately does not guess from prose: the opt-in
/// pre-analysis gate is based only on publisher-supplied HTML metadata.
fn declared_html_language(html: &str) -> Option<String> {
    let document = Html::parse_document(html);
    let selector = Selector::parse("html").ok()?;
    document.select(&selector).next()?.value().attr("lang")
        .map(str::trim).filter(|lang| !lang.is_empty()).map(str::to_ascii_lowercase)
}

/// A base allow-list code (en) accepts regional variants (en-US); a
/// region-specific entry requires an exact tag.
fn html_language_matches(declared: &str, allowed: &str) -> bool {
    let declared = declared.trim().to_ascii_lowercase();
    let allowed = allowed.trim().to_ascii_lowercase();
    declared == allowed || (!allowed.contains('-') &&
        declared.strip_prefix(&allowed).is_some_and(|suffix| suffix.starts_with('-')))
}

/// Max link-liveness checks (see `pipeline::verify_and_prune_if_dead`)
/// processed per crawler tick. Small and fixed - unlike crawling, a verify
/// job costs one `HEAD` request, not an LLM call, so it doesn't need to be
/// tied to `max_concurrent_domains`.
const VERIFY_BATCH_SIZE: usize = 5;

/// How often (in crawler ticks) to run link-only garbage collection (see
/// `Settings::link_only_retention_days`/`link_only_max_count`,
/// `run_link_only_gc`). Deliberately not every tick: the candidate query
/// costs one document read per current `link_only` page in the worst case
/// (see `Store::link_only_gc_candidates`), and stub churn is slow enough
/// (day-scale retention) that running this at tick granularity would be
/// needless overhead for zero practical benefit.
const LINK_ONLY_GC_TICK_INTERVAL: u64 = 20;

/// Max `link_only` stubs revisited (see `Settings::revisit_link_only_before_gc`)
/// per GC run rather than deleted outright. Bounded deliberately: with
/// `random_order` dequeueing, an old link can otherwise starve in a large
/// queue forever, so revisiting the *oldest* stubs before they'd be deleted
/// gives them one deliberate chance - but reviving every candidate every GC
/// run would turn "garbage collection" into "re-crawl the entire
/// link-only backlog," defeating the point of having a cap at all.
const LINK_ONLY_REVISIT_CAP: usize = 20;

/// Build a provider request ID that can be traced back to its durable batch job.
/// Anthropic only reveals request custom IDs in results after a batch ends.
fn batch_request_custom_id(job_key: &str, page_index: usize) -> String {
    format!("{}-p{:05}", job_key, page_index)
}

/// Return only provider batches carrying an exact Clairity job-key match.
/// Similar timestamps, models, and request counts are not sufficient evidence:
/// guessing here could attach the wrong paid provider job to a durable payload.
fn provider_batches_matching_job<'a>(
    provider_batches: &'a [crate::llm::ProviderBatch],
    job_key: &str,
) -> Vec<&'a crate::llm::ProviderBatch> {
    provider_batches
        .iter()
        .filter(|batch| {
            batch.metadata.as_ref()
                .and_then(|metadata| metadata.get("clairity_job_key"))
                .and_then(serde_json::Value::as_str)
                == Some(job_key)
        })
        .collect()
}

/// A provider batch is safe to attach only when exactly one candidate matches.
/// The error carries the count so callers can distinguish missing from
/// ambiguous correlation without ever selecting an arbitrary candidate.
fn unique_provider_batch_id(ids: &[String]) -> Result<&str, usize> {
    match ids {
        [id] => Ok(id.as_str()),
        _ => Err(ids.len()),
    }
}

/// Anthropic's list/retrieve representations do not expose request custom
/// IDs or caller metadata until a batch ends. Only ended batches have a
/// results JSONL that can establish ownership; never use timestamps, request
/// counts, or status alone to associate an in-progress batch with a job.
fn anthropic_batches_with_results<'a>(
    provider_batches: &'a [crate::llm::ProviderBatch],
) -> impl Iterator<Item = &'a crate::llm::ProviderBatch> {
    provider_batches.iter().filter(|batch| batch.status == "ended")
}

/// Match a completed Anthropic batch to a durable job using the request
/// custom IDs embedded at submission. Require the exact job-key prefix and a
/// numeric page suffix; approximate/prefix-only matches are not safe.
fn anthropic_results_match_job(custom_ids: &[String], job_key: &str) -> bool {
    let prefix = format!("{}-p", job_key);
    custom_ids.iter().any(|custom_id| {
        custom_id.strip_prefix(&prefix)
            .map(|suffix| suffix.len() >= 5 && suffix.bytes().all(|b| b.is_ascii_digit()))
            .unwrap_or(false)
    })
}

/// Return provider batches carrying a Clairity job key that has no durable
/// MongoDB record. Only explicit provider metadata is considered; timestamps,
/// models, and request counts are not safe identifiers.
fn provider_batches_without_durable_job<'a>(
    provider_batches: &'a [crate::llm::ProviderBatch],
    durable_job_keys: &std::collections::HashSet<String>,
) -> Vec<&'a crate::llm::ProviderBatch> {
    provider_batches
        .iter()
        .filter(|batch| {
            let key = batch.metadata.as_ref()
                .and_then(|metadata| metadata.get("clairity_job_key"))
                .and_then(serde_json::Value::as_str);
            key.map(|key| !durable_job_keys.contains(key)).unwrap_or(false)
        })
        .collect()
}

/// Recover provider-accepted submissions whose IDs were lost before MongoDB
/// could be updated. OpenAI and Mistral expose batch metadata in list APIs;
/// Anthropic's Messages Batches API does not expose caller metadata, so its
/// ambiguous submissions remain safely quarantined rather than guessed.
/// Select the provider that actually owns crawler batch work. A custom primary
/// backend is an explicit deployment-wide choice: never let an optional
/// LLM_INDEX_* config cause batch recovery, polling, or submission to inspect
/// a different provider's inventory.
fn batch_backend_config<'a>(
    primary: Option<&'a crate::config::LlmConfig>,
    index: Option<&'a crate::config::LlmConfig>,
) -> Option<&'a crate::config::LlmConfig> {
    if primary.is_some_and(|config| config.backend_type == crate::llm::BackendType::Custom) {
        primary
    } else {
        index.or(primary)
    }
}

#[cfg(test)]
mod batch_backend_config_tests {
    use super::*;

    fn config(backend_type: crate::llm::BackendType) -> crate::config::LlmConfig {
        crate::config::LlmConfig {
            backend_type,
            api_key: "test".to_string(),
            model: "test-model".to_string(),
            timeout: 30,
        }
    }

    #[test]
    fn custom_primary_backend_wins_over_optional_index_backend() {
        let primary = config(crate::llm::BackendType::Custom);
        let index = config(crate::llm::BackendType::OpenAI);
        let selected = batch_backend_config(Some(&primary), Some(&index)).unwrap();
        assert_eq!(selected.backend_type, crate::llm::BackendType::Custom);
    }

    #[test]
    fn non_custom_primary_keeps_explicit_index_backend() {
        let primary = config(crate::llm::BackendType::OpenAI);
        let index = config(crate::llm::BackendType::Mistral);
        let selected = batch_backend_config(Some(&primary), Some(&index)).unwrap();
        assert_eq!(selected.backend_type, crate::llm::BackendType::Mistral);
    }
}

async fn reconcile_unresolved_batch_jobs(state: &SharedState, db: &Store) {
    let Some(llm_config) = batch_backend_config(state.config.llm.as_ref(), state.config.llm_index.as_ref()) else {
        match db.load_unresolved_batch_job_keys().await {
            Ok(keys) if !keys.is_empty() => tracing::warn!("{} unresolved LLM batch job(s) cannot be reconciled: no LLM backend configured", keys.len()),
            Err(e) => tracing::error!("Failed to load unresolved LLM batch jobs: {}", e),
            _ => {}
        }
        return;
    };
    let backend = match crate::llm::create_backend(llm_config).await {
        Ok(backend) => backend,
        Err(e) => {
            tracing::warn!("Could not create LLM backend for batch reconciliation: {}", e);
            return;
        }
    };
    reconcile_unresolved_batch_jobs_with_backend(db, backend.as_ref(), |kind, message, detail| {
        state.events.push(kind, message, detail);
    }).await;
}

/// Reconcile durable submissions against a provider inventory. Kept separate
/// from backend construction so tests can exercise provider acceptance followed
/// by a lost local batch ID and startup recovery with a deterministic backend.
async fn reconcile_unresolved_batch_jobs_with_backend<F>(
    db: &Store,
    backend: &dyn crate::llm::LlmBackend,
    mut emit: F,
)
where
    F: FnMut(&str, &str, Option<String>),
{

    let unresolved = match db.load_unresolved_batch_job_keys().await {
        Ok(keys) => keys,
        Err(e) => {
            tracing::error!("Failed to load unresolved LLM batch jobs: {}", e);
            return;
        }
    };
    // Provider inventory must run even when MongoDB has no unresolved
    // submissions: otherwise a provider-side Clairity batch whose Mongo
    // record was deleted is invisible unless some unrelated job is also
    // stuck in "submitting".
    let provider_batches = match backend.list_batches().await {
        Ok(batches) => batches,
        Err(e) => {
            tracing::warn!("Could not list provider batches for reconciliation: {}", e);
            return;
        }
    };

    // Detect provider-side Clairity batches whose durable MongoDB record has
    // disappeared. This is possible only for providers that return the
    // caller-supplied correlation metadata (currently OpenAI and Mistral).
    // Never infer ownership from approximate timestamps or request counts.
    match db.load_all_batch_job_keys().await {
        Ok(keys) => {
            let durable_keys: std::collections::HashSet<String> = keys.into_iter().collect();
            for batch in provider_batches_without_durable_job(&provider_batches, &durable_keys) {
                let key = batch.metadata.as_ref()
                    .and_then(|metadata| metadata.get("clairity_job_key"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                tracing::error!(
                    "Provider batch {} references missing durable Clairity job {}",
                    batch.id, key
                );
                emit(
                    "(batch)",
                    "provider batch missing MongoDB record",
                    Some(format!("provider batch {} references missing job {}", batch.id, key)),
                );
            }
        }
        Err(e) => tracing::error!("Could not inventory durable batch jobs for orphan detection: {}", e),
    }

    // Anthropic does not expose custom IDs while a batch is processing, but
    // completed batches expose them in the results JSONL. Cache each result
    // inventory so multiple unresolved jobs don't download the same file.
    let mut anthropic_result_ids: std::collections::HashMap<String, Option<Vec<String>>> =
        std::collections::HashMap::new();

    for job_key in unresolved {
        let metadata_matches = provider_batches_matching_job(&provider_batches, &job_key);
        let mut matching_batch_ids: Vec<String> =
            metadata_matches.iter().map(|batch| batch.id.clone()).collect();
        let mut result_inventory_incomplete = false;

        if matching_batch_ids.is_empty()
            && matches!(backend.backend_type(), crate::llm::BackendType::Anthropic)
        {
            for batch in anthropic_batches_with_results(&provider_batches) {
                if !anthropic_result_ids.contains_key(&batch.id) {
                    let ids = match backend.fetch_batch_results(&batch.id).await {
                        Ok(results) => Some(results.into_iter().map(|result| result.custom_id).collect()),
                        Err(e) => {
                            tracing::warn!(
                                "Could not inspect completed Anthropic batch {} during reconciliation: {}",
                                batch.id, e
                            );
                            None
                        }
                    };
                    anthropic_result_ids.insert(batch.id.clone(), ids);
                }

                match anthropic_result_ids.get(&batch.id) {
                    Some(Some(ids)) if anthropic_results_match_job(ids, &job_key) => {
                        matching_batch_ids.push(batch.id.clone());
                    }
                    Some(None) => result_inventory_incomplete = true,
                    _ => {}
                }
            }
        }

        match unique_provider_batch_id(&matching_batch_ids) {
            Ok(batch_id) => {
                match db.mark_batch_job_submitted(&job_key, batch_id).await {
                    Ok(()) => {
                        tracing::warn!("Reconciled durable batch job {} to provider batch {}", job_key, batch_id);
                        emit(
                            "(batch)",
                            "reconciled provider batch",
                            Some(format!("{} -> {}", job_key, batch_id)),
                        );
                    }
                    Err(e) => tracing::error!("Provider batch {} matched {}, but MongoDB update failed: {}", batch_id, job_key, e),
                }
            }
            Err(0) => {
                let reason = if result_inventory_incomplete {
                    "One or more completed Anthropic result files could not be inspected; job remains quarantined and will be retried during the next reconciliation"
                } else if matches!(backend.backend_type(), crate::llm::BackendType::Anthropic) {
                    "No completed Anthropic batch result contains this job's exact request custom IDs; in-progress batches cannot yet be identified"
                } else {
                    "No provider batch exposes matching correlation metadata"
                };
                tracing::warn!("Durable batch job {} remains unresolved: {}", job_key, reason);
                emit(
                    "(batch)",
                    "manual reconciliation required",
                    Some(format!("{}: {}; will not resubmit automatically", job_key, reason)),
                );
            }
            Err(match_count) => {
                tracing::error!(
                    "Durable batch job {} has {} provider matches; refusing ambiguous reconciliation",
                    job_key,
                    match_count
                );
                emit(
                    "(batch)",
                    "manual reconciliation required",
                    Some(format!(
                        "{}: {} provider matches; refusing ambiguous reconciliation",
                        job_key,
                        match_count
                    )),
                );
            },
        }
    }
}

/// Restore durable provider batches before the HTTP server and background
/// workers begin accepting new work. This is deliberately independent of
/// CRAWLER_ENABLED: API-originated durable LLM jobs also need recovery when
/// the crawler is disabled.
pub async fn recover_durable_batch_jobs(state: &SharedState) {
    let Some(db) = state.db.as_ref() else { return; };

    reconcile_unresolved_batch_jobs(state, db).await;

    match db.load_submitted_batch_jobs().await {
        Ok(jobs) => {
            let restored = jobs.len();
            for (job_key, batch_id, pages, submitted_at, completed_page_indices) in jobs {
                state.batch_queue.record_in_flight(crate::crawler::batch::InFlightBatch {
                    job_key, batch_id, pages, completed_page_indices, submitted_at,
                });
            }
            if restored > 0 {
                tracing::info!("Restored {} submitted LLM batch job(s) from MongoDB", restored);
                state.events.push("(batch)", "restored persisted batches", Some(format!("{} job(s)", restored)));
            }
        }
        Err(e) => tracing::error!("Failed to restore persisted LLM batch jobs: {}", e),
    }

    match db.load_pending_batch_pages().await {
        Ok(pages) => {
            let restored = pages.len();
            for page in pages {
                state.crawl_queue.remove_urls(&[page.url.clone(), page.canonical_url.clone()]);
                state.crawl_queue.mark_seen(&page.url);
                state.crawl_queue.mark_seen(&page.canonical_url);
                state.batch_queue.push(page);
            }
            if restored > 0 {
                tracing::info!("Restored {} pending LLM batch page(s) from MongoDB", restored);
                state.events.push("(batch)", "restored pending pages", Some(format!("{} page(s)", restored)));
            }
        }
        Err(e) => tracing::error!("Failed to restore pending LLM batch pages: {}", e),
    }
}

/// Run the crawler loop until the process exits. Also drains
/// `state.verify_queue` (link-liveness checks from `/api/link-check`) on
/// the same tick.
///
/// Durable batch recovery is performed during application startup, even
/// when this crawler worker is disabled.
pub async fn run(state: SharedState) {
    if !state.config.crawler.enabled {
        tracing::info!("Crawler bot disabled (CRAWLER_ENABLED not set)");
        return;
    }

    let Some(db) = state.db.clone() else {
        tracing::warn!("Crawler bot enabled but no database configured; not starting");
        return;
    };

    // The crawl queue is in-memory only and doesn't survive a restart -
    // rebuild it from links already captured on indexed pages, so a deploy
    // doesn't silently lose whatever was queued but not yet processed
    // (this used to require a manual "rebuild queue" click in /admin).
    match crate::crawler::rebuild_queue_from_index(&state).await {
        Ok((indexed, queued)) => tracing::info!(
            "Startup queue rebuild: {} indexed pages scanned, {} URLs queued",
            indexed,
            queued
        ),
        Err(e) => tracing::warn!("Startup queue rebuild failed: {}", e),
    }

    tracing::info!(
        "Crawler bot starting: interval={}s, scope={:?}, max_indexed_pages={}",
        state.config.crawler.interval_secs,
        state.config.crawler.scope,
        state.config.crawler.max_indexed_pages,
    );

    // Counts every tick this bot has run in this process's lifetime - not
    // persisted, and deliberately not: it only paces `run_link_only_gc`
    // (see `LINK_ONLY_GC_TICK_INTERVAL`), a periodic maintenance sweep with
    // no correctness dependency on which exact tick number it lands on
    // across a restart.
    let mut tick_count: u64 = 0;
    loop {
        tick_count += 1;
        let interval_secs = run_one_tick(&state, &db, tick_count).await;
        tokio::time::sleep(Duration::from_secs(interval_secs.max(1))).await;
    }
}

/// Run exactly one crawl tick's worth of work, returning how long to sleep
/// before the next one (see `Settings.crawl_interval_secs`, falling back to
/// `CRAWL_INTERVAL_SECS` when unset). Every early-return path here still
/// returns a real interval, computed right after settings load - a quiet
/// tick (paused, nothing queued, at MAX_INDEXED_PAGES) waits exactly as
/// long as a busy one, never busy-looping.
async fn run_one_tick(state: &SharedState, db: &Store, tick_count: u64) -> u64 {
    let paused = state.crawl_queue.is_paused();

    // Link-liveness checks (queued via POST /api/link-check) - still
    // gated by pause, same as always. Only the priority queue below
    // gets an exemption from it.
    if !paused {
        // Fire-and-forget: each is just one cheap HEAD request, not
        // worth blocking the rest of this tick's crawl work on.
        for url in state.verify_queue.dequeue_batch(VERIFY_BATCH_SIZE) {
            let state = state.clone();
            let db = db.clone();
            tokio::spawn(async move {
                match pipeline::verify_and_prune_if_dead(&db, state.semantic.as_ref(), &url).await {
                    Ok(true) => {
                        state.crawl_queue.mark_seen(&url);
                        state.events.push(url.as_str(), "removed: dead link (confirmed via HEAD)", None);
                    }
                    Ok(false) => {
                        state.events.push(url.as_str(), "link check: still reachable", None);
                    }
                    Err(e) => {
                        tracing::warn!("Link verify failed for {}: {}", url, e);
                        state.events.push(url.as_str(), "link check failed", Some(e));
                    }
                }
            });
        }
    }

    let mut settings = db.load_settings().await.unwrap_or_default();
    let interval_secs = if settings.crawl_interval_secs > 0 {
        settings.crawl_interval_secs
    } else {
        state.config.crawler.interval_secs
    };

    // Link-only GC (see `Settings::link_only_retention_days`/
    // `link_only_max_count`) is maintenance, not new crawling - it runs
    // regardless of `at_index_limit`/`at_budget_limit` below (deleting
    // junk never costs LLM budget or grows the corpus), but still respects
    // the admin's own pause (same reasoning as the verify-queue gating
    // above: nothing autonomous happens while deliberately paused, and a
    // GC run's revisit path pushes onto the priority queue, which is a
    // form of scheduling new crawling).
    if !paused && tick_count % LINK_ONLY_GC_TICK_INTERVAL == 0 {
        run_link_only_gc(state, db, &settings).await;
    }
    let max_indexed_pages = if settings.max_indexed_pages > 0 {
        settings.max_indexed_pages
    } else {
        state.config.crawler.max_indexed_pages
    };

    // `max_indexed_pages` is now a hard ceiling checked before *any* new
    // crawling starts - priority or regular alike, AND before any
    // completed batch job gets written to the DB (see `process_batches`
    // below). This used to sit after the priority-queue block, and before
    // that, batch completion wasn't gated by it at all - either gap let a
    // burst of previously-submitted batch jobs (submitted back when the
    // corpus was still under cap, but completing all together later) dump
    // thousands of pages into the DB in a single tick with zero regard for
    // the cap, no matter how the interval or pause settings were tuned.
    // There is no longer any crawl or batch-completion path that bypasses
    // this check.
    let indexed_count = if settings.count_usable_only {
        db.count_usable().await
    } else {
        db.count().await
    };
    let indexed_count = match indexed_count {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("Crawler tick failed to count indexed pages: {}", e);
            return interval_secs;
        }
    };
    let at_index_limit = indexed_count >= max_indexed_pages;
    if at_index_limit {
        tracing::debug!(
            "Crawler paused: {} pages indexed, at max_indexed_pages={}",
            indexed_count,
            max_indexed_pages
        );
        if !state.crawl_queue.set_at_index_limit(true) {
            state.events.push(
                "(crawler)",
                "crawler paused: index limit reached",
                Some(format!(
                    "{} / {} {}",
                    indexed_count,
                    max_indexed_pages,
                    if settings.count_usable_only { "usable" } else { "total" }
                )),
            );
        }
    } else if state.crawl_queue.set_at_index_limit(false) {
        state.events.push("(crawler)", "crawler resumed: back under index limit", None);
    }

    // `llm_max_budget_usd` gets the exact same hard-ceiling treatment as
    // `max_indexed_pages` above, checked fresh every tick against real
    // spend *since the budget baseline* (see `llm_cost_usd_since` -
    // measured from whenever the admin last saved LLM settings or resumed
    // the crawler, not the app's entire lifetime, so an existing corpus
    // with meaningful prior usage doesn't show as instantly over budget
    // the moment any price/budget is entered). `0.0` means no budget
    // configured, same "0 means unlimited" convention as everywhere else.
    let cost_so_far = state.stats.snapshot().llm_cost_usd_since(
        settings.llm_budget_baseline_prompt_tokens,
        settings.llm_budget_baseline_completion_tokens,
        settings.llm_budget_baseline_cached_tokens,
        settings.llm_price_per_million_input_tokens,
        settings.llm_price_per_million_output_tokens,
    );
    let at_budget_limit = settings.llm_max_budget_usd > 0.0 && cost_so_far >= settings.llm_max_budget_usd;
    if at_budget_limit {
        tracing::debug!(
            "Crawler paused: ${:.4} spent, at llm_max_budget_usd=${:.2}",
            cost_so_far,
            settings.llm_max_budget_usd
        );
        if !state.crawl_queue.set_at_budget_limit(true) {
            state.events.push(
                "(crawler)",
                "crawler paused: LLM budget limit reached",
                Some(format!("${:.4} / ${:.2}", cost_so_far, settings.llm_max_budget_usd)),
            );
        }
    } else if state.crawl_queue.set_at_budget_limit(false) {
        state.events.push("(crawler)", "crawler resumed: back under LLM budget limit", None);
    }

    // `llm_daily_budget_usd` is a *daily* companion to `llm_max_budget_usd`
    // above - the pure gate/rollover logic lives in
    // `Settings::daily_budget_gate` (see its doc comment) so it's
    // unit-testable without a live clock or DB; here, the impure parts
    // (reading "today," persisting a rolled-forward baseline) are applied.
    // Rolling forward is checked, and persisted if stale, on every tick -
    // not just the first tick of a new day - so a crawler that's been down
    // across a UTC midnight still rolls forward the moment it's back up,
    // rather than staying stuck measuring spend against a stale
    // yesterday's baseline.
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let daily_gate = settings.daily_budget_gate(&state.stats.snapshot(), &today);
    if let Some((prompt, completion, cached, date)) = daily_gate.rolled_baseline {
        settings.llm_daily_baseline_prompt_tokens = prompt;
        settings.llm_daily_baseline_completion_tokens = completion;
        settings.llm_daily_baseline_cached_tokens = cached;
        settings.llm_daily_baseline_date = date;
        if let Err(e) = db.save_settings(&settings).await {
            tracing::warn!("Failed to persist daily LLM budget baseline: {}", e);
        }
    }
    let at_daily_budget_limit = daily_gate.at_daily_budget_limit;
    if at_daily_budget_limit {
        tracing::debug!(
            "Crawler paused: ${:.4} spent today, at llm_daily_budget_usd=${:.2}",
            daily_gate.day_spend_usd,
            settings.llm_daily_budget_usd
        );
        if !state.crawl_queue.set_at_daily_budget_limit(true) {
            state.events.push(
                "(crawler)",
                "crawler paused: daily LLM budget reached (resumes at next UTC day)",
                Some(format!("${:.4} / ${:.2}", daily_gate.day_spend_usd, settings.llm_daily_budget_usd)),
            );
        }
    } else if state.crawl_queue.set_at_daily_budget_limit(false) {
        state.events.push("(crawler)", "crawler resumed: new UTC day", None);
    }

    // All three caps block the same way: no new crawling (priority or
    // regular), and no writing a completed batch's pages to the DB. See
    // `process_batches`'s own comments for why polling/timeout-requeue stay
    // unconditional regardless.
    let blocked = at_index_limit || at_budget_limit || at_daily_budget_limit;
    process_batches(state, db, &settings, blocked).await;

    if blocked {
        return interval_secs;
    }

    if paused {
        return interval_secs;
    }

    // Prioritized seeds (see Settings::priority_seed_mode) always drain
    // completely before the regular queue is even looked at, whenever
    // this queue is non-empty - not just this tick's batch, every tick,
    // until it's empty. This is what makes "seed one page on a site"
    // able to become "finish indexing the whole site before touching
    // the regular queue": the regular queue is never dequeued from at
    // all while this has anything pending, so its contents and order
    // stay completely untouched in the meantime. Now respects both
    // `paused` (checked above) and `max_indexed_pages` (checked above
    // too) exactly like the regular queue - no more silent bypass of
    // either.
    let priority_batch = state
        .priority_queue
        .dequeue_batch(settings.max_concurrent_domains, settings.random_order);
    if !priority_batch.is_empty() {
        let handles: Vec<_> = priority_batch
            .into_iter()
            .map(|url| {
                let state = state.clone();
                let db = db.clone();
                tokio::spawn(async move {
                    if let Err(e) = crawl_one(&state, &db, url.clone(), true).await {
                        tracing::warn!("Crawler tick failed for {} (priority): {}", url, e);
                    }
                })
            })
            .collect();
        for handle in handles {
            let _ = handle.await;
        }
        return interval_secs;
    }

    let batch = state
        .crawl_queue
        .dequeue_batch(settings.max_concurrent_domains, settings.random_order);
    if batch.is_empty() {
        return interval_secs;
    }

    // Process this tick's batch (one URL per distinct domain, filling with
    // more from an already-picked domain if there aren't enough distinct
    // ones queued) concurrently, then wait for all of them before the next
    // tick - bounds how many crawls are ever in flight at once to
    // max_concurrent_domains.
    let handles: Vec<_> = batch
        .into_iter()
        .map(|url| {
            let state = state.clone();
            let db = db.clone();
            tokio::spawn(async move {
                if let Err(e) = crawl_one(&state, &db, url.clone(), false).await {
                    tracing::warn!("Crawler tick failed for {}: {}", url, e);
                }
            })
        })
        .collect();
    for handle in handles {
        let _ = handle.await;
    }

    interval_secs
}

/// Store a page as `link_only` without ever calling the LLM - shared by
/// every pre-analysis skip gate (thin content, link-heavy content) in
/// `crawl_one`. Still stored (not dropped) rather than left unrecorded:
/// without a persistent record, this exact URL would get re-fetched from
/// scratch every time some other page links to it again, since a restart
/// wipes the in-memory seen-list and only an actual DB record survives
/// that.
///
/// `status` is forced to `STATUS_LINK_ONLY` explicitly rather than left to
/// `StoredPage::from_analysis`'s own derivation, which depends on
/// `Settings::require_title` - with `require_title` off, a
/// `DocumentAnalysis::default()` (no title, no anything) would otherwise
/// derive `STATUS_INDEXED` instead, silently undoing the very skip gate
/// that called this function. A page reaching here was already judged
/// unfit for search by the caller (too thin, too link-heavy); nothing
/// about `require_title` should be able to override that judgment.
async fn store_pre_analysis_link_only(
    state: &SharedState,
    db: &Store,
    url: &str,
    canonical_url: &str,
    links: &crate::preprocessing::links::LinkSet,
    settings: &crate::db::Settings,
) {
    let mut page = StoredPage::from_analysis(
        canonical_url.to_string(),
        DocumentAnalysis::default(),
        links.internal.clone(),
        links.external.clone(),
        settings,
    );
    page.status = crate::db::STATUS_LINK_ONLY.to_string();
    match db.upsert(&page).await {
        Ok(()) => state.events.push(url, "stored in db (link_only)", None),
        Err(e) => {
            tracing::warn!("Failed to store link_only page {}: {}", canonical_url, e);
            state.events.push(url, "store failed", Some(e));
        }
    }
}

/// Process a single already-dequeued URL: analyze it and store the result.
/// `from_priority` is whether `url` itself came from `state.priority_queue`
/// rather than the regular queue - see `distribute_links` for how that
/// affects where this page's own discovered links end up.
async fn crawl_one(state: &SharedState, db: &Store, url: String, from_priority: bool) -> Result<(), String> {
    if state.crawl_queue.is_seen(&url) {
        return Ok(());
    }
    state.crawl_queue.mark_seen(&url);

    let exclusions = db.list_exclusions().await.unwrap_or_default();
    if crate::crawler::is_excluded(&url, &exclusions) {
        tracing::info!("Skipping {} (matches an admin exclusion pattern)", url);
        state.events.push(url.as_str(), "skipped: excluded", None);
        return Ok(());
    }

    let mut settings = db.load_settings().await.unwrap_or_default();
    if settings.respect_robots_txt {
        let robots = state.robots.check(&url).await;
        let found_desc = if robots.found {
            "robots.txt found"
        } else {
            "robots.txt not found (default allow)"
        };
        if !robots.allowed {
            tracing::info!("Skipping {} (disallowed by robots.txt)", url);
            state
                .events
                .push(url.as_str(), "skipped: robots.txt disallows", Some(found_desc.to_string()));
            return Ok(());
        }
        state
            .events
            .push(url.as_str(), "robots.txt checked: crawling allowed", Some(found_desc.to_string()));
    }

    // Sitemap discovery, triggered once per domain (see
    // `SitemapCache::discover` - `None` on every call after the first for a
    // given domain). Runs whenever `crawl_link_mode` isn't "off", for all
    // three non-off modes - even `"sitemap_only"` needs this to actually
    // find anything, since that mode never scrapes page links at all (see
    // `distribute_links`).
    if settings.crawl_link_mode != "off" {
        if let Some(sitemap_urls) = state.sitemap.discover(&url).await {
            let report = state.crawl_queue.seed(&sitemap_urls, settings.max_queue_size, &settings.non_html_extensions);
            let mut detail = format!("{} URL(s) found, {} newly queued", sitemap_urls.len(), report.added);
            if report.dropped_queue_full > 0 {
                detail.push_str(&format!(
                    ", {} dropped (queue full at max_queue_size={})",
                    report.dropped_queue_full, settings.max_queue_size
                ));
            }
            state.events.push(url.as_str(), "sitemap discovered", Some(detail));
        }
    }

    // Check the DB directly, not just the in-memory seen-list: the queue
    // and seen-list don't survive a restart, so a URL can end up queued
    // again (e.g. rediscovered as a link, or re-seeded) while it's already
    // indexed. Checking here - before any fetch or LLM call - guarantees
    // an already-indexed page is never re-processed regardless of whether
    // the in-memory seen-list happens to know about it.
    if matches!(db.find_by_url(&url).await, Ok(Some(_))) {
        state.events.push(url.as_str(), "skipped: already indexed", None);
        return Ok(());
    }

    tracing::info!("Crawling {}", url);
    state.events.push(url.as_str(), "fetching page", None);

    let fetched_html = match pipeline::fetch_html(&url).await {
        Ok(f) => f,
        Err(pipeline::FetchError::RateLimited) => {
            // Retryable, not a real failure: don't count it against
            // pages_failed, and don't leave it permanently marked seen -
            // requeue it so a later tick (at least one crawl_interval_secs
            // away, not an immediate retry) picks it back up instead of
            // losing it for good.
            tracing::info!("Rate limited fetching {}, will retry later", url);
            state.events.push(url.as_str(), "rate limited: will retry later", None);
            state.crawl_queue.force_seed(&[url.clone()], settings.max_queue_size, &settings.non_html_extensions);
            return Ok(());
        }
        Err(e) => {
            tracing::warn!("Failed to fetch {}: {}", url, e);
            state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
            state.events.push(url.as_str(), "fetch failed", Some(e.to_string()));
            return Ok(());
        }
    };
    state.events.push(
        url.as_str(),
        "fetched page",
        Some(format!(
            "{} words",
            fetched_html.html.split_whitespace().count()
        )),
    );

    // Preserve publisher-declared language before HTML extraction consumes the response.
    let html_language = declared_html_language(&fetched_html.html);

    let mut fetched = match pipeline::process_html_blocking(fetched_html, settings.non_html_extensions.clone()).await {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("Failed to process {}: {}", url, e);
            state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
            state.events.push(url.as_str(), "content extraction failed", Some(e));
            return Ok(());
        }
    };
    state.events.push(
        url.as_str(),
        "extracted content",
        Some(format!(
            "{} words, {} internal / {} external links found",
            fetched.content.split_whitespace().count(),
            fetched.links.internal.len(),
            fetched.links.external.len(),
        )),
    );

    // Use the post-redirect, normalized URL as the identity key from here
    // on, so a queued URL that redirects to an already-canonical page
    // doesn't create a second index entry. Mark it seen too, so any other
    // queued variant that redirects to the same target is skipped later.
    let canonical_url = fetched.final_url.clone();
    if canonical_url != url {
        state.crawl_queue.mark_seen(&canonical_url);
    }

    // Drop excluded links before they can ever reach the queue, regardless
    // of which branch below ends up enqueueing them.
    let links_before_exclusion = fetched.links.internal.len() + fetched.links.external.len();
    fetched
        .links
        .internal
        .retain(|link| !crate::crawler::is_excluded(link, &exclusions));
    fetched
        .links
        .external
        .retain(|link| !crate::crawler::is_excluded(link, &exclusions));
    let dropped_by_exclusion =
        links_before_exclusion - (fetched.links.internal.len() + fetched.links.external.len());
    if dropped_by_exclusion > 0 {
        state.events.push(
            url.as_str(),
            "links dropped by exclusion rules",
            Some(format!("{} of {}", dropped_by_exclusion, links_before_exclusion)),
        );
    }

    // Distribute links as soon as they're known, not once analysis
    // finishes - analysis can be deferred arbitrarily long (batch
    // processing waits for `batch_size` pages or `batch_timeout_hours`),
    // and there's no reason the crawl frontier should stall waiting on
    // that. Every other path below (thin content, oversized, batch-queued,
    // synchronously analyzed) shares this one call instead of each having
    // its own.
    distribute_links(state, db, &url, &fetched.links.internal, &fetched.links.external, from_priority, &settings).await;

    // Apply the opt-in metadata gate after link extraction, but before any LLM call.
    if settings.require_html_lang_match && !html_language.as_deref().is_some_and(|declared| {
        settings.allowed_languages.iter().any(|allowed| html_language_matches(declared, allowed))
    }) {
        let detail = match html_language.as_deref() {
            Some(language) => format!("HTML lang={} does not match allowed languages: {}", language, settings.allowed_languages.join(", ")),
            None => format!("missing <html lang> tag; allowed languages: {}", settings.allowed_languages.join(", ")),
        };
        tracing::info!("Skipping {} ({}) - storing as link_only without LLM analysis", url, detail);
        state.stats.pages_skipped.fetch_add(1, Ordering::Relaxed);
        state.events.push(url.as_str(), "skipped: HTML language not allowed", Some(detail));
        store_pre_analysis_link_only(state, db, &url, &canonical_url, &fetched.links, &settings).await;
        return Ok(());
    }

    let document = Document {
        text: fetched.content,
        url: Some(canonical_url.clone()),
        format: Some("html".to_string()),
        metadata: Default::default(),
    };
    let mut cleaned_document = pipeline::preprocess_document_blocking(document, None).await;

    // Pages with too little extracted content (after stripping HTML) are
    // usually overview/listing/category pages rather than real articles -
    // not worth an LLM call, but still worth crawling through for the real
    // articles they link to. Checked on the CLEANED text, not the raw HTML -
    // markup alone easily exceeds a word-count threshold on its own.
    //
    // Still stored (as link_only, no LLM call spent on it) rather than
    // dropped outright: without a persistent record, this exact URL gets
    // re-fetched from scratch every time some other page links to it again
    // (every crawl after a restart wipes the in-memory seen-list), and it
    // can never be found by find_by_url as already-handled.
    let min_content_words = if settings.min_content_words > 0 {
        settings.min_content_words
    } else {
        state.config.crawler.min_content_words
    };
    let word_count = cleaned_document.text.split_whitespace().count();
    if word_count < min_content_words {
        tracing::info!(
            "Skipping {} ({} words after stripping, below min_content_words={}) - storing as link_only, queuing its links",
            url,
            word_count,
            min_content_words
        );
        state.stats.pages_skipped.fetch_add(1, Ordering::Relaxed);
        state.events.push(
            url.as_str(),
            "skipped: thin content",
            Some(format!("{} words", word_count)),
        );
        store_pre_analysis_link_only(state, db, &url, &canonical_url, &fetched.links, &settings).await;
        return Ok(());
    }

    // Cheap arithmetic pre-filter for link/menu-heavy pages that clear the
    // thin-content floor above but are still structurally a list of links
    // rather than prose (category pages, tag archives, listing feeds) - see
    // `Settings::link_density_threshold`. A ratio, not a raw link count, so
    // a long, well-cited article doesn't false-positive just for having
    // many citation links alongside its actual prose.
    let link_count = fetched.links.internal.len() + fetched.links.external.len();
    let link_density = link_count as f64 / word_count.max(1) as f64;
    if settings.link_density_threshold > 0.0 && link_density > settings.link_density_threshold {
        tracing::info!(
            "Skipping {} ({} links / {} words = {:.2} ratio, above link_density_threshold={}) - storing as link_only, queuing its links",
            url,
            link_count,
            word_count,
            link_density,
            settings.link_density_threshold
        );
        state.stats.pages_skipped.fetch_add(1, Ordering::Relaxed);
        state.events.push(
            url.as_str(),
            "skipped: link-heavy content",
            Some(format!("{} links / {} words ({:.2} ratio)", link_count, word_count, link_density)),
        );
        store_pre_analysis_link_only(state, db, &url, &canonical_url, &fetched.links, &settings).await;
        return Ok(());
    }

    // See `Settings::max_content_words_mode` - "off" always passes (0 means
    // unlimited, same convention `exceeds_word_limit` already used),
    // "fixed" reproduces the original single-cap behavior exactly, and
    // "adaptive" computes a pooled allowance that can exceed
    // `max_content_words` once enough of the corpus is already indexed.
    let max_words_mode = settings.max_content_words_mode.clone();
    let effective_allowance = match max_words_mode.as_str() {
        "off" => 0,
        "adaptive" => {
            let indexed_count = db.count_usable().await.unwrap_or(0);
            pipeline::adaptive_allowance(settings.max_content_words, settings.adaptive_word_pool, indexed_count)
        }
        _ => settings.max_content_words,
    };

    if pipeline::exceeds_word_limit(word_count, effective_allowance) {
        if max_words_mode == "adaptive" {
            // Pooled budget exhausted for now, not permanently oversized -
            // requeue instead of skipping/truncating, so a future tick
            // (once the pool has recovered from shorter pages in between)
            // can retry this exact URL from scratch. Undo both seen-marks
            // set above so it's actually eligible to be dequeued again.
            tracing::info!(
                "Deferring {} ({} words, over current adaptive allowance={}) - requeued for a later crawl tick",
                url,
                word_count,
                effective_allowance
            );
            state.events.push(
                url.as_str(),
                "deferred: over adaptive word budget",
                Some(format!("{} words > current allowance {} - will retry later", word_count, effective_allowance)),
            );
            state.crawl_queue.force_seed(&[canonical_url.clone()], settings.max_queue_size, &settings.non_html_extensions);
            if canonical_url != url {
                state.crawl_queue.force_seed(&[url.clone()], settings.max_queue_size, &settings.non_html_extensions);
            }
            return Ok(());
        } else if settings.oversized_document_action == "truncate" {
            state.events.push(
                url.as_str(),
                "truncated for size",
                Some(format!("{} words -> {}", word_count, effective_allowance)),
            );
            cleaned_document.text =
                pipeline::truncate_to_word_limit(&cleaned_document.text, effective_allowance);
        } else {
            tracing::info!(
                "Skipping {} ({} words, over max_content_words={}) - storing as link_only, queuing its links",
                url,
                word_count,
                effective_allowance
            );
            state.stats.pages_skipped.fetch_add(1, Ordering::Relaxed);
            state.events.push(
                url.as_str(),
                "skipped: oversized document",
                Some(format!("{} words > max {}", word_count, effective_allowance)),
            );
            store_pre_analysis_link_only(state, db, &url, &canonical_url, &fetched.links, &settings).await;
            return Ok(());
        }
    }

    if max_words_mode == "adaptive" {
        settings.adaptive_word_pool =
            pipeline::update_adaptive_pool(settings.adaptive_word_pool, settings.max_content_words, word_count);
        if let Err(e) = db.save_settings(&settings).await {
            tracing::warn!("Failed to persist adaptive word pool: {}", e);
        }
    }

    // Bulk background indexing uses the optional cheaper LLM_INDEX_*
    // backend when configured, falling back to the same backend
    // /api/analyze uses when it isn't - see `AppConfig.llm_index`. Neither
    // is ever `None` in practice - the crawler bot only runs in `All`/`Api`
    // mode (see `main.rs`), which both require `config.llm` - but this is
    // still `Option` at the type level, so handle it the same way the other
    // two call sites do rather than panicking.
    let Some(llm_config) = batch_backend_config(state.config.llm.as_ref(), state.config.llm_index.as_ref()) else {
        return Err(
            "No LLM backend configured (SERVICE_MODE does not include an LLM backend)".to_string(),
        );
    };
    let analysis_config = AnalysisConfig {
        detect_aggregator_pages: matches!(settings.near_duplicate_detection.as_str(), "llm" | "both"),
        document_types: settings.document_types.clone(),
        ..Default::default()
    };

    let prompt_builder = PromptBuilder::new();
    let cache_boundary = settings
        .llm_prompt_caching_enabled
        .then(|| prompt_builder.cache_boundary(&analysis_config));
    let pending = crate::crawler::batch::PendingPage {
        url: url.clone(),
        canonical_url: canonical_url.clone(),
        internal_links: fetched.links.internal.clone(),
        external_links: fetched.links.external.clone(),
        word_count,
        prompt: prompt_builder.build_prompt(&cleaned_document, &analysis_config),
        cache_boundary,
        queued_at: chrono::Utc::now(),
    };

    if settings.batch_processing_enabled {
        // Defer the actual LLM call - see `process_batches`, which submits
        // once the buffer is full (or `batch_timeout_hours` forces an
        // early submission) and finishes each page once results arrive.
        state.events.push(
            url.as_str(),
            "queued for batch",
            Some(format!("{} words", word_count)),
        );
        if let Err(e) = db.save_pending_batch_page(&pending).await {
            tracing::error!("Could not persist pending batch page {}: {}", canonical_url, e);
            // Do not consider the page safely queued for LLM work when Mongo
            // could not save it. Re-fetch it on a later crawl tick instead.
            state.crawl_queue.force_seed(&[canonical_url.clone()], settings.max_queue_size, &settings.non_html_extensions);
            state.crawl_queue.clear_seen(&canonical_url);
            return Ok(());
        }
        state.batch_queue.push(pending);
        return Ok(());
    }

    state.events.push(url.as_str(), "analyzing", None);
    let (outcome, usage) = match pipeline::run_analysis_with_store(
        Some(db),
        llm_config,
        &cleaned_document,
        &analysis_config,
        settings.llm_prompt_caching_enabled,
    )
    .await
    {
        Ok(o) => (Ok(o.raw_response), o.usage),
        Err(e) => (Err(e), None),
    };
    finish_page(state, db, &settings, &pending, &llm_config.model, outcome, usage).await
}

/// Finish a page whose LLM analysis has come back - parse it, build the
/// stored page, check for near-duplicates, persist it, and embed it if
/// indexed. Shared by `crawl_one`'s synchronous path and `process_batches`'
/// batch-result path so the two can't drift apart. Does NOT distribute this
/// page's links - that already happened at extraction time in `crawl_one`,
/// before analysis was even attempted (see that function's own comment on
/// why: analysis can be deferred arbitrarily long under batch processing,
/// and the crawl frontier shouldn't stall waiting on it). `raw_response` is
/// `Err` for a page whose LLM call itself failed (network/API error for the
/// synchronous path; a per-item failure within an otherwise-successful
/// batch job for the batch path). `usage` is recorded into `state.stats`
/// regardless of whether parsing later fails - a badly-shaped response was
/// still a real, billed call.
async fn finish_page(
    state: &SharedState,
    db: &Store,
    settings: &crate::db::Settings,
    pending: &crate::crawler::batch::PendingPage,
    model_name: &str,
    raw_response: Result<String, String>,
    usage: Option<crate::llm::TokenUsage>,
) -> Result<(), String> {
    let url = &pending.url;
    let canonical_url = &pending.canonical_url;

    // Counts toward the same `analyze_requests` counter `/api/analyze`
    // increments - one LLM analysis was attempted for this page either
    // way, whether it came in over the API or from the crawler (sync or
    // batch). Incremented here rather than at each call site so both
    // crawler paths only need to touch it once, in the one place they
    // both funnel through.
    state.stats.analyze_requests.fetch_add(1, Ordering::Relaxed);
    state.stats.words_analyzed.fetch_add(pending.word_count as u64, Ordering::Relaxed);

    let raw = match raw_response {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("Failed to analyze {}: {}", url, e);
            state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
            state.events.push(url.as_str(), "analysis failed", Some(e));
            return Ok(());
        }
    };
    state.stats.record_llm_usage(usage.as_ref());

    let (parsed, parse_error) = pipeline::parse_analysis_response(&raw);
    if let Some(parse_error) = parse_error {
        tracing::warn!("Failed to parse analysis for {}: {}", url, parse_error);
        state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
        state.events.push(
            url.as_str(),
            "received analysis: parse failed",
            Some(parse_error),
        );
        return Ok(());
    }
    state.events.push(url.as_str(), "received analysis", None);

    let mut page = StoredPage::from_analysis(
        canonical_url.clone(),
        parsed,
        pending.internal_links.clone(),
        pending.external_links.clone(),
        settings,
    );
    page.word_count = Some(pending.word_count);
    page.reasoning_model = Some(model_name.to_string());
    if let Some(reason) = pipeline::near_duplicate_reason(Some(db), state.semantic.as_ref(), &page, settings).await {
        state.events.push(url.as_str(), "downgraded: near-duplicate", Some(reason));
        page.status = crate::db::STATUS_LINK_ONLY.to_string();
    }
    if let Some(reason) = pipeline::quality_floor_reason(&page, settings) {
        state.events.push(url.as_str(), "downgraded: below quality floor", Some(reason));
        page.status = crate::db::STATUS_LINK_ONLY.to_string();
    }
    db.upsert(&page).await?;
    state.stats.pages_indexed.fetch_add(1, Ordering::Relaxed);
    state.events.push(url.as_str(), "stored in db", None);

    if page.status == crate::db::STATUS_INDEXED {
        if let Some(semantic) = &state.semantic {
            match pipeline::embed_and_index(semantic, &page).await {
                Ok(()) => state.events.push(url.as_str(), "embedded for semantic search", None),
                Err(e) => {
                    tracing::warn!("Failed to embed {}: {}", canonical_url, e);
                    state.events.push(url.as_str(), "embedding failed", Some(e));
                }
            }
        }
    }

    Ok(())
}

/// Feed a crawled page's discovered links into the appropriate queue(s).
///
/// If `Settings::crawl_link_mode` is `"sitemap_only"`, this is a no-op -
/// that mode never queues links scraped from a page, full stop, regardless
/// of whether a sitemap was found for this domain (see
/// `Settings::crawl_link_mode`'s doc comment - deliberately no fallback).
///
/// Otherwise: if this page itself came from the priority queue
/// (`from_priority`) and `priority_seed_mode` calls for propagating its
/// links too, matching links go into the priority queue *instead of* the
/// regular one - never both, since duplicating them into the regular queue
/// as well would violate the promise that the regular queue's contents and
/// order are never touched by a priority crawl in progress. Everything
/// else goes into the regular queue exactly as it always has.
async fn distribute_links(
    state: &SharedState,
    db: &Store,
    url: &str,
    internal: &[String],
    external: &[String],
    from_priority: bool,
    settings: &crate::db::Settings,
) {
    if settings.crawl_link_mode == "sitemap_only" {
        return;
    }

    let priority_seed_mode = settings.priority_seed_mode.as_str();
    let scope = crate::config::effective_scope(settings, &state.config.crawler);
    let propagate_internal =
        from_priority && matches!(priority_seed_mode, "seed_and_internal" | "seed_and_all_links");
    let propagate_external = from_priority && priority_seed_mode == "seed_and_all_links";

    let regular_internal: &[String] = if propagate_internal { &[] } else { internal };
    let regular_external: &[String] = if propagate_external { &[] } else { external };
    let report = state.crawl_queue.enqueue_links(
        regular_internal,
        regular_external,
        scope,
        settings.max_queue_size,
        settings.max_queue_domains,
    );
    if report.dropped_queue_full > 0 || report.dropped_domain_cap > 0 {
        let mut detail = Vec::new();
        if report.dropped_queue_full > 0 {
            detail.push(format!(
                "{} dropped (queue full at max_queue_size={})",
                report.dropped_queue_full, settings.max_queue_size
            ));
        }
        if report.dropped_domain_cap > 0 {
            detail.push(format!(
                "{} dropped (new domain, at max_queue_domains={})",
                report.dropped_domain_cap, settings.max_queue_domains
            ));
        }
        state.events.push(url, "links dropped: queue limits", Some(detail.join(", ")));
    }
    // A queue-full drop would otherwise vanish with no trace and no dedup -
    // store a link_only stub for each one so it's at least findable/known,
    // even though there's no room to actively crawl it right now (see
    // `Store::store_link_stub_if_new`). Best-effort: a failure here doesn't
    // affect the crawl itself, so it's logged, not propagated.
    //
    // This is bookkeeping, not a new crawl - but every stub is still a new
    // DB document, and one page can drop dozens to hundreds of links at
    // once when the queue is near full (seen in production: 12, 52, 91
    // dropped links from three consecutive pages in the same tick). With
    // no cap check here, that alone could blow the crawler well past
    // `max_indexed_pages` inside a single already-permitted tick, even
    // right after the tick-level check confirmed the corpus was under the
    // cap - the tick-level check only bounds how many *pages* start being
    // processed, not how many stub documents one page's dropped links can
    // produce. One count check per page (not per dropped link) keeps this
    // cheap while still bounding the overshoot to roughly one page's worth
    // instead of unbounded.
    //
    // Gated by `Settings::store_overflow_stubs` (`true` = today's behavior)
    // - when off, a queue-full drop is still counted and event-logged above
    // in aggregate, it just doesn't become a new stub document. See that
    // field's doc comment for the tradeoff.
    if settings.store_overflow_stubs && !report.dropped_queue_full_urls.is_empty() {
        let max_indexed_pages = if settings.max_indexed_pages > 0 {
            settings.max_indexed_pages
        } else {
            state.config.crawler.max_indexed_pages
        };
        let indexed_count = if settings.count_usable_only {
            db.count_usable().await
        } else {
            db.count().await
        };
        let at_index_limit = indexed_count.map(|c| c >= max_indexed_pages).unwrap_or(false);
        if at_index_limit {
            tracing::debug!(
                "Skipping {} link-only stub(s) for {}: at max_indexed_pages",
                report.dropped_queue_full_urls.len(),
                url
            );
        } else {
            for dropped_url in &report.dropped_queue_full_urls {
                if let Err(e) = db.store_link_stub_if_new(dropped_url).await {
                    tracing::warn!("Failed to store link stub for {}: {}", dropped_url, e);
                }
            }
        }
    }

    if propagate_internal && matches!(scope, CrawlScope::Internal | CrawlScope::Both) {
        for link in internal {
            state.priority_queue.enqueue(link, &state.crawl_queue, settings.max_queue_size, &settings.non_html_extensions);
        }
    }
    if propagate_external && matches!(scope, CrawlScope::External | CrawlScope::Both) {
        for link in external {
            state.priority_queue.enqueue(link, &state.crawl_queue, settings.max_queue_size, &settings.non_html_extensions);
        }
    }
}

/// Every `LINK_ONLY_GC_TICK_INTERVAL`th tick, delete accumulated
/// `link_only` stub pages that have overstayed
/// `Settings::link_only_retention_days` and/or pushed the corpus over
/// `Settings::link_only_max_count` - see those fields' doc comments for the
/// operator motivation (an indefinitely-running crawler otherwise fills the
/// DB, and the `max_indexed_pages` cap, with junk it can never reclaim on
/// its own, forcing periodic manual deletion via `/admin/corpus`).
///
/// No-op (doesn't even touch the DB) when both settings are `0` (GC
/// disabled, the default - checked by the caller before this is even
/// called, and again here so this function is safe to call unconditionally
/// too). When enabled, a cheap `count_link_only` short-circuits the more
/// expensive candidate query below whenever there's plainly nothing to do.
///
/// Logs exactly one event per GC run (with counts), not one per URL - a run
/// that deletes hundreds of stubs at once (the exact backlog this feature
/// exists to clear) would otherwise flood the event log for a routine
/// maintenance sweep.
async fn run_link_only_gc(state: &SharedState, db: &Store, settings: &crate::db::Settings) {
    if settings.link_only_retention_days == 0 && settings.link_only_max_count == 0 {
        return;
    }

    let link_only_count = match db.count_link_only().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("Link-only GC: failed to count link_only pages: {}", e);
            return;
        }
    };
    if link_only_count == 0 {
        return;
    }
    // The count alone only lets us short-circuit the pure count-cap case -
    // if retention is configured at all, there's no way to tell from a bare
    // count whether anything is actually past the age cutoff, so the
    // (more expensive) candidate query below still has to run.
    if settings.link_only_retention_days == 0
        && settings.link_only_max_count > 0
        && link_only_count <= settings.link_only_max_count
    {
        return;
    }

    let candidates = match db
        .link_only_gc_candidates(settings.link_only_retention_days, settings.link_only_max_count)
        .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("Link-only GC: failed to select candidates: {}", e);
            return;
        }
    };
    if candidates.is_empty() {
        return;
    }

    // See `Settings::revisit_link_only_before_gc`: give the oldest stubs
    // (candidates is already oldest-first - see `Store::link_only_gc_candidates`)
    // one crawl chance instead of deleting them outright, bounded by
    // `LINK_ONLY_REVISIT_CAP` so a large backlog can't turn this into a
    // full re-crawl - anything beyond the cap in this run is deleted
    // normally instead, same as if the setting were off.
    let (revisit, to_delete): (Vec<String>, Vec<String>) = if settings.revisit_link_only_before_gc {
        if candidates.len() > LINK_ONLY_REVISIT_CAP {
            let mut candidates = candidates;
            let rest = candidates.split_off(LINK_ONLY_REVISIT_CAP);
            (candidates, rest)
        } else {
            (candidates, Vec::new())
        }
    } else {
        (Vec::new(), candidates)
    };

    let revisited_count = revisit.len();
    for url in &revisit {
        // Clear the seen-mark so it's actually eligible to be dequeued
        // again (mirrors `CrawlQueue::clear_seen`'s other caller,
        // force-re-index seeding) - a stub's whole point is normally "don't
        // re-crawl this," but a revisit is a deliberate, capped exception,
        // not the default GC path (see `Settings::revisit_link_only_before_gc`'s
        // doc comment for the operator motivation). The priority queue
        // bypasses every other cap, same as an admin-prioritized seed,
        // since this is effectively that: a one-time, deliberate re-crawl
        // request generated by the GC sweep rather than an admin's click.
        state.crawl_queue.clear_seen(url);
        state
            .priority_queue
            .enqueue(url, &state.crawl_queue, settings.max_queue_size, &settings.non_html_extensions);
    }

    let deleted_count = to_delete.len();
    if !to_delete.is_empty() {
        if let Err(e) = db.delete_by_urls(&to_delete).await {
            tracing::warn!("Link-only GC: failed to delete candidates: {}", e);
        }
        // Deliberately does NOT clear their seen-mark (see
        // `Settings::link_only_retention_days`'s doc comment for why doing
        // so would defeat the point of GC entirely) - just purges them from
        // the in-memory queue, mirroring the manual "delete link-only"
        // admin action's own bookkeeping (`delete_link_only_handler`).
        state.crawl_queue.remove_urls(&to_delete);
    }

    state.events.push(
        "(crawler)",
        "link-only GC ran",
        Some(format!(
            "{} deleted, {} revisited (given a fresh crawl chance instead of deleted)",
            deleted_count, revisited_count
        )),
    );
}

/// Submit full (or timed-out) batches, and check already-submitted ones for
/// completed results - called once per crawler tick, alongside the regular
/// crawl work (see `run`). Cheap no-op whenever the buffer and in-flight
/// list are both empty, which is always true unless
/// `Settings.batch_processing_enabled` is on.
///
/// Polling already-submitted (in-flight) jobs below is deliberately NOT
/// gated by `paused` or `at_index_limit` - pausing/capping means "don't
/// start new work," not "abandon jobs already paid for and in flight," and
/// polling status alone doesn't write anything to the DB. *Submitting* a
/// new job and *finishing* (writing to the DB) a completed one are each new
/// growth of the corpus, though, so both of those are gated - submission by
/// `paused`, and finishing by `at_index_limit` (a completed batch found
/// while at the cap is left in place and simply re-polled next tick, not
/// lost). A completed batch that was already fully paid for is exactly the
/// kind of burst that can blow past `max_indexed_pages` in a single tick if
/// nothing stops it - see the comment at this function's call site.
async fn process_batches(state: &SharedState, db: &Store, settings: &crate::db::Settings, at_index_limit: bool) {
    let timeout = chrono::Duration::hours(settings.batch_timeout_hours.max(1) as i64);

    if !state.crawl_queue.is_paused() && !at_index_limit {
        // Submit: the buffer is full, or (if not) the oldest pending page
        // has waited longer than the timeout - don't let a slow trickle of
        // pages sit forever just because a full batch never fills up. The
        // two paths look identical from the outside (a "submitting batch"
        // event either way) unless the reason is logged explicitly - see
        // `submit_pending_batch`.
        let timed_out_buffer = state
            .batch_queue
            .oldest_pending_age()
            .map(|age| age > timeout)
            .unwrap_or(false);
        let (to_submit, reason) = if timed_out_buffer {
            let pages = state.batch_queue.drain_all();
            (
                (!pages.is_empty()).then_some(pages),
                format!(
                    "buffer timeout forced (oldest page waited over {}h)",
                    settings.batch_timeout_hours
                ),
            )
        } else {
            (
                state.batch_queue.drain_if_full(settings.batch_size),
                format!("buffer full ({} pages)", settings.batch_size),
            )
        };
        if let Some(pages) = to_submit {
            submit_pending_batch(state, db, pages, &reason).await;
        }
    }

    let batch_ids = state.batch_queue.in_flight_batch_ids();
    if batch_ids.is_empty() {
        return;
    }

    let Some(llm_config) = batch_backend_config(state.config.llm.as_ref(), state.config.llm_index.as_ref()) else {
        tracing::error!("Cannot poll batches: no LLM backend configured (SERVICE_MODE does not include an LLM backend)");
        return;
    };
    let backend = match crate::llm::create_backend(llm_config).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("Failed to create LLM backend for batch polling: {}", e);
            return;
        }
    };

    for batch_id in batch_ids {
        match backend.poll_batch(&batch_id).await {
            Ok(crate::llm::BatchStatus::Completed) => {
                if at_index_limit {
                    // Already paid for, but writing these to the DB now
                    // would grow the corpus past the cap. Leave it in
                    // `in_flight` - it gets re-polled (a cheap, harmless
                    // status check) next tick and finished once the corpus
                    // is back under the cap.
                    continue;
                }
                for batch in state.batch_queue.take_matching(|b| b.batch_id == batch_id) {
                    state.events.push(
                        "(batch)",
                        "batch ready",
                        Some(format!("{} ({} pages)", batch_id, batch.pages.len())),
                    );
                    if let Some(batch) = finish_completed_batch(state, db, backend.as_ref(), batch, &llm_config.model).await {
                        // Keep both the durable record and the in-memory job so
                        // a transient fetch/storage failure is retried next tick.
                        state.batch_queue.record_in_flight(batch);
                    }
                }
            }
            Ok(crate::llm::BatchStatus::Pending) => {}
            Ok(crate::llm::BatchStatus::Failed(reason)) => {
                tracing::warn!("Batch {} failed: {}", batch_id, reason);
                for batch in state.batch_queue.take_matching(|b| b.batch_id == batch_id) {
                    if let Err(e) = db.delete_batch_job(&batch.job_key).await {
                        tracing::error!("Failed to delete failed batch record {}: {}", batch.job_key, e);
                        state.batch_queue.record_in_flight(batch);
                        continue;
                    }
                    requeue_batch(state, batch.pages, &format!("batch job failed: {}", reason));
                }
            }
            Err(e) => {
                tracing::warn!("Failed to poll batch {}: {}", batch_id, e);
            }
        }
    }

    // Do not expire/requeue provider-accepted jobs based on a local clock.
    // A slow provider or a temporary polling outage is not proof that the
    // remote job stopped. Deleting its durable record and resubmitting pages
    // could create a second billable batch while the original is still running.
    // Only a provider-reported terminal failure above is safe to requeue.
}

/// Submit one full/timed-out batch to the active LLM backend. `reason` is
/// purely for the event log - see the two call sites in `process_batches`
/// for why a submission fired (buffer full vs. buffer timeout), which
/// otherwise looks identical from the outside. On failure, the
/// already-fetched pages are put straight back into the batch buffer for
/// the next submission attempt (see `requeue_batch`) - not re-crawled -
/// since nothing about the fetch/extraction step was at fault.
async fn submit_pending_batch(
    state: &SharedState,
    db: &Store,
    mut pages: Vec<crate::crawler::batch::PendingPage>,
    reason: &str,
) {
    let Some(llm_config) = batch_backend_config(state.config.llm.as_ref(), state.config.llm_index.as_ref()) else {
        tracing::error!("Cannot submit batch: no LLM backend configured (SERVICE_MODE does not include an LLM backend)");
        requeue_batch(state, pages, "no LLM backend available");
        return;
    };

    let backend = match crate::llm::create_backend(llm_config).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("Failed to create LLM backend for batch submission: {}", e);
            requeue_batch(state, pages, "no LLM backend available");
            return;
        }
    };

    // Remove duplicate canonical URLs before submitting.
    let mut seen = std::collections::HashSet::new();
    pages.retain(|p| seen.insert(p.canonical_url.clone()));
    
    // The durable key is also embedded in each provider request's custom_id.
    // OpenAI/Mistral expose batch metadata for live-job reconciliation, but
    // Anthropic's batch listing omits metadata and request IDs. Anthropic does
    // expose custom_ids in completed result files, so embedding the key lets
    // us prove ownership of an ended batch without guessing from timestamps,
    // model names, or request counts. Keep the ID within Anthropic's 64-char
    // [a-zA-Z0-9_-] constraint.
    let job_key = format!("batch-{}-{}", chrono::Utc::now().timestamp_millis(), rand::random::<u64>());
    let submitted_at = chrono::Utc::now();
    let requests: Vec<crate::llm::BatchRequest> = pages
        .iter()
        .enumerate()
        .map(|(i, p)| crate::llm::BatchRequest {
            custom_id: batch_request_custom_id(&job_key, i),
            prompt: p.prompt.clone(),
            cache_boundary: p.cache_boundary,
        })
        .collect();

    // Persist the full request payload before the provider call. If the process
    // dies after provider acceptance but before its ID is recorded, the
    // `submitting` record is retained for reconciliation rather than silently
    // dropping pages or blindly resubmitting a potentially billable batch.
    if let Err(e) = db.save_batch_job(&job_key, &pages, submitted_at, "submitting").await {
        tracing::error!("Could not durably record batch before submission: {}", e);
        requeue_batch(state, pages, "could not persist batch job before submission");
        return;
    }

    state.events.push(
        "(batch)",
        "submitting batch",
        Some(format!("{} pages, {}", pages.len(), reason)),
    );

    let correlation_metadata = serde_json::json!({ "clairity_job_key": job_key });
    match backend.submit_batch_with_metadata(&requests, &correlation_metadata).await {
        Ok(batch_id) => {
            state.events.push(
                "(batch)",
                "batch submitted",
                Some(format!("{} ({} pages)", batch_id, pages.len())),
            );
            if let Err(e) = db.mark_batch_job_submitted(&job_key, &batch_id).await {
                // Keep the in-memory copy alive, but the Mongo record remains
                // in "submitting" and will be flagged for manual reconciliation
                // after a restart rather than risking a duplicate submission.
                tracing::error!("Provider accepted batch {} but its ID could not be persisted: {}", batch_id, e);
            }
            state.batch_queue.record_in_flight(crate::crawler::batch::InFlightBatch {
                job_key,
                batch_id,
                pages,
                completed_page_indices: Vec::new(),
                submitted_at,
            });
        }
        Err(e) => {
            // A submit error is not proof that the provider rejected the job:
            // the request may have been accepted and the response lost (or the
            // client timed out). Keep the durable "submitting" record and do
            // not requeue these pages, otherwise a retry can create a second
            // billable provider job. Startup recovery deliberately leaves
            // these records out of the pending queue until provider-side
            // reconciliation can establish whether the submission exists.
            tracing::error!(
                "Batch submission outcome is ambiguous for durable job {} ({} pages): {}; retaining it for reconciliation",
                job_key,
                pages.len(),
                e
            );
            state.events.push(
                "(batch)",
                "submission outcome ambiguous",
                Some(format!("{} ({} pages); retained for reconciliation", job_key, pages.len())),
            );
        }
    }
}

/// Fetch and process every page's result from a batch job `poll_batch`
/// already reported `Completed` for. A generated `custom_id` (see
/// `submit_pending_batch`) with no matching result, or a fetch failure for
/// the whole job, requeues the affected pages the same way a timeout does -
/// results should never just silently vanish.
async fn finish_completed_batch(
    state: &SharedState,
    db: &Store,
    backend: &dyn crate::llm::LlmBackend,
    mut batch: crate::crawler::batch::InFlightBatch,
    model_name: &str,
) -> Option<crate::crawler::batch::InFlightBatch> {
    // Prefer the immutable MongoDB snapshot on every retry/restart. If the
    // provider download succeeds, persist the entire response before touching
    // any page so a later interruption never requires another result download.
    let results = match db.load_batch_result_payload(&batch.job_key).await {
        Ok(Some(results)) => results,
        Ok(None) => {
            let results = match backend.fetch_batch_results(&batch.batch_id).await {
                Ok(results) => results,
                Err(e) => {
                    tracing::warn!("Failed to fetch results for batch {}: {}", batch.batch_id, e);
                    return Some(batch);
                }
            };
            if let Err(e) = db.save_batch_result_payload(&batch.job_key, &results).await {
                tracing::error!("Fetched results for batch {} but could not persist them: {}", batch.batch_id, e);
                return Some(batch);
            }
            results
        }
        Err(e) => {
            tracing::error!("Could not load persisted results for batch {}: {}", batch.batch_id, e);
            return Some(batch);
        }
    };
    let mut by_custom_id: std::collections::HashMap<
        String,
        (Result<String, String>, Option<crate::llm::TokenUsage>),
    > = results.into_iter().map(|r| (r.custom_id, (r.response, r.usage))).collect();

    let settings = db.load_settings().await.unwrap_or_default();
    let mut finish_failed = false;
    for (i, page) in batch.pages.iter().enumerate() {
        if batch.completed_page_indices.contains(&i) {
            continue;
        }

        // A crash can happen after the page upsert succeeds but before the
        // checkpoint write. Detect that durable result and checkpoint it
        // without repeating counters, semantic indexing, or the DB write.
        match db.find_by_url(&page.canonical_url).await {
            Ok(Some(stored)) if stored.reasoning_model.is_some() => {
                tracing::info!("Batch page {} was already stored; checkpointing without reprocessing", page.canonical_url);
            }
            Ok(_) => {
                let custom_id = batch_request_custom_id(&batch.job_key, i);
                // Keep compatibility with batches submitted before durable job
                // keys were embedded in custom IDs. Those jobs can survive a
                // rolling deploy and still be restored from MongoDB.
                let result = by_custom_id
                    .remove(&custom_id)
                    .or_else(|| by_custom_id.remove(&format!("page-{:05}", i)));
                let (outcome, usage) = result.unwrap_or_else(|| {
                    (Err("No result returned for this page in the batch".to_string()), None)
                });
                if let Err(e) = finish_page(state, db, &settings, page, model_name, outcome, usage).await {
                    tracing::warn!("Failed to finish batched page {}: {}", page.url, e);
                    finish_failed = true;
                    continue;
                }
            }
            Err(e) => {
                tracing::warn!("Could not check whether batch page {} was already stored: {}", page.url, e);
                finish_failed = true;
                continue;
            }
        }

        if let Err(e) = db.mark_batch_page_completed(&batch.job_key, i).await {
            tracing::error!("Failed to checkpoint batch page {} ({}): {}", i, page.url, e);
            finish_failed = true;
        } else {
            batch.completed_page_indices.push(i);
        }
    }
    if finish_failed {
        return Some(batch);
    }
    // Remove the durable pending copies before deleting the active batch
    // record. If cleanup fails, retain the batch record so startup will not
    // restore these pages as fresh pending work.
    if let Err(e) = db.delete_pending_batch_pages(&batch.pages).await {
        tracing::error!("Failed to clear pending copies for completed batch {}: {}", batch.job_key, e);
        return Some(batch);
    }
    if let Err(e) = db.delete_batch_job(&batch.job_key).await {
        tracing::error!("Failed to clear completed batch record {}: {}", batch.job_key, e);
        return Some(batch);
    }
    None
}

/// Requeue every page in a batch that failed, timed out, or otherwise
/// couldn't be finished - straight back into the batch buffer for the next
/// submission attempt, `queued_at` refreshed to now. Deliberately NOT a
/// re-crawl: these pages were already successfully fetched and
/// preprocessed, and nothing about that step was at fault - only the LLM
/// submission/poll/fetch-results step failed, so re-doing the network fetch
/// would just waste bandwidth (and time, for a large `batch_size`) without
/// fixing anything. Same "a setback isn't a reason to lose the page
/// permanently" principle as the `"adaptive"` word-limit deferral.
fn requeue_batch(state: &SharedState, pages: Vec<crate::crawler::batch::PendingPage>, reason: &str) {
    for mut page in pages {
        state.events.push(page.url.as_str(), "deferred: batch retry", Some(reason.to_string()));
        page.queued_at = chrono::Utc::now();
        state.batch_queue.push(page);
    }
}

#[cfg(test)]
mod batch_reconciliation_tests {
    use super::*;
    use crate::llm::ProviderBatch;

    fn provider_batch(id: &str, metadata: Option<serde_json::Value>) -> ProviderBatch {
        ProviderBatch {
            id: id.to_string(),
            status: "in_progress".to_string(),
            created_at: None,
            model: None,
            metadata,
            request_counts: None,
            total_requests: None,
        }
    }

    #[test]
    fn anthropic_custom_ids_encode_job_key_within_provider_constraints() {
        let id = batch_request_custom_id("batch-1760000000000-18446744073709551615", 7);
        assert_eq!(id, "batch-1760000000000-18446744073709551615-p00007");
        assert!(id.len() <= 64);
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn anthropic_in_progress_batches_are_not_candidates_without_correlation_data() {
        let mut in_progress = provider_batch("still-running", None);
        in_progress.created_at = Some(1_760_000_000);
        in_progress.request_counts = Some(serde_json::json!({
            "processing": 3,
            "succeeded": 0,
            "errored": 0,
            "canceled": 0,
            "expired": 0
        }));
        in_progress.total_requests = Some(3);

        let mut ended = provider_batch("finished", None);
        ended.status = "ended".to_string();
        let batches = vec![in_progress, ended];

        let candidates: Vec<_> = anthropic_batches_with_results(&batches).collect();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "finished");
        // The in-progress batch's timestamp and counts are deliberately
        // irrelevant: neither is a reliable ownership/correlation signal.
    }

    #[test]
    fn anthropic_completed_results_match_exact_durable_job_custom_ids() {
        let ids = vec![
            "batch-123-456-p00000".to_string(),
            "batch-123-456-p00001".to_string(),
        ];
        assert!(anthropic_results_match_job(&ids, "batch-123-456"));
        assert!(!anthropic_results_match_job(&ids, "batch-123"));
        assert!(!anthropic_results_match_job(&ids, "batch-123-45"));
    }

    #[test]
    fn anthropic_custom_id_match_rejects_malformed_page_suffixes() {
        let ids = vec![
            "batch-123-456-pabcde".to_string(),
            "batch-123-456-p0000".to_string(),
            "batch-123-456-p00005-extra".to_string(),
        ];
        assert!(!anthropic_results_match_job(&ids, "batch-123-456"));
    }

    #[test]
    fn reconciliation_requires_an_exact_job_key_match() {
        let batches = vec![
            provider_batch("match", Some(serde_json::json!({"clairity_job_key": "job-1"}))),
            provider_batch("other", Some(serde_json::json!({"clairity_job_key": "job-2"}))),
        ];

        let matches = provider_batches_matching_job(&batches, "job-1");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, "match");
    }

    #[test]
    fn provider_batches_without_metadata_are_not_guessed() {
        // Anthropic's batch listing currently returns no correlation metadata.
        // Even a single listed batch is not proof that it belongs to this job.
        let batches = vec![provider_batch("anthropic-batch", None)];

        assert!(provider_batches_matching_job(&batches, "job-1").is_empty());
    }

    #[test]
    fn provider_batches_with_unknown_durable_keys_are_reported_as_orphans() {
        let batches = vec![
            provider_batch("known", Some(serde_json::json!({"clairity_job_key": "job-1"}))),
            provider_batch("orphan", Some(serde_json::json!({"clairity_job_key": "job-gone"}))),
            provider_batch("external", Some(serde_json::json!({"external_tag": "other"}))),
            provider_batch("unmarked", None),
        ];
        let durable = std::collections::HashSet::from(["job-1".to_string()]);
        let orphans = provider_batches_without_durable_job(&batches, &durable);
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].id, "orphan");
    }

    #[test]
    fn duplicate_exact_matches_remain_ambiguous() {
        let metadata = Some(serde_json::json!({"clairity_job_key": "job-1"}));
        let batches = vec![
            provider_batch("first", metadata.clone()),
            provider_batch("second", metadata),
        ];

        assert_eq!(provider_batches_matching_job(&batches, "job-1").len(), 2);
    }


    struct AcceptedBatchBackend {
        batches: std::sync::Mutex<Vec<ProviderBatch>>,
    }

    #[async_trait::async_trait]
    impl crate::llm::LlmBackend for AcceptedBatchBackend {
        async fn analyze(
            &self,
            _prompt: &str,
            _document: &crate::models::Document,
            _config: &crate::models::AnalysisConfig,
            _cache_boundary: Option<usize>,
        ) -> Result<crate::llm::AnalyzeResult, crate::llm::error::LlmError> {
            Err(crate::llm::error::LlmError::UnsupportedBackend("unused in recovery test".into()))
        }

        fn backend_type(&self) -> crate::llm::BackendType {
            crate::llm::BackendType::OpenAI
        }

        fn model(&self) -> &str {
            "test-model"
        }

        async fn submit_batch(
            &self,
            _requests: &[crate::llm::BatchRequest],
        ) -> Result<String, crate::llm::error::LlmError> {
            Ok("provider-accepted-before-crash".to_string())
        }

        async fn submit_batch_with_metadata(
            &self,
            _requests: &[crate::llm::BatchRequest],
            metadata: &serde_json::Value,
        ) -> Result<String, crate::llm::error::LlmError> {
            let id = self.submit_batch(&[]).await?;
            self.batches.lock().unwrap().push(provider_batch(&id, Some(metadata.clone())));
            Ok(id)
        }

        async fn list_batches(&self) -> Result<Vec<ProviderBatch>, crate::llm::error::LlmError> {
            Ok(self.batches.lock().unwrap().clone())
        }
    }

    /// End-to-end recovery regression: MongoDB has the durable submitting
    /// record, the mock provider accepted and exposes the exact metadata, but
    /// the process "crashes" before persisting the returned provider ID.
    /// Calling the same reconciliation helper used by startup must attach that
    /// exact ID and make the job available to normal submitted-job restoration.
    #[tokio::test]
    async fn startup_reconciles_provider_acceptance_after_local_id_write_was_lost() {
        let Ok(uri) = std::env::var("CLAIRITY_TEST_MONGODB_URI") else {
            eprintln!("skipping integrated batch recovery test: CLAIRITY_TEST_MONGODB_URI is not set");
            return;
        };
        let database = std::env::var("CLAIRITY_TEST_MONGODB_DATABASE")
            .unwrap_or_else(|_| "clairity_recovery_tests".to_string());
        let store = crate::db::Store::connect(&crate::config::DbConfig { uri, database }).await
            .expect("connect test MongoDB");

        let job_key = format!("integrated-recovery-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default());
        let page = crate::crawler::batch::PendingPage {
            url: "https://example.test/integrated-recovery".to_string(),
            canonical_url: "https://example.test/integrated-recovery".to_string(),
            internal_links: Vec::new(),
            external_links: Vec::new(),
            word_count: 21,
            prompt: "durable recovery test prompt".to_string(),
            cache_boundary: None,
            queued_at: chrono::Utc::now(),
        };
        store.save_batch_job(&job_key, &[page], chrono::Utc::now(), "submitting").await
            .expect("persist durable submitting record");

        let provider = AcceptedBatchBackend { batches: std::sync::Mutex::new(Vec::new()) };
        let metadata = serde_json::json!({"clairity_job_key": job_key});
        let accepted_id = crate::llm::LlmBackend::submit_batch_with_metadata(
            &provider,
            &[],
            &metadata,
        ).await.expect("provider accepts batch");

        // Deliberately omit mark_batch_job_submitted here: this is the crash
        // window between provider acceptance and local MongoDB acknowledgement.
        assert!(store.load_unresolved_batch_job_keys().await.unwrap().contains(&job_key));
        let events = std::sync::Mutex::new(Vec::<(String, String, Option<String>)>::new());
        reconcile_unresolved_batch_jobs_with_backend(&store, &provider, |kind, message, detail| {
            events.lock().unwrap().push((kind.to_string(), message.to_string(), detail));
        }).await;

        assert!(!store.load_unresolved_batch_job_keys().await.unwrap().contains(&job_key));
        let restored = store.load_submitted_batch_jobs().await.unwrap();
        let recovered = restored.iter().find(|(key, ..)| key == &job_key)
            .expect("startup reconciliation restores submitted job");
        assert_eq!(recovered.1, accepted_id);
        assert!(events.lock().unwrap().iter().any(|(_, message, _)| message == "reconciled provider batch"));
 
        // The isolated, uniquely keyed test record is harmless in the
        // disposable integration-test database and avoids exposing a
        // production delete API solely for test cleanup.
    }

    #[test]
    fn missing_and_ambiguous_provider_correlation_never_selects_a_batch() {
        let missing: Vec<String> = Vec::new();
        assert_eq!(unique_provider_batch_id(&missing), Err(0));

        let ambiguous = vec!["batch-a".to_string(), "batch-b".to_string()];
        assert_eq!(unique_provider_batch_id(&ambiguous), Err(2));

        let exact = vec!["batch-exact".to_string()];
        assert_eq!(unique_provider_batch_id(&exact), Ok("batch-exact"));
    }

    #[test]
    fn restart_inventory_finds_only_the_exact_provider_accepted_job() {
        // Simulates the provider having accepted the request just before the
        // process died: on restart, only provider-visible correlation metadata
        // can recover the lost batch ID.
        let batches = vec![
            provider_batch("accepted-for-this-job", Some(serde_json::json!({
                "clairity_job_key": "durable-job-42"
            }))),
            provider_batch("another-clairity-job", Some(serde_json::json!({
                "clairity_job_key": "durable-job-420"
            }))),
            provider_batch("unrelated", None),
        ];
        let matches: Vec<String> = provider_batches_matching_job(&batches, "durable-job-42")
            .iter().map(|batch| batch.id.clone()).collect();
        assert_eq!(unique_provider_batch_id(&matches), Ok("accepted-for-this-job"));
    }
}

#[cfg(test)]
mod html_language_gate_tests {
    use super::*;
    #[test]
    fn reads_root_html_lang_case_insensitively() {
        assert_eq!(declared_html_language(r#"<!doctype html><HTML LANG="en-US"><head></head></HTML>"#), Some("en-us".to_string()));
    }
    #[test]
    fn missing_or_blank_html_lang_is_not_a_match() {
        assert_eq!(declared_html_language("<html><head></head></html>"), None);
        assert_eq!(declared_html_language(r#"<html lang="  "></html>"#), None);
    }
    #[test]
    fn base_language_allows_regional_variant() {
        assert!(html_language_matches("en-US", "en"));
        assert!(html_language_matches("DE", "de"));
        assert!(!html_language_matches("en-US", "de"));
    }
    #[test]
    fn regional_allow_list_requires_exact_tag() {
        assert!(html_language_matches("en-US", "en-us"));
        assert!(!html_language_matches("en", "en-US"));
        assert!(!html_language_matches("en-GB", "en-US"));
    }
}
