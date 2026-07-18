//! Background crawler bot.
//!
//! Periodically pops one URL off the crawl queue, runs it through the same
//! analysis pipeline as `/analyze`, stores the result, and enqueues newly
//! discovered links. Intended to be spawned as a background tokio task.

use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::api::SharedState;
use crate::config::CrawlScope;
use crate::db::{Store, StoredPage};
use crate::models::{AnalysisConfig, Document, DocumentAnalysis};
use crate::pipeline;

/// Max link-liveness checks (see `pipeline::verify_and_prune_if_dead`)
/// processed per crawler tick. Small and fixed - unlike crawling, a verify
/// job costs one `HEAD` request, not an LLM call, so it doesn't need to be
/// tied to `max_concurrent_domains`.
const VERIFY_BATCH_SIZE: usize = 5;

/// Run the crawler loop until the process exits. Also drains
/// `state.verify_queue` (link-liveness checks from `/api/link-check`) on
/// the same tick - so, notably, that queue only gets processed when the
/// crawler bot itself is enabled and configured, same as everything else
/// here.
///
/// No-op if `CRAWLER_ENABLED` is not set, or if no database is configured
/// (there would be nowhere to store results).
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

    let mut interval = tokio::time::interval(Duration::from_secs(state.config.crawler.interval_secs));

    loop {
        interval.tick().await;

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

        let settings = db.load_settings().await.unwrap_or_default();

        let indexed_count = if settings.count_usable_only {
            db.count_usable().await
        } else {
            db.count().await
        };
        let indexed_count = match indexed_count {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Crawler tick failed to count indexed pages: {}", e);
                continue;
            }
        };
        if indexed_count >= state.config.crawler.max_indexed_pages {
            tracing::debug!(
                "Crawler paused: {} pages indexed, at MAX_INDEXED_PAGES={}",
                indexed_count,
                state.config.crawler.max_indexed_pages
            );
            continue;
        }

        // Prioritized seeds (see Settings::priority_seed_mode) always drain
        // completely before the regular queue is even looked at, whenever
        // this queue is non-empty - not just this tick's batch, every tick,
        // until it's empty. This is what makes "seed one page on a site"
        // able to become "finish indexing the whole site before touching
        // the regular queue": the regular queue is never dequeued from at
        // all while this has anything pending, so its contents and order
        // stay completely untouched in the meantime.
        //
        // Deliberately NOT gated by `paused`: pausing means "don't advance
        // the regular queue," not "don't crawl anything at all" - a seed
        // added while paused should still get crawled without the admin
        // having to remember to resume and re-pause around it. Once this
        // queue is empty, the `paused` check below stops things going any
        // further, so an admin-triggered priority crawl on a paused
        // crawler starts and finishes entirely on its own, never spilling
        // into the regular queue.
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
            continue;
        }

        if paused {
            continue;
        }

        let batch = state
            .crawl_queue
            .dequeue_batch(settings.max_concurrent_domains, settings.random_order);
        if batch.is_empty() {
            continue;
        }

        // Process this tick's batch (one URL per distinct domain)
        // concurrently, then wait for all of them before the next tick -
        // bounds how many crawls are ever in flight at once to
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
    if settings.respect_robots_txt && !state.robots.is_allowed(&url).await {
        tracing::info!("Skipping {} (disallowed by robots.txt)", url);
        state.events.push(url.as_str(), "skipped: robots.txt disallows", None);
        return Ok(());
    }

    // Sitemap discovery, triggered once per domain (see
    // `SitemapCache::discover` - `None` on every call after the first for a
    // given domain). Runs whenever `crawl_link_mode` isn't "off", for all
    // three non-off modes - even `"sitemap_only"` needs this to actually
    // find anything, since that mode never scrapes page links at all (see
    // `distribute_links`).
    if settings.crawl_link_mode != "off" {
        if let Some(sitemap_urls) = state.sitemap.discover(&url).await {
            let added = state.crawl_queue.seed(&sitemap_urls);
            state.events.push(
                url.as_str(),
                "sitemap discovered",
                Some(format!("{} URL(s) found, {} newly queued", sitemap_urls.len(), added)),
            );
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
        Err(e) => {
            tracing::warn!("Failed to fetch {}: {}", url, e);
            state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
            state.events.push(url.as_str(), "fetch failed", Some(e));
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

    let mut fetched = match pipeline::process_html_blocking(fetched_html).await {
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
    let word_count = cleaned_document.text.split_whitespace().count();
    if word_count < state.config.crawler.min_content_words {
        tracing::info!(
            "Skipping {} ({} words after stripping, below MIN_CONTENT_WORDS={}) - storing as link_only, queuing its links",
            url,
            word_count,
            state.config.crawler.min_content_words
        );
        state.stats.pages_skipped.fetch_add(1, Ordering::Relaxed);
        state.events.push(
            url.as_str(),
            "skipped: thin content",
            Some(format!("{} words", word_count)),
        );

        let page = StoredPage::from_analysis(
            canonical_url.clone(),
            DocumentAnalysis::default(),
            fetched.links.internal.clone(),
            fetched.links.external.clone(),
            &settings,
        );
        match db.upsert(&page).await {
            Ok(()) => state.events.push(url.as_str(), "stored in db (link_only)", None),
            Err(e) => {
                tracing::warn!("Failed to store thin-content page {}: {}", canonical_url, e);
                state.events.push(url.as_str(), "store failed", Some(e));
            }
        }

        distribute_links(
            state,
            &fetched.links.internal,
            &fetched.links.external,
            from_priority,
            &settings,
        );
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
            state.crawl_queue.force_seed(&[canonical_url.clone()]);
            if canonical_url != url {
                state.crawl_queue.force_seed(&[url.clone()]);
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

            let page = StoredPage::from_analysis(
                canonical_url.clone(),
                DocumentAnalysis::default(),
                fetched.links.internal.clone(),
                fetched.links.external.clone(),
                &settings,
            );
            match db.upsert(&page).await {
                Ok(()) => state.events.push(url.as_str(), "stored in db (link_only)", None),
                Err(e) => {
                    tracing::warn!("Failed to store oversized page {}: {}", canonical_url, e);
                    state.events.push(url.as_str(), "store failed", Some(e));
                }
            }

            distribute_links(
                state,
                &fetched.links.internal,
                &fetched.links.external,
                from_priority,
                &settings,
            );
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

    state.events.push(url.as_str(), "analyzing", None);
    // Bulk background indexing uses the optional cheaper LLM_INDEX_*
    // backend when configured, falling back to the same backend
    // /api/analyze uses when it isn't - see `AppConfig.llm_index`.
    let llm_config = state.config.llm_index.as_ref().unwrap_or(&state.config.llm);
    let analysis_config = AnalysisConfig {
        detect_aggregator_pages: matches!(settings.near_duplicate_detection.as_str(), "llm" | "both"),
        document_types: settings.document_types.clone(),
        ..Default::default()
    };
    let outcome = match pipeline::run_analysis(llm_config, &cleaned_document, &analysis_config).await {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!("Failed to analyze {}: {}", url, e);
            state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
            state.events.push(url.as_str(), "analysis failed", Some(e));
            return Ok(());
        }
    };

    if let Some(parse_error) = &outcome.parse_error {
        tracing::warn!("Failed to parse analysis for {}: {}", url, parse_error);
        state.stats.pages_failed.fetch_add(1, Ordering::Relaxed);
        state.events.push(
            url.as_str(),
            "received analysis: parse failed",
            Some(parse_error.clone()),
        );
        return Ok(());
    }
    state.events.push(url.as_str(), "received analysis", None);

    let mut page = StoredPage::from_analysis(
        canonical_url.clone(),
        outcome.parsed,
        fetched.links.internal.clone(),
        fetched.links.external.clone(),
        &settings,
    );
    page.word_count = Some(word_count);
    page.reasoning_model = Some(llm_config.model.clone());
    if let Some(reason) = pipeline::near_duplicate_reason(Some(db), state.semantic.as_ref(), &page, &settings).await {
        state.events.push(url.as_str(), "downgraded: near-duplicate", Some(reason));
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

    distribute_links(
        state,
        &fetched.links.internal,
        &fetched.links.external,
        from_priority,
        &settings,
    );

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
fn distribute_links(
    state: &SharedState,
    internal: &[String],
    external: &[String],
    from_priority: bool,
    settings: &crate::db::Settings,
) {
    if settings.crawl_link_mode == "sitemap_only" {
        return;
    }

    let priority_seed_mode = settings.priority_seed_mode.as_str();
    let scope = state.config.crawler.scope;
    let propagate_internal =
        from_priority && matches!(priority_seed_mode, "seed_and_internal" | "seed_and_all_links");
    let propagate_external = from_priority && priority_seed_mode == "seed_and_all_links";

    let regular_internal: &[String] = if propagate_internal { &[] } else { internal };
    let regular_external: &[String] = if propagate_external { &[] } else { external };
    state.crawl_queue.enqueue_links(regular_internal, regular_external, scope);

    if propagate_internal && matches!(scope, CrawlScope::Internal | CrawlScope::Both) {
        for link in internal {
            state.priority_queue.enqueue(link, &state.crawl_queue);
        }
    }
    if propagate_external && matches!(scope, CrawlScope::External | CrawlScope::Both) {
        for link in external {
            state.priority_queue.enqueue(link, &state.crawl_queue);
        }
    }
}
