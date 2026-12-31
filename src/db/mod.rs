//! MongoDB storage layer for indexed pages.
//!
//! Stores the URL and structured LLM analysis for each page that has been
//! analyzed, doubling as a cache (avoid re-analyzing a URL) and a search index.

use chrono::{DateTime, Utc};
use futures::stream::TryStreamExt;
use mongodb::bson::doc;
use mongodb::options::{ClientOptions, IndexOptions};
use mongodb::{Client, Collection, IndexModel};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use crate::admin::RequestStatsSnapshot;
use crate::config::DbConfig;
use crate::models::DocumentAnalysis;
use crate::crawler::batch::PendingPage;

/// A page stored in the index: source URL plus its structured analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPage {
    pub url: String,
    /// Note the `#[serde(default)]` on these `Option` fields: without it,
    /// serde requires the key to be *present* (even as explicit `null`) or
    /// deserialization fails outright - a narrow projection that omits the
    /// key entirely would otherwise error on every row instead of just
    /// leaving the field `None`.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub answers: Vec<String>,
    #[serde(default)]
    pub claims: Vec<String>,
    /// Word count of the cleaned document text sent to the LLM, set at
    /// storage time (`StoredPage::from_analysis`'s callers set this after
    /// construction) - `None` for pages stored before this field existed.
    /// Powers the word-count statistics on `/admin/corpus` and `"adaptive"`
    /// mode's pool bookkeeping (see `Settings::max_content_words_mode`).
    #[serde(default)]
    pub word_count: Option<usize>,
    /// Which LLM model actually produced this page's analysis (e.g.
    /// "mistral-small-latest", "claude-3-sonnet-20240229") - recorded from
    /// `LlmConfig::model` at storage time, not asked of the LLM itself (a
    /// model can't be trusted to reliably self-report its own identity).
    /// Lets you compare analysis quality across models on a mixed corpus
    /// after a backend switch, without needing to re-run everything under
    /// one model first. `None` for pages stored before this field existed.
    #[serde(default)]
    pub reasoning_model: Option<String>,
    pub analysis: DocumentAnalysis,
    /// Links to other pages on the same host, discovered on this page.
    #[serde(default)]
    pub internal_links: Vec<String>,
    /// Links to other hosts, discovered on this page.
    #[serde(default)]
    pub external_links: Vec<String>,
    pub fetched_at: DateTime<Utc>,
    pub status: String,
    /// MongoDB's text relevance score. Only present when this page came
    /// back from `search()` - `None` for lookups by URL, listings, etc.
    /// Skipped on serialization so `upsert` never writes a `score: null`
    /// field into the stored document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

/// Status of a stored page that's a genuine search result, findable via
/// search/topic-browsing.
pub const STATUS_INDEXED: &str = "indexed";
/// Status of a stored page kept only to avoid re-crawling it and to keep
/// its links feeding the crawl queue - never shown as a search result.
pub const STATUS_LINK_ONLY: &str = "link_only";

/// Page counts for a single URL host, as reported by `Store::corpus_stats`.
#[derive(Debug, Clone, Serialize)]
pub struct DomainStat {
    pub domain: String,
    pub total: u64,
    pub indexed: u64,
    pub link_only: u64,
}

/// Corpus-wide composition snapshot, for the `/admin/corpus` insight page.
/// See `Store::corpus_stats` for how each field is computed.
#[derive(Debug, Clone, Serialize)]
pub struct CorpusStats {
    pub total: u64,
    pub indexed: u64,
    pub link_only: u64,
    pub by_domain: Vec<DomainStat>,
    pub by_language: Vec<(String, u64)>,
    /// Indexed-page counts by document type, unfiltered by any current
    /// `search_focus_types` setting - this reflects the true corpus, not
    /// what a currently-focused search would return.
    pub by_type: Vec<(String, u64)>,
    /// Same as `by_type`, by topic (comma-split, same convention as
    /// `Store::topic_counts`).
    pub by_topic: Vec<(String, u64)>,
    /// `(range label, count)` pairs across five quintile buckets - see
    /// `quintile_buckets` for why these are data-driven ranges, not fixed
    /// `-1/0/1/2` cutoffs over `Quality::total`'s documented `-2.0..3.0`
    /// range.
    pub quality_buckets: Vec<(String, u64)>,
    /// Indexed pages not re-fetched in over the requested staleness window.
    pub stale_count: u64,
    /// Word-count statistics over indexed pages that have `word_count` set
    /// (see `StoredPage::word_count`) - `None` if none do yet, e.g. a
    /// corpus indexed entirely before this field existed.
    pub word_count_stats: Option<WordCountStats>,
}

/// Word-count distribution across indexed pages with `word_count` set - see
/// `Store::corpus_stats`. Informational: helps an admin pick a sensible
/// `Settings::max_content_words`, it doesn't drive anything automatically.
#[derive(Debug, Clone, Serialize)]
pub struct WordCountStats {
    /// How many indexed pages have `word_count` set - may be smaller than
    /// `CorpusStats::indexed` if some pages predate this field.
    pub sample_size: u64,
    pub average: f64,
    pub median: f64,
    pub min: usize,
    pub max: usize,
}

/// Split `values` into five quintile buckets (each holding roughly a fifth
/// of the pages) rather than fixed-width ranges, and label each bucket with
/// its actual boundaries. A curated or slowly-grown corpus often clusters
/// tightly (e.g. most pages scoring `1.0..3.0`), and fixed cutoffs would
/// then dump the vast majority into one or two buckets, hiding any
/// structure among them - quintiles always spread the pages you actually
/// have into five even groups, wherever they sit. Returns five buckets of
/// `0` (labeled "no indexed pages yet") if `values` is empty.
fn quintile_buckets(mut values: Vec<f64>) -> Vec<(String, u64)> {
    if values.is_empty() {
        return vec![("no indexed pages yet".to_string(), 0)];
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let n = values.len();
    // Boundary indices for 5 even groups (e.g. n=103 -> roughly 21 per
    // group); the last boundary is always n itself, i.e. "up to the max".
    let boundary = |k: usize| (n * k).div_ceil(5).min(n);

    let mut buckets = Vec::with_capacity(5);
    let mut start = 0;
    for k in 1..=5 {
        let end = boundary(k);
        if start >= end {
            continue; // Fewer than 5 distinct groups worth of pages.
        }
        let lo = values[start];
        let hi = values[end - 1];
        let label = if (hi - lo).abs() < 1e-9 {
            format!("{:.2}", lo)
        } else {
            format!("{:.2} to {:.2}", lo, hi)
        };
        buckets.push((label, (end - start) as u64));
        start = end;
    }
    buckets
}

impl StoredPage {
    /// Build a stored page from a URL, its analysis result, and the links
    /// discovered on the page. Stored as `link_only` - cached, and still
    /// feeding the crawl queue, but never surfaced in search or topic
    /// browsing - when any of:
    /// - the LLM flagged it as an overview/index/listing page (see
    ///   `DocumentAnalysis::is_overview_page`),
    /// - `settings.require_title` is true (the default) and it has no
    ///   title, since a titleless page can't be shown as a search result in
    ///   any meaningful way, or
    /// - `settings.allowed_languages` is non-empty and the page's detected
    ///   language confidently doesn't match any of them.
    pub fn from_analysis(
        url: String,
        analysis: DocumentAnalysis,
        internal_links: Vec<String>,
        external_links: Vec<String>,
        settings: &Settings,
    ) -> Self {
        let language_excluded = !settings.allowed_languages.is_empty()
            && analysis
                .language
                .as_ref()
                .map(|lang| {
                    !settings
                        .allowed_languages
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(lang))
                })
                .unwrap_or(false); // Unknown language is never filtered out.

        let excluded_from_search = analysis.is_overview_page == Some(true)
            || (settings.require_title && analysis.title.is_none())
            || language_excluded;
        let status = if excluded_from_search {
            STATUS_LINK_ONLY
        } else {
            STATUS_INDEXED
        }
        .to_string();

        Self {
            url,
            title: analysis.title.clone(),
            summary: analysis.summary.clone(),
            r#type: analysis.r#type.clone(),
            topic: analysis.topic.clone(),
            questions: analysis.questions.clone(),
            answers: analysis.answers.clone(),
            claims: analysis.claims.clone(),
            word_count: None,
            reasoning_model: None,
            analysis,
            internal_links,
            external_links,
            fetched_at: Utc::now(),
            status,
            score: None,
        }
    }
}

/// An admin-configured pattern: any candidate crawl URL containing this
/// substring (case-insensitive) is never queued.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExcludedPattern {
    pub pattern: String,
    pub created_at: DateTime<Utc>,
}

/// Durable MongoDB representation of one provider batch job.
///
/// The collection remains document-backed so older records can be read
/// compatibly, but this struct defines the persisted schema for new records.
/// Timestamps are Unix milliseconds to keep the record independent of local
/// timezone configuration. Missing fields default when reading older records.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DurableBatchJob {
    #[serde(rename = "_id")]
    pub job_key: String,
    pub status: String,
    #[serde(default)]
    pub pages: Vec<PendingPage>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub submitted_at_ms: i64,
    #[serde(default)]
    pub completed_page_indices: Vec<i64>,
    /// Provider result payload downloaded from the backend and persisted before page processing.
    #[serde(default)]
    pub result_payload: Option<Vec<crate::llm::BatchResult>>,
    #[serde(default)]
    pub result_fetched_at_ms: Option<i64>,
    #[serde(default)]
    pub schema_version: i32,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
}

/// Durable record for one non-batch LLM request. The request and eventual
/// result are stored as BSON documents so the DB layer does not depend on
/// provider-specific request/response types.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DurableLlmJob {
    #[serde(rename = "_id")]
    pub job_id: String,
    pub status: String,
    pub provider: String,
    #[serde(default)]
    pub execution_owner: Option<String>,
    /// Stable Clairity-generated correlation/idempotency key, committed before dispatch.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Provider completion/message ID, persisted as soon as the response arrives.
    #[serde(default)]
    pub provider_request_id: Option<String>,
    /// Provider batch ID for durable Anthropic/Mistral single-request dispatch.
    #[serde(default)]
    pub provider_batch_id: Option<String>,
    /// Last authoritative/inconclusive provider reconciliation classification.
    #[serde(default)]
    pub reconciliation_outcome: Option<String>,
    #[serde(default)]
    pub reconciliation_checked_at_ms: Option<i64>,
    /// Explicit human resolution for jobs whose provider outcome cannot be established.
    #[serde(default)]
    pub operator_resolution: Option<String>,
    #[serde(default)]
    pub operator_resolved_at_ms: Option<i64>,
    #[serde(default)]
    pub operator_resolved_by: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    pub request: mongodb::bson::Document,
    #[serde(default)]
    pub result: Option<mongodb::bson::Document>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(default)]
    pub completed_at_ms: Option<i64>,
    #[serde(default)]
    pub schema_version: i32,
}

/// MongoDB-backed store for indexed pages.
#[derive(Clone)]
pub struct Store {
    pages: Collection<StoredPage>,
    excluded_patterns: Collection<ExcludedPattern>,
    /// Small collection of singleton documents for things that don't fit
    /// `pages`/`excluded_patterns` - currently just the persisted request
    /// counters (see `load_stats`/`save_stats`).
    meta: Collection<mongodb::bson::Document>,
    /// Durable single-request LLM jobs, separate from provider batch jobs.
    llm_jobs: Collection<mongodb::bson::Document>,
    /// Durable provider batch jobs. These survive process restarts so the crawler
    /// can resume polling and processing results after a Railway redeploy.
    batch_jobs: Collection<mongodb::bson::Document>,
    /// Pages buffered for a future batch submission, persisted individually.
    batch_pending: Collection<mongodb::bson::Document>,
}

/// `_id` of the persisted request-counters document in the `meta` collection.
const STATS_DOC_ID: &str = "request_stats";
/// `_id` of the persisted settings document in the `meta` collection.
const SETTINGS_DOC_ID: &str = "settings";

/// Admin-configurable runtime settings, persisted in the `meta` collection
/// so they survive a restart (see `Store::load_settings`/`save_settings`).
/// Distinct from `AppConfig`'s env-var-sourced fields: those require a
/// redeploy to change and are shown read-only in `/admin/settings`; these
/// are editable live from the admin UI.
#[derive(Debug, Clone)]
pub struct Settings {
    /// How many distinct domains the crawler bot may process concurrently
    /// per tick. 1 (the default) reproduces the original behavior - one
    /// URL, whichever domain it's from, per tick. N > 1 lets up to N
    /// pages be fetched concurrently each tick - preferring distinct
    /// domains, but filling remaining slots with more URLs from an
    /// already-picked domain if there aren't enough distinct ones queued
    /// (see `CrawlQueue::dequeue_batch_distinct_domains`), so a
    /// single-site deep crawl still gets full concurrency.
    pub max_concurrent_domains: usize,
    /// Seconds to wait between crawl ticks. `0` (the default) means "not
    /// overridden here" - falls back to the `CRAWL_INTERVAL_SECS` env var
    /// (which needs a redeploy to change). Any value > 0 overrides it live,
    /// no redeploy needed - clamped to a 1s minimum so this can never
    /// produce a busy-loop. Lowering this raises fetch frequency against
    /// whatever domains are queued, which raises the odds of a 429 from a
    /// site that rate-limits aggressively, especially with `random_order`
    /// off (same domain hit in the same relative order every tick).
    pub crawl_interval_secs: u64,
    /// Cap on how many pages the crawler will index before pausing itself
    /// (see `Settings.count_usable_only` for what "indexed" counts here).
    /// `0` (the default) means "not overridden here" - falls back to the
    /// `MAX_INDEXED_PAGES` env var (which needs a redeploy to change). Any
    /// value > 0 overrides it live, no redeploy needed.
    pub max_indexed_pages: u64,
    /// Live override for which links the crawler bot is allowed to follow
    /// (see `config::CrawlScope`), normally fixed at deploy time by the
    /// `CRAWL_SCOPE` env var. Empty string (the default) means "not
    /// overridden here" - same "0/empty falls back to the env var"
    /// convention as `crawl_interval_secs` above - falls back to
    /// `AppConfig.crawler.scope`. Any of `"internal"`/`"external"`/
    /// `"both"` overrides it live, no redeploy needed; any other value is
    /// treated the same as empty. See `config::effective_scope`, used at
    /// every site that reads the crawler's scope, so this override
    /// actually takes effect everywhere scope is consulted rather than
    /// only some of them.
    pub crawl_scope_override: String,
    /// Hard cap on how many URLs the regular crawl queue (and, separately,
    /// the priority queue) may hold at once. Distinct from `max_indexed_pages`:
    /// this bounds *discovered-but-not-yet-crawled* URLs sitting in memory,
    /// not indexed documents. When the queue is at this size, newly
    /// discovered links are dropped (not queued, not retried later) rather
    /// than crawled eventually - a live event is logged whenever this
    /// actually happens, so it isn't silent. `0` is not "unlimited" here
    /// (unlike some other settings below) - it means the queue can never
    /// hold anything, so it's clamped to a minimum of 1 wherever it's read.
    /// Default `10_000` (the previous hardcoded constant).
    pub max_queue_size: usize,
    /// Cap on how many *distinct domains* the regular crawl queue may hold
    /// links from at once. `0` (the default) means no cap - domain
    /// diversity in the queue is unbounded, today's original behavior.
    /// A positive value stops the crawler from admitting a link from a
    /// domain *not already represented* in the queue once this many
    /// distinct domains are already queued - links from domains already in
    /// the queue are still admitted freely (this only throttles *breadth*,
    /// not depth). Use this to stop a broad, shallow crawl across many
    /// low-value external domains from starving deeper progress on the
    /// sites you actually care about - narrow, deliberate actions (an
    /// admin seed, or a `priority_seed_mode` propagation) always bypass
    /// this cap, same as they bypass `max_indexed_pages`.
    pub max_queue_domains: usize,
    /// When true, which URL(s) get dequeued each tick is chosen at random
    /// (per domain) rather than strict FIFO order. The queue's own order
    /// is never touched either way - this only changes *which* entry gets
    /// picked next.
    pub random_order: bool,
    /// When true (the default), a page with no title is stored as
    /// `link_only` instead of `indexed` - it can't be shown as a
    /// meaningful search result. Turning this off allows titleless pages
    /// to be indexed (displayed as "Untitled").
    pub require_title: bool,
    /// When true, the MAX_INDEXED_PAGES safeguard only counts pages with
    /// `status: "indexed"` (genuinely usable search results) rather than
    /// every stored document, including `link_only` ones kept only for
    /// their links. False (the default) preserves the original behavior:
    /// every stored document counts toward the limit.
    pub count_usable_only: bool,
    /// When true (the default), the crawler fetches and respects each
    /// domain's robots.txt before crawling a page there.
    pub respect_robots_txt: bool,
    /// Cheap arithmetic pre-filter, checked right after the thin-content
    /// check and before any LLM call: `(internal_links + external_links) /
    /// word_count`. A page whose ratio exceeds this is judged link/menu-heavy
    /// (a category page, tag archive, or listing feed) rather than real
    /// prose, and gets the same treatment as thin content - stored as
    /// `link_only`, links kept and queued, no LLM call spent. `0.0` (the
    /// default) disables this check entirely. A ratio, not a raw link
    /// count, specifically so a long, well-cited article (many links, but
    /// also many words) doesn't false-positive - a 800-word article with 30
    /// citation links is ~0.04; a 300-word listing page with 80 links is
    /// ~0.27. Not empirically tuned - watch `link_only` vs `indexed`
    /// outcomes on `/admin/corpus` and adjust.
    pub link_density_threshold: f64,
    /// If non-empty, only pages whose detected language is in this list are
    /// indexed as search results (others are stored as `link_only`, same
    /// treatment as a missing title). Empty (the default) means no
    /// filtering - every language is indexed. Language codes are whatever
    /// the LLM returns (see `DocumentAnalysis::language`), compared
    /// case-insensitively. A page whose language couldn't be determined is
    /// never filtered out by this - only a confidently-known mismatch is.
    pub allowed_languages: Vec<String>,
    /// Require a declared, allowed root HTML language before crawler LLM analysis.
    /// Skipped pages remain link_only after their links have been extracted.
    pub require_html_lang_match: bool,
    /// Word-count ceiling on a cleaned document before it's sent to the
    /// LLM. 0 means unlimited. Applies to both `/analyze` and the crawler.
    pub max_content_words: usize,
    /// Word-count floor a fetched, cleaned document must clear before the
    /// crawler will spend an LLM call analyzing it - below this, it's
    /// stored as `link_only` (still crawled for its links, never shown in
    /// search) rather than analyzed. `0` (the default) means "not
    /// overridden here" - falls back to the `MIN_CONTENT_WORDS` env var
    /// (which needs a redeploy to change, default 100). Any value > 0
    /// overrides it live, no redeploy needed - same pattern as
    /// `max_indexed_pages`. Only applies to the crawler, not `/analyze`
    /// (a direct `/analyze` call always analyzes whatever it's given,
    /// thin or not).
    pub min_content_words: usize,
    /// What to do when a document exceeds `max_content_words`: `"skip"`
    /// (the default and recommended choice) stores it as `link_only`
    /// without spending an LLM call - a partial-document analysis can be
    /// confidently wrong (e.g. reporting no evidence when the evidence was
    /// just past the cutoff), which is worse than no analysis. `"truncate"`
    /// analyzes only the first `max_content_words` words anyway. Only
    /// consulted when `max_content_words_mode` is `"fixed"` - `"adaptive"`
    /// always defers instead (see below), and `"off"` never triggers this
    /// at all.
    pub oversized_document_action: String,
    /// How `max_content_words` is applied. `"fixed"` (the default and
    /// original behavior): a hard per-page cap, governed by
    /// `oversized_document_action` above. `"off"`: no cap at all -
    /// `max_content_words`'s value is ignored. `"adaptive"`: a *pooled*
    /// budget (see `adaptive_word_pool`) - a shorter-than-average page's
    /// unused allowance carries over to a later, longer one, so the
    /// corpus's long-run average stays near `max_content_words` without
    /// rejecting every individually-long article outright. Only takes
    /// effect once at least `pipeline::ADAPTIVE_MIN_INDEXED_PAGES` pages
    /// are already indexed - before that there's too little data to safely
    /// hand out a bonus, so it behaves exactly like `"fixed"`. A page that
    /// doesn't fit even the pooled allowance is deferred (requeued so a
    /// future crawl tick can retry it once the pool has recovered) rather
    /// than permanently skipped or truncated.
    pub max_content_words_mode: String,
    /// Rolling surplus/deficit for `"adaptive"` mode - see
    /// `pipeline::update_adaptive_pool`. `0.0` until adaptive mode has
    /// actually processed a page. Persisted so it survives a restart; not
    /// perfectly race-safe under concurrent crawls
    /// (`max_concurrent_domains > 1`, each crawl reads and writes the whole
    /// settings document independently) - an accepted imprecision, same as
    /// every other admin-configurable setting here.
    pub adaptive_word_pool: f64,
    /// Whether the crawler submits pages to the active LLM backend's async
    /// Batch API (see `llm::LlmBackend::submit_batch`) instead of analyzing
    /// each one with an individual, synchronous call. `false` (the
    /// default) preserves today's behavior exactly. Only takes effect for
    /// backends that actually support batching (Anthropic, and the
    /// OpenAI-compatible backend used by both OpenAI and Mistral) - on any
    /// other backend this is silently a no-op, same as this setting being
    /// off.
    pub batch_processing_enabled: bool,
    /// How many pages accumulate in the batch buffer before they're
    /// submitted as one batch job. Not a hard cap - `batch_timeout_hours`
    /// below can force a submission of a smaller, not-yet-full batch too.
    pub batch_size: usize,
    /// How long a page may sit in the batch buffer, or a submitted batch
    /// job may run, before it's given up on: a not-yet-full buffer whose
    /// oldest page has waited this long is submitted anyway (even if under
    /// `batch_size`), and a submitted job still unfinished after this long
    /// has its pages requeued for a normal crawl retry rather than waiting
    /// indefinitely. Anthropic/Mistral/OpenAI all document their batch
    /// jobs as usually finishing well within a day but reserve up to 24h,
    /// so that's the default - lower it if you'd rather fail faster.
    pub batch_timeout_hours: u64,
    /// Price per 1M input tokens for the backend `batch_processing_enabled`
    /// would use (see `AppConfig.llm_index`, falling back to `llm`) - used
    /// only to compute an estimated cost per batch on `/admin/crawler`.
    /// `0.0` (the default) means no price entered, so no estimate is
    /// shown. Purely informational; never sent to any provider.
    pub llm_price_per_million_input_tokens: f64,
    /// Same idea as `llm_price_per_million_input_tokens`, for output
    /// tokens.
    pub llm_price_per_million_output_tokens: f64,
    /// Hard ceiling on LLM analysis spend *since the budget baseline below
    /// was last reset*, in USD. `0.0` (the default) means unlimited - no
    /// budget cap. Above `0.0`, the crawler tick treats crossing this the
    /// same way it treats `max_indexed_pages`: a hard stop applied
    /// uniformly to the regular queue, the priority queue, and finishing
    /// completed batch jobs alike, checked fresh every tick (see
    /// `crawler::bot::run_one_tick`). Spend is computed directly from real
    /// token usage (see `RequestStatsSnapshot::llm_cost_usd_since`) at the
    /// two prices above - not an estimate.
    pub llm_max_budget_usd: f64,
    /// Snapshot of `RequestStatsSnapshot.llm_prompt_tokens` at the moment
    /// the budget baseline was last reset - together with the completion/
    /// cached siblings below, this is what `llm_max_budget_usd` is
    /// measured *from*, not the app's entire lifetime of usage. Without a
    /// baseline, a corpus with meaningful pre-existing usage would show as
    /// already over budget the instant any budget was entered (every
    /// token ever analyzed would be priced against it at once), rather
    /// than the intended "spend this much starting now." Reset to the
    /// stats snapshot at that moment whenever LLM settings are saved on
    /// `/admin/llm`, or the crawler is resumed via `/admin` - both are a
    /// clear "start counting from here" signal from the admin. `0` (the
    /// default) until the first reset.
    pub llm_budget_baseline_prompt_tokens: u64,
    /// Same idea as `llm_budget_baseline_prompt_tokens`, for
    /// `llm_completion_tokens`.
    pub llm_budget_baseline_completion_tokens: u64,
    /// Same idea as `llm_budget_baseline_prompt_tokens`, for
    /// `llm_cached_tokens`.
    pub llm_budget_baseline_cached_tokens: u64,
    /// Whether analysis prompts opt into provider-side prompt caching, so
    /// repeated calls with the same `document_types`/prompt config are
    /// billed at a fraction of the price on a cache hit. `false` (the
    /// default) sends every prompt uncached, identical to behavior before
    /// this setting existed. Anthropic gets an explicit `cache_control`
    /// marker on the static schema/instructions prefix; Mistral gets a
    /// fixed `prompt_cache_key` (see `llm::openai::MISTRAL_PROMPT_CACHE_KEY`)
    /// so its own prefix-matching groups all analysis calls into one cache
    /// scope. OpenAI ignores this setting entirely - its caching is fully
    /// automatic with no request-level opt-in to set. See
    /// `prompt::PromptBuilder::cache_boundary`.
    pub llm_prompt_caching_enabled: bool,
    /// Which relevance signal(s) `pipeline::hybrid_search` uses to rank
    /// search results. `"hybrid"` (the default) combines keyword (MongoDB
    /// `$text`) and semantic (Qdrant) search via Reciprocal Rank Fusion.
    /// `"keyword_only"` ignores semantic search even if configured.
    /// `"semantic_only"` ignores keyword matching - but falls back to
    /// keyword-only if semantic search isn't actually configured, so this
    /// setting can never silently produce zero results.
    pub search_mode: String,
    /// Minimum Qdrant cosine similarity (roughly `-1.0..1.0`, in practice
    /// almost always positive for text embeddings) a semantic candidate
    /// must clear to be considered a real match at all, before it's even
    /// handed to Reciprocal Rank Fusion. Qdrant's nearest-neighbor search
    /// has no concept of "no good matches" on its own - it always returns
    /// the closest `limit` vectors, however far away they actually are, so
    /// without this floor a query with nothing genuinely relevant in the
    /// corpus still gets confidently-ranked, unrelated results (e.g. a
    /// query about a sports rule surfacing an article about interpersonal
    /// boundaries, because both texts touch the abstract concept of a
    /// "boundary" even though the topics have nothing to do with each
    /// other). Only applies to the semantic side; keyword matches are
    /// unaffected. `0.4` is a reasoned starting point, not something
    /// empirically tuned against any specific corpus or embedding model.
    /// `0.0` disables filtering entirely (every candidate Qdrant returns is
    /// kept, the pre-existing behavior).
    pub semantic_min_similarity: f64,
    /// Minimum MongoDB `$text` relevance score (`textScore`, via
    /// `Store::text_search`) a keyword candidate must clear to be
    /// considered a real match at all - the keyword-side counterpart to
    /// `semantic_min_similarity` above, closing the same "no concept of no
    /// good match" gap on the other side of `pipeline::hybrid_search`.
    /// `$text` matches on ANY of the indexed fields (url/title/summary/
    /// questions/answers/claims) containing ANY significant (non-stopword)
    /// query term, with no built-in minimum - without this floor, a single
    /// incidental word shared with a long `claims`/`answers` list (not the
    /// title, not a real topical match) still counts as "found," which is
    /// exactly what let a query like "how to fix a broken bike" surface
    /// results from an unrelated corpus.
    ///
    /// Unlike `semantic_min_similarity`'s well-understood `-1.0..1.0`
    /// cosine-similarity scale, `textScore` has no fixed range - it's a
    /// function of term frequency and field length that varies with your
    /// corpus and query. `5.0` is calibrated from a real observed gap on
    /// one production corpus: genuinely relevant matches scored `8.5..15.3`
    /// (e.g. an article actually about building team trust, for a query
    /// asking about building team trust), while incidental-word-only
    /// matches scored `2.9..3.4` (e.g. a *productivity* article surfacing
    /// for a *compound interest* query, purely because "work" appears in
    /// both "workweek" and "does...work") - both bands well clear of the
    /// old `1.0` default, which is why raising this was necessary even
    /// after `semantic_min_similarity` was already in place. Still corpus-
    /// and query-dependent, not a normalized threshold - turn on the score
    /// display on `/admin/settings/ui`, watch the raw score on real
    /// results, and adjust from there. `0.0` disables filtering entirely.
    /// Only applies to the keyword side; semantic matches are unaffected.
    ///
    /// A code-level default change here only affects a *fresh* settings
    /// document (nothing saved yet) - an already-configured deployment
    /// keeps whatever value it last saved, and needs this raised through
    /// `/admin/search` directly to actually take effect.
    pub keyword_min_score: f64,
    /// Whether `pipeline::hybrid_search` applies the LLM-judged quality
    /// multiplier on top of relevance (RRF) at all. `true` (the default):
    /// quality can boost a result's score (see `ranking_quality_influence`
    /// and the `ranking_weight_*` fields below), but can never demote a
    /// result below its raw relevance ranking, and can never let an
    /// irrelevant-but-excellent page beat a clearly relevant one - it only
    /// ever scales, never inverts, relevance order. `false`: rank purely by
    /// relevance, ignoring quality entirely (equivalent to every
    /// `ranking_weight_*` field being `0.0`, but cheaper to check).
    pub quality_ranking_enabled: bool,
    /// How much `pipeline::hybrid_search`'s quality multiplier can move a
    /// result's score, as a fraction of its relevance score - e.g. `0.5`
    /// (the default, and the value this setting replaces as a hardcoded
    /// constant) means quality can boost a score by up to 50%. Higher
    /// values let quality matter more relative to relevance; `0.0` is
    /// equivalent to `quality_ranking_enabled: false`.
    pub ranking_quality_influence: f64,
    /// How `pipeline::hybrid_search` combines relevance and quality into
    /// the single number results are sorted by - only matters while
    /// `quality_ranking_enabled` is on. All three modes only ever rank
    /// *among* pages that already cleared `semantic_min_similarity`/
    /// `keyword_min_score` - a page that isn't relevant at all never
    /// appears regardless of how good its quality is, in every mode.
    ///
    /// `"relevance_first"` (the default): `relevance * (1.0 +
    /// ranking_quality_influence * quality)` - a bounded multiplier.
    /// Quality can only ever move a result by up to
    /// `ranking_quality_influence` as a fraction of its own relevance, so a
    /// clearly-more-relevant-but-mediocre page can never be outranked by a
    /// less-relevant-but-excellent one. Safest default: relevance always
    /// dominates, quality only reorders within a relevance tier.
    ///
    /// `"quality_first"`: sorts primarily by quality, relevance only breaks
    /// close ties within the same quality level - a high-quality page can
    /// outrank a more-relevant-but-lower-quality one, as long as both
    /// cleared the relevance floor. Matches "prefer the best-quality
    /// relevant page over a merely-more-relevant one."
    ///
    /// `"fusion"`: a plain weighted average of normalized relevance and
    /// quality - `relevance * (1 - ranking_quality_influence) + quality *
    /// ranking_quality_influence` (here `ranking_quality_influence` is
    /// read as quality's *share* of the blend, clamped to `0.0..1.0`,
    /// rather than a multiplier cap). A middle ground: quality and
    /// relevance can trade off against each other in either direction,
    /// but neither strictly dominates the other the way it does in the
    /// other two modes.
    pub ranking_strategy: String,
    /// Per-dimension weight on `Quality::answer_quality` when computing the
    /// weighted quality score `pipeline::hybrid_search` actually ranks
    /// with (see `pipeline::weighted_quality_score`) - distinct from
    /// `Quality::total()`, the fixed unweighted sum used for corpus-wide
    /// insight (`/admin/corpus`). `1.0` is this dimension's original,
    /// unweighted contribution; `0.0` excludes it from ranking entirely (it's
    /// still shown on result cards either way - this only controls ranking
    /// influence). The *defaults* aren't flat `1.0` across every dimension -
    /// see each field for why - since the whole point of this feature is to
    /// let evidence/support matter more than a flat sum would.
    pub ranking_weight_answer_quality: f64,
    /// Same idea as `ranking_weight_answer_quality`, for
    /// `Quality::evidence_quality`. Defaults higher than most of the other
    /// dimensions (`1.5`) - directly answers "is this backed by evidence,"
    /// the concern that motivated adding weights in the first place.
    pub ranking_weight_evidence_quality: f64,
    /// Same idea as `ranking_weight_answer_quality`, for
    /// `Quality::solving_quality`. Defaults lower (`0.75`) - narrower
    /// applicability than the others, since not every indexed document is
    /// attempting to solve something.
    pub ranking_weight_solving_quality: f64,
    /// Same idea as `ranking_weight_answer_quality`, for
    /// `Quality::unanswered_penalty`.
    pub ranking_weight_unanswered_penalty: f64,
    /// Same idea as `ranking_weight_answer_quality`, for
    /// `Quality::unsupported_claims_penalty`. Defaults higher (`1.5`), same
    /// reasoning as `ranking_weight_evidence_quality` - this is the other
    /// half of "claims without evidence."
    pub ranking_weight_unsupported_claims_penalty: f64,
    /// Weight on a penalty derived from how many limitations the LLM
    /// listed for a document (`DocumentAnalysis::limitations`, see
    /// `pipeline::limitations_penalty`) - not one of `Quality`'s own five
    /// dimensions, and not an LLM judgment at all (see its doc comment).
    /// Deliberately kept at `0.0` (excluded) by default, not just because
    /// it's new: listing limitations is often a sign of a careful, honest
    /// piece of writing, not a defect, so a positive weight here would
    /// actively penalize the wrong thing for a lot of documents. Turn it on
    /// only if your corpus's actual usage of `limitations` skews toward
    /// "the document is shaky" rather than "the author was thorough."
    pub ranking_weight_limitations: f64,
    /// Same idea as `ranking_weight_limitations`, for a penalty derived
    /// from `DocumentAnalysis::meta.warnings` (see
    /// `pipeline::warnings_penalty`). Also `0.0` by default, for a
    /// different reason: `meta.warnings` reflects the LLM's own extraction
    /// difficulty (an ambiguous byline, a gap it couldn't fill), not the
    /// document's quality - penalizing on it conflates "hard to analyze"
    /// with "bad."
    pub ranking_weight_warnings: f64,
    /// Weight on a flat penalty applied when `DocumentAnalysis.is_paywalled`
    /// is `true` (see `pipeline::paywall_penalty`) - `0.0` (excluded) by
    /// default like the other derived penalties above, so turning this on
    /// is a deliberate admin choice made after watching how often
    /// `is_paywalled` actually fires on real pages.
    pub ranking_weight_paywall: f64,
    /// Weight on a flat penalty applied when
    /// `DocumentAnalysis.citation_count` is exactly `Some(0)` (see
    /// `pipeline::low_citation_penalty`) - `0.0` by default. Deliberately
    /// narrow (zero citations only, not "fewer than some number"): plenty
    /// of legitimate content (opinion, personal essays, humor) cites
    /// nothing and isn't worse for it, so this only fires on the one case
    /// that's unambiguous either way.
    pub ranking_weight_low_citations: f64,
    /// Whether the crawler bot's *regular* queue is paused. Mirrors
    /// `CrawlQueue::is_paused`, which is otherwise in-memory only and would
    /// silently reset to "running" on every restart/redeploy regardless of
    /// what an admin had deliberately set - this is what makes the
    /// `/admin` pause/resume toggle survive a restart. Not to be confused
    /// with `CRAWLER_ENABLED` (an env var - whether the crawler bot runs at
    /// all); this only matters when the bot is enabled in the first place.
    /// Also stops the priority queue (see `priority_seed_mode` below) - no
    /// kind of new crawling happens while this is on, regular or
    /// prioritized. Already-submitted batch jobs are the one exception:
    /// polling them for results keeps running (see `process_batches`),
    /// since abandoning a job already paid for and in flight isn't what
    /// "pause" means; only *starting new* work is what this stops.
    pub crawler_paused: bool,
    /// How an admin-submitted seed (and, depending on the mode, its
    /// discovered links) jumps ahead of the regular crawl queue instead of
    /// entering it. `"off"` (the default): seeds go into the regular queue
    /// like any other URL, no special treatment. `"seed_only"`: just the
    /// submitted URL(s) are prioritized; links found while crawling them go
    /// into the regular queue as usual. `"seed_and_internal"`: the seed(s)
    /// AND every internal link discovered while crawling a prioritized page
    /// are prioritized too (recursively - this is what lets "seed one page
    /// on a site" become "finish indexing the whole site before touching
    /// the regular queue"). `"seed_and_all_links"`: same, but external
    /// links discovered along the way are prioritized as well.
    ///
    /// The regular queue's own contents and order are never touched by
    /// this - prioritized URLs live in a completely separate queue
    /// (`crawler::PriorityQueue`) that's always drained first, whenever
    /// it's non-empty, regardless of what this setting is currently set
    /// to. Switching this back to `"off"` only stops *new* URLs from being
    /// added to that queue - whatever's already pending in it still gets
    /// processed before the regular queue resumes.
    ///
    /// Respects `crawler_paused` and `max_indexed_pages` same as the
    /// regular queue - a seed added while paused, or while already at the
    /// index cap, sits in this queue without being crawled until whichever
    /// condition cleared. Both used to be bypassed here deliberately ("a
    /// prioritized seed should finish no matter what"), which let a broad
    /// propagation mode (`"seed_and_all_links"`) index arbitrarily far past
    /// a configured `max_indexed_pages` with no ceiling at all - a real,
    /// costly bug, not a feature. Once either condition clears, this queue
    /// still drains completely before the regular queue is touched, exactly
    /// as described above.
    pub priority_seed_mode: String,
    /// How the crawler discovers new URLs to queue from a page it's just
    /// crawled. `"off"` (the default): today's original behavior -
    /// internal/external links scraped from the page are queued exactly as
    /// they always have been, `crawl_link_mode` plays no part at all.
    /// `"sitemap_only"`: the crawler queues URLs **only** from each
    /// domain's `/sitemap.xml` (fetched and cached once per domain - see
    /// `crawler::sitemap::SitemapCache`) - scraped page links are never
    /// queued in this mode, full stop. If a domain has no sitemap (missing,
    /// empty, or unfetchable), **zero** URLs are discovered from it via
    /// crawling; there is deliberately no fallback to page-link-scraping -
    /// that would defeat the point of choosing this mode to save crawl
    /// time on sites that already publish a complete URL list.
    /// `"sitemap_and_internal"`: sitemap URLs are queued as additional
    /// seeds, and normal internal-link scraping also continues
    /// unconditionally - its own permanent behavior in this mode, present
    /// whether or not a sitemap exists for a given domain, not a fallback
    /// triggered by sitemap absence. `"sitemap_and_all_links"`: same, plus
    /// external links are scraped and queued too (mirrors
    /// `priority_seed_mode`'s `"seed_and_all_links"` naming).
    pub crawl_link_mode: String,
    /// How the crawler/`analyze_handler` detect an unwanted repeat of
    /// something already in the corpus at index time, downgrading it to
    /// `link_only` instead of `indexed` if so (see
    /// `pipeline::near_duplicate_reason`) - separate from, and cheaper
    /// than, actually deleting duplicates after the fact (see
    /// `/admin/corpus`'s duplicate scan).
    ///
    /// `"off"` (the default): no check, today's original behavior.
    /// `"embeddings"`: embeds the new page and compares it against the
    /// nearest existing vector in Qdrant (requires semantic search to be
    /// configured - a no-op otherwise) - catches pages whose *content*
    /// converges on something already indexed, even from a completely
    /// different URL (e.g. the same book summarized on three different
    /// listicle pages). `"llm"`: trusts a field the LLM itself judges
    /// during analysis (`DocumentAnalysis::is_aggregator` - "is this a
    /// listicle/roundup entry, not a standalone piece") - the prompt
    /// section for this is only ever sent to the LLM when this mode (or
    /// `"both"`) is active, not unconditionally (see
    /// `AnalysisConfig::detect_aggregator_pages`). `"both"`: either check
    /// downgrades the page.
    pub near_duplicate_detection: String,
    /// Minimum Qdrant cosine similarity (roughly `-1.0..1.0`) to the
    /// *nearest* already-indexed page before `near_duplicate_detection`'s
    /// `"embeddings"`/`"both"` modes treat a new page as a repeat. Only
    /// matters while one of those modes is active. Deliberately much
    /// stricter than `semantic_min_similarity` (which asks "is this
    /// related to the query at all") - this is asking "is this
    /// *essentially the same content* as something we already have,", so
    /// `0.95` is a reasoned starting point closer to 1.0 than to
    /// `semantic_min_similarity`'s `0.4`. Watch actual near-duplicate pairs
    /// found via `/admin/corpus`'s duplicate scan and adjust.
    pub near_duplicate_similarity_threshold: f64,
    /// If non-empty, `pipeline::hybrid_search` only returns pages whose
    /// `type` is in this list (compared case-insensitively) - e.g. narrow
    /// search results to just `"blog"` while the corpus keeps everything
    /// else too. Empty (the default) means no filtering. Unlike
    /// `allowed_languages`, this never affects what gets crawled/indexed -
    /// it only narrows what a search query can surface, so it's meant to be
    /// switched freely without losing anything from the corpus.
    pub search_focus_types: Vec<String>,
    /// Same idea as `search_focus_types`, but matched against `topic`.
    /// `topic` is often a comma-separated list (e.g. "economics,
    /// capitalism") - a page matches if any of its topics is in this list.
    pub search_focus_topics: Vec<String>,
    /// The following `show_badge_*` fields control which badges appear on
    /// search result cards for **every visitor**, not just an admin.
    ///
    /// `show_badge_type`/`show_badge_topic`/`show_badge_confidence` (each
    /// `true` by default, preserving the original always-on behavior):
    /// whether a result card shows its type/topic/analysis-confidence
    /// badge at all when that field is present on the page.
    pub show_badge_type: bool,
    pub show_badge_topic: bool,
    pub show_badge_confidence: bool,
    /// Whether a result card shows its answer/evidence/solving quality
    /// values (all three together, not individually toggleable) as
    /// visitor-facing badges. `false` by default - these are the LLM's raw
    /// per-document judgments, more detail than most visitors want by
    /// default.
    pub show_badge_qualities: bool,
    /// Same idea as `show_badge_qualities`, for the unanswered/unsupported-
    /// claims penalty values (together).
    pub show_badge_penalties: bool,
    /// Whether a result card shows its derived limitations-penalty badge
    /// (see `pipeline::limitations_penalty`).
    pub show_badge_limitations: bool,
    /// Same idea as `show_badge_limitations`, for the derived
    /// warnings-penalty badge (see `pipeline::warnings_penalty`).
    pub show_badge_warnings: bool,
    /// Whether a result card shows a "Paywall" badge when
    /// `DocumentAnalysis.is_paywalled` is true. Unlike the other
    /// `show_badge_*` toggles this doesn't render a number - just a flag,
    /// and only when actually paywalled (no badge otherwise).
    pub show_badge_paywall: bool,
    /// Whether a result card shows a citation-count badge (see
    /// `DocumentAnalysis.citation_count`) when that field is present.
    pub show_badge_citations: bool,
    /// Whether a result card shows a relevance-score badge to every
    /// visitor - `ScoredPage::relevance_score`, formatted the same way as
    /// the confidence badge (a rounded percentage-style value). `false` by
    /// default. Distinct from the admin-only score breakdown
    /// (`ui::pages::AdminScoreView`), which stays gated by
    /// `is_admin_request` regardless of this setting. Only ever populated
    /// for a genuine ranked free-text search result
    /// (`pipeline::hybrid_search`) - a topic/type browse has no query to
    /// rank against, so `UiResult.relevance_pct` is `None` there even when
    /// this setting is on (see `ui::pages::UiResult::build`).
    pub show_badge_relevance: bool,
    /// Whether a result card shows `DocumentAnalysis.education_level`
    /// (e.g. "undergraduate") as a badge, when the LLM was able to
    /// determine one. `false` by default - this field was previously
    /// captured in every analysis but never surfaced anywhere.
    pub show_badge_education_level: bool,
    /// Same idea as `show_badge_education_level`, for
    /// `DocumentAnalysis.stance` (positive/negative/neutral/mixed).
    pub show_badge_stance: bool,
    /// Same idea as `show_badge_education_level`, for
    /// `DocumentAnalysis.language` (the detected ISO 639-1 code) - distinct
    /// from `allowed_languages`, which filters what gets indexed at all;
    /// this only controls whether the already-stored value is shown.
    pub show_badge_language: bool,
    /// Whether a result card shows a "promotional NN%" badge derived from
    /// `DocumentAnalysis.promotional` - only rendered when the value is at
    /// least `0.5` (a document more promotional than not), same "only show
    /// when it says something" spirit as the Paywall badge. `false` by
    /// default.
    pub show_badge_promotional: bool,
    /// Whether a result card shows its summary paragraph at all. `true` by
    /// default (today's behavior). Unlike the `show_badge_*` toggles above,
    /// which only ever governed whether a *template* drew a badge from
    /// data that was always fetched, this (and every other `show_*` field
    /// below) is hardened one level further: turning it off means
    /// `UiResult.summary` is never populated in the first place (see
    /// `ui::pages::UiResult::build`) - the summary text never reaches the
    /// rendered HTML *or* the `/api/ui/page-data` JSON wire format, not
    /// just hidden by CSS.
    pub show_summary: bool,
    /// Whether a result card shows its "by ..." authors line. `true` by
    /// default (today's behavior). Same never-populated-when-off contract
    /// as `show_summary`.
    pub show_authors: bool,
    /// Whether a result card shows the plain-text URL line at the bottom
    /// of the card - distinct from the card title's own link
    /// (`UiResult.url`), which always renders regardless of this setting
    /// since the title needs somewhere to link to either way. `true` by
    /// default; this only governs the separate, redundant text-only URL
    /// display below the title.
    pub show_result_url: bool,
    /// Whether a result card shows its whole row of expandable detail
    /// badges (Questions/Answers/Unanswered/Claims/Methods/Results/
    /// Assumptions/Prerequisites/Limitations/Warnings, plus whichever of
    /// the optional groups below are also enabled) and their panels.
    /// `true` by default (today's behavior, minus the optional groups,
    /// which stay off by default regardless of this). Off means
    /// `UiResult.detail_sections` is built as an empty list rather than
    /// populated and then hidden - the three toggles below are only ever
    /// consulted when this one is also on.
    pub show_detail_sections: bool,
    /// Whether the detail-sections row (above) additionally includes
    /// "Problems solved"/"Problems discussed"/"Problems raised"
    /// (`DocumentAnalysis.problems.*`) and "Solves"/"Raises"
    /// (`DocumentAnalysis.solves`/`raises`) - five more sections, all
    /// captured on every analysis today but never surfaced anywhere.
    /// `false` by default; only consulted at all when `show_detail_sections`
    /// is also on.
    pub show_section_problems: bool,
    /// Same idea as `show_section_problems`, for a "People"/
    /// "Organizations"/"Locations"/"Dates" group of sections drawn from
    /// `DocumentAnalysis.entities` (deliberately excluding `authors` and
    /// `owner`, which are already surfaced elsewhere - the "by ..." line
    /// and nowhere, respectively). `false` by default.
    pub show_section_entities: bool,
    /// Same idea as `show_section_problems`, for a single "Related topics"
    /// section drawn from `DocumentAnalysis.related_topics` - topics the
    /// document meaningfully touches on beyond its single primary `topic`.
    /// `false` by default.
    pub show_section_related_topics: bool,
    /// How many "Browse by type"/"Browse by topic" badges the landing page
    /// shows, most-common first - a display cap, not a corpus-wide limit
    /// (the full corpus is still fully searchable regardless of this
    /// number). Applied *after* `search_focus_types`/`search_focus_topics`
    /// filtering, not before: `Store::type_counts`/`topic_counts` already
    /// drop anything outside a non-empty focus list before counting, so a
    /// focus-excluded type/topic (e.g. an admin narrowed search to exclude
    /// "politics") can never occupy one of these slots and silently push
    /// the true next-most-common one out - the badges always show the top
    /// N *of what search focus actually allows*, never the corpus-wide top
    /// N filtered down afterward.
    pub max_displayed_types: usize,
    /// Same idea as `max_displayed_types`, for topic badges.
    pub max_displayed_topics: usize,
    /// Which types are eligible to appear as a "Browse by type" landing
    /// badge at all - a *subset* of what `search_focus_types` already
    /// allows, not a separate independent filter (a type excluded by
    /// search focus can never appear here regardless of this list). Empty
    /// (the default) means every search-focus-allowed type is eligible,
    /// same as before this setting existed. When more eligible types exist
    /// than `max_displayed_types` allows showing, the largest (by page
    /// count) among the eligible set win - this doesn't change how many
    /// badges show, only which ones are candidates.
    pub landing_page_types: Vec<String>,
    /// Same idea as `landing_page_types`, for topic badges - a subset of
    /// `search_focus_topics`.
    pub landing_page_topics: Vec<String>,
    /// Allowed values for the LLM-assigned document `type` field, spliced
    /// into the analysis prompt's schema (see `templates::schema_json`,
    /// `AnalysisConfig::document_types`). Defaults to the original hardcoded
    /// list (`request::default_document_types`). Changing this only affects
    /// *future* analyses - pages already indexed keep whatever type they
    /// were assigned under the list in effect at the time; it's a lag, not
    /// a retroactive relabeling.
    pub document_types: Vec<String>,
    /// File extensions treated as confidently-non-HTML (see
    /// `preprocessing::links::has_non_html_extension`) - dropped at every
    /// link-discovery/seeding point rather than queued and wasted on a
    /// fetch+LLM call. Defaults to the original hardcoded list
    /// (`preprocessing::links::DEFAULT_NON_HTML_EXTENSIONS`). Same
    /// empty-falls-back-to-default convention as `document_types`, for the
    /// same reason: clearing this field by accident should not silently
    /// let every PDF/image/etc. back into the crawl queue.
    pub non_html_extensions: Vec<String>,

    /// Daily companion to `llm_max_budget_usd`: caps LLM spend *within a
    /// single UTC day*, enforced *in addition to* (not instead of) the
    /// lifetime ceiling above - both are checked every tick, so a corpus
    /// well under its lifetime budget can still be paced day-to-day. `0.0`
    /// (the default) means disabled, same "0 means unlimited" convention as
    /// `llm_max_budget_usd`. Unlike the lifetime cap, hitting this one
    /// self-clears at the next UTC day with no admin action required - see
    /// `daily_budget_gate` (the pure gate/rollover logic,
    /// used by `crawler::bot::run_one_tick`) and
    /// `CrawlQueue::at_daily_budget_limit`. This is the piece that lets an
    /// operator run the crawler unattended indefinitely under a steady
    /// spend rate, instead of either hitting the lifetime cap and staying
    /// stuck until a human notices and raises it, or having no spend
    /// pacing at all.
    pub llm_daily_budget_usd: f64,
    /// Snapshot of `RequestStatsSnapshot.llm_prompt_tokens` at the start of
    /// the UTC day `llm_daily_baseline_date` names - together with the
    /// completion/cached siblings below, this is what `llm_daily_budget_usd`
    /// is measured *from*. Rolled forward automatically (see
    /// `daily_budget_gate`) the first tick of each new UTC day - no admin
    /// action needed, unlike `llm_budget_baseline_prompt_tokens`'s
    /// reset-on-save/resume. `0` until the first roll.
    pub llm_daily_baseline_prompt_tokens: u64,
    /// Same idea as `llm_daily_baseline_prompt_tokens`, for `llm_completion_tokens`.
    pub llm_daily_baseline_completion_tokens: u64,
    /// Same idea as `llm_daily_baseline_prompt_tokens`, for `llm_cached_tokens`.
    pub llm_daily_baseline_cached_tokens: u64,
    /// UTC calendar date (`"YYYY-MM-DD"`) the three baselines above were
    /// last rolled forward for - compared against the current UTC date
    /// every tick (see `daily_budget_gate`) to detect "a new day has
    /// started, reset the daily counter." Empty string (the default) means
    /// "never rolled yet," which - being unequal to any real date string -
    /// is what makes the very first tick after this feature is used roll
    /// the baseline immediately, exactly like a stale date would.
    pub llm_daily_baseline_date: String,

    /// How many days a `link_only` stub page (see `STATUS_LINK_ONLY`) may
    /// sit in the corpus, measured from `StoredPage::fetched_at`, before the
    /// crawler's periodic GC sweep deletes it (see
    /// `crawler::bot::run_link_only_gc`). `0` (the default) disables
    /// age-based GC entirely - stubs then accumulate forever unless
    /// `link_only_max_count` (below) catches them, or an admin manually runs
    /// "delete link-only pages" on `/admin/corpus`. Exists because an
    /// operator running the crawler indefinitely under budget safeguards
    /// otherwise finds their DB and `max_indexed_pages` cap silently filling
    /// with stub pages that were never going to be search results anyway,
    /// forcing periodic manual deletion. Deleting a stub this way does NOT
    /// scrub it from other pages' `internal_links`/`external_links`, and
    /// (unless `revisit_link_only_before_gc` is on) does NOT clear its
    /// in-memory seen-mark - same non-scrubbing convention as
    /// `delete_link_only_pages`, and for the same reason the seen-mark
    /// survives: a stub's whole point is "don't re-crawl this," so deleting
    /// it while also clearing the seen-mark would cause it to be
    /// immediately rediscovered and re-crawled via a link on some other
    /// page, defeating the GC entirely.
    pub link_only_retention_days: u64,
    /// Companion cap to `link_only_retention_days`, on absolute count rather
    /// than age: if the corpus still has more than this many `link_only`
    /// pages after the retention sweep runs (or if retention is disabled
    /// entirely), the oldest ones beyond the cap are deleted too - same
    /// non-scrubbing, seen-mark-preserving treatment. `0` (the default)
    /// means no count cap.
    pub link_only_max_count: u64,
    /// When GC (either field above) is enabled, whether the oldest stubs
    /// about to be deleted in a given GC run instead get one crawl chance:
    /// their seen-mark is cleared and they're pushed onto the priority queue
    /// (bypassing every other cap - see `crawler::PriorityQueue`) rather
    /// than deleted this run. `false` (the default) preserves plain GC
    /// behavior - straight deletion, no revisit. Motivation: with
    /// `random_order` dequeueing, an old link sitting deep in a large
    /// regular queue can starve indefinitely, never actually getting
    /// crawled before GC would otherwise delete its stub outright - this
    /// gives the truly oldest stubs a deliberate shot at being properly
    /// analyzed before they'd be thrown away unseen. Capped at
    /// `crawler::bot::LINK_ONLY_REVISIT_CAP` per GC run - anything beyond
    /// that cap in a given run is deleted normally instead, because an
    /// unbounded revisit would turn "garbage collection" into "re-crawl the
    /// entire link-only backlog every GC interval," defeating the point of
    /// having a cap at all.
    pub revisit_link_only_before_gc: bool,

    /// Whether `min_quality_total` (below) is enforced at all. Kept as an
    /// explicit separate bool rather than a magic sentinel value (e.g. a
    /// negative "disabled" number) on `min_quality_total` itself:
    /// `Quality::total()`'s documented range is `-2.0..3.0`, so *any* single
    /// f64 value collides with a floor an operator might genuinely want (a
    /// floor of `-2.0`, the worst possible score, is a legitimate - if
    /// unusual - configuration), and BSON round-tripping a non-finite
    /// sentinel like negative infinity is an awkward alternative too.
    /// `false` (the default) preserves today's behavior: no floor.
    pub min_quality_total_enabled: bool,
    /// Minimum `analysis.quality.total()` (see `Quality::total`) a page must
    /// clear to stay `indexed` - below this, it's downgraded to `link_only`
    /// before upsert, the same treatment `near_duplicate_reason`'s downgrade
    /// gets (see `pipeline::quality_floor_reason`, checked at both places a
    /// page is finished: `crawler::bot::finish_page` and
    /// `handlers::analyze_handler`). Only consulted when
    /// `min_quality_total_enabled` is `true`. `0.0` by default (inert while
    /// disabled).
    pub min_quality_total: f64,

    /// Whether a URL dropped for exceeding `max_queue_size` (see
    /// `EnqueueReport::dropped_queue_full_urls`) still gets a `link_only`
    /// stub stored for it (see `Store::store_link_stub_if_new`) so it's at
    /// least findable/deduped, even though there's no room to actively crawl
    /// it right now. `true` (the default) preserves today's behavior
    /// exactly. `false`: the dropped URL just vanishes (still counted and
    /// event-logged in aggregate, same as today - see `distribute_links`/
    /// `analyze_handler`'s "links dropped: queue limits" event) instead of
    /// becoming a new stub document. Tradeoff: `false` means fewer stub
    /// pages piling up in the corpus (less for `link_only_retention_days`/
    /// `link_only_max_count` GC to ever need to clean up in the first
    /// place), at the cost that a dropped URL rediscovered later via some
    /// other page's link has no record of ever having been seen before, and
    /// gets queued (and, eventually, crawled) again from scratch - whereas a
    /// stored stub would have permanently deduped it.
    pub store_overflow_stubs: bool,
}

impl Settings {
    /// Whether a page with the given `type`/`topic` passes
    /// `search_focus_types`/`search_focus_topics` (empty lists mean no
    /// filtering on that dimension - see their doc comments above). Shared
    /// by `pipeline::hybrid_search` and every other way a visitor can reach
    /// pages - landing-page type/topic badges (`Store::type_counts`/
    /// `topic_counts`) and clicking one to browse
    /// (`Store::find_by_type`/`find_by_topic`) - so a search focus narrows
    /// the whole browsable corpus consistently, not just free-text search.
    pub fn matches_focus(&self, r#type: Option<&str>, topic: Option<&str>) -> bool {
        if !self.search_focus_types.is_empty() {
            let matches = r#type
                .map(|t| self.search_focus_types.iter().any(|f| f.eq_ignore_ascii_case(t)))
                .unwrap_or(false);
            if !matches {
                return false;
            }
        }
        if !self.search_focus_topics.is_empty() {
            let matches = topic
                .map(|topic| {
                    topic
                        .split(',')
                        .map(|part| part.trim())
                        .any(|part| self.search_focus_topics.iter().any(|f| f.eq_ignore_ascii_case(part)))
                })
                .unwrap_or(false);
            if !matches {
                return false;
            }
        }
        true
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_concurrent_domains: 1,
            crawl_interval_secs: 0,
            max_indexed_pages: 0,
            crawl_scope_override: String::new(),
            max_queue_size: 10_000,
            max_queue_domains: 0,
            random_order: false,
            require_title: true,
            count_usable_only: false,
            respect_robots_txt: true,
            link_density_threshold: 0.0,
            allowed_languages: Vec::new(),
            require_html_lang_match: false,
            max_content_words: 8000,
            min_content_words: 0,
            oversized_document_action: "skip".to_string(),
            max_content_words_mode: "fixed".to_string(),
            adaptive_word_pool: 0.0,
            batch_processing_enabled: false,
            batch_size: 20,
            batch_timeout_hours: 24,
            llm_price_per_million_input_tokens: 0.0,
            llm_price_per_million_output_tokens: 0.0,
            llm_max_budget_usd: 0.0,
            llm_budget_baseline_prompt_tokens: 0,
            llm_budget_baseline_completion_tokens: 0,
            llm_budget_baseline_cached_tokens: 0,
            llm_prompt_caching_enabled: false,
            search_mode: "hybrid".to_string(),
            semantic_min_similarity: 0.4,
            keyword_min_score: 5.0,
            quality_ranking_enabled: true,
            ranking_quality_influence: 0.5,
            ranking_strategy: "relevance_first".to_string(),
            ranking_weight_answer_quality: 1.0,
            ranking_weight_evidence_quality: 1.5,
            ranking_weight_solving_quality: 0.75,
            ranking_weight_unanswered_penalty: 1.0,
            ranking_weight_unsupported_claims_penalty: 1.5,
            ranking_weight_limitations: 0.0,
            ranking_weight_warnings: 0.0,
            ranking_weight_paywall: 0.0,
            ranking_weight_low_citations: 0.0,
            crawler_paused: false,
            priority_seed_mode: "off".to_string(),
            crawl_link_mode: "off".to_string(),
            near_duplicate_detection: "off".to_string(),
            near_duplicate_similarity_threshold: 0.95,
            search_focus_types: Vec::new(),
            search_focus_topics: Vec::new(),
            show_badge_type: true,
            show_badge_topic: true,
            show_badge_confidence: true,
            show_badge_qualities: false,
            show_badge_penalties: false,
            show_badge_limitations: false,
            show_badge_warnings: false,
            show_badge_paywall: false,
            show_badge_citations: false,
            show_badge_relevance: false,
            show_badge_education_level: false,
            show_badge_stance: false,
            show_badge_language: false,
            show_badge_promotional: false,
            show_summary: true,
            show_authors: true,
            show_result_url: true,
            show_detail_sections: true,
            show_section_problems: false,
            show_section_entities: false,
            show_section_related_topics: false,
            max_displayed_types: 12,
            max_displayed_topics: 12,
            landing_page_types: Vec::new(),
            landing_page_topics: Vec::new(),
            document_types: crate::models::default_document_types(),
            non_html_extensions: crate::preprocessing::links::DEFAULT_NON_HTML_EXTENSIONS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            llm_daily_budget_usd: 0.0,
            llm_daily_baseline_prompt_tokens: 0,
            llm_daily_baseline_completion_tokens: 0,
            llm_daily_baseline_cached_tokens: 0,
            llm_daily_baseline_date: String::new(),
            link_only_retention_days: 0,
            link_only_max_count: 0,
            revisit_link_only_before_gc: false,
            min_quality_total_enabled: false,
            min_quality_total: 0.0,
            store_overflow_stubs: true,
        }
    }
}

/// Result of `Settings::daily_budget_gate` - see its doc comment.
#[derive(Debug, Clone, PartialEq)]
pub struct DailyBudgetGate {
    /// `Some((prompt, completion, cached, date))` when the stored daily
    /// baseline is stale (unset, or dated before `today`) and needs to be
    /// rolled forward - the caller (not this pure function/method) is
    /// responsible for actually persisting it via `Store::save_settings`.
    /// `None` when the existing baseline is already dated `today`, i.e.
    /// nothing to roll this tick.
    pub rolled_baseline: Option<(u64, u64, u64, String)>,
    /// LLM spend so far today, measured from whichever baseline is in
    /// effect (the rolled-forward one when `rolled_baseline` is `Some`,
    /// otherwise whatever's already stored in `Settings`).
    pub day_spend_usd: f64,
    /// Whether `day_spend_usd` has reached `Settings.llm_daily_budget_usd`.
    /// Always `false` when that's `0.0` (disabled) - same "0 means
    /// unlimited" convention as `llm_max_budget_usd`.
    pub at_daily_budget_limit: bool,
}

impl Settings {
    /// Pure gate/rollover logic for `llm_daily_budget_usd` - factored out of
    /// `crawler::bot::run_one_tick` so the date-roll-forward and
    /// spend-vs-cap logic is unit-testable without a live database or a
    /// real UTC clock: `today` is passed in (rather than read internally
    /// via `chrono::Utc::now()`) precisely so a test can simulate "a new
    /// day arrived" without needing to actually wait one.
    ///
    /// Rolling the baseline forward here does NOT mutate `self` - this is
    /// a pure read producing a description of what *should* change; the
    /// caller applies `rolled_baseline` to its own mutable `Settings` and
    /// persists it. Keeping the roll itself pure (rather than a `&mut
    /// self` method) is what makes this callable from a test with a bare
    /// `Settings` value and no `Store` at all.
    pub fn daily_budget_gate(&self, snapshot: &RequestStatsSnapshot, today: &str) -> DailyBudgetGate {
        let stale = self.llm_daily_baseline_date != today;
        let (baseline_prompt, baseline_completion, baseline_cached) = if stale {
            (
                snapshot.llm_prompt_tokens,
                snapshot.llm_completion_tokens,
                snapshot.llm_cached_tokens,
            )
        } else {
            (
                self.llm_daily_baseline_prompt_tokens,
                self.llm_daily_baseline_completion_tokens,
                self.llm_daily_baseline_cached_tokens,
            )
        };
        let day_spend_usd = snapshot.llm_cost_usd_since(
            baseline_prompt,
            baseline_completion,
            baseline_cached,
            self.llm_price_per_million_input_tokens,
            self.llm_price_per_million_output_tokens,
        );
        let at_daily_budget_limit = self.llm_daily_budget_usd > 0.0 && day_spend_usd >= self.llm_daily_budget_usd;
        let rolled_baseline = stale.then(|| (baseline_prompt, baseline_completion, baseline_cached, today.to_string()));
        DailyBudgetGate {
            rolled_baseline,
            day_spend_usd,
            at_daily_budget_limit,
        }
    }
}

/// Pure selection logic behind `Store::link_only_gc_candidates` - given
/// every current `link_only` page's URL and `fetched_at` (as Unix
/// milliseconds, to sidestep any bson/chrono conversion-feature question -
/// see that method), plus the GC settings and "now" (also millis), returns
/// which URLs would be GC'd this run, oldest-first. Factored out purely so
/// the "who gets selected" logic is unit-testable with plain synthetic
/// fixtures, independent of Mongo - `link_only_gc_candidates` itself only
/// adapts this to one narrow-projection query.
///
/// Two phases, matching `Settings::link_only_retention_days`/
/// `link_only_max_count`'s doc comments exactly: (a) anything older than
/// `retention_days` (skipped entirely if `retention_days == 0`), then (b) if
/// the *remaining* count (after (a)'s removals) is still over `max_count`,
/// the oldest ones beyond the cap (skipped entirely if `max_count == 0`).
/// Returns an empty list immediately if both are `0` (GC disabled).
pub fn select_link_only_gc_candidates(
    mut pages: Vec<(String, i64)>,
    retention_days: u64,
    max_count: u64,
    now_millis: i64,
) -> Vec<String> {
    if retention_days == 0 && max_count == 0 {
        return Vec::new();
    }
    pages.sort_by_key(|(_, fetched_at)| *fetched_at);

    let mut selected: Vec<String> = Vec::new();
    let mut selected_set: HashSet<String> = HashSet::new();

    if retention_days > 0 {
        // Same `chrono::Duration::days` cutoff style as `Store::delete_stale`,
        // just computed against millis directly rather than a chrono
        // `DateTime` - see this function's own doc comment on why millis.
        let cutoff = now_millis - (retention_days as i64) * 24 * 60 * 60 * 1000;
        for (url, fetched_at) in &pages {
            if *fetched_at < cutoff {
                selected.push(url.clone());
                selected_set.insert(url.clone());
            }
        }
    }

    if max_count > 0 {
        let remaining = pages.len() as u64 - selected.len() as u64;
        if remaining > max_count {
            let excess = remaining - max_count;
            let mut taken = 0u64;
            for (url, _) in &pages {
                if taken >= excess {
                    break;
                }
                if selected_set.contains(url) {
                    continue;
                }
                selected.push(url.clone());
                selected_set.insert(url.clone());
                taken += 1;
            }
        }
    }

    selected
}

/// Whether one topic `part` (already trimmed/lowercased - a single item out
/// of a page's possibly comma-separated `topic` field) should count toward
/// `Store::topic_counts`'s per-badge tally, given `search_focus_topics`.
///
/// Empty `search_focus_topics` means no filtering - everything counts.
/// Otherwise `part` itself must be in the list - `Settings::matches_focus`
/// (used to decide whether a *page* is in scope at all) only requires that
/// a page have *at least one* topic in the focus list, which isn't the same
/// thing: a page tagged `"leadership, finance, entrepreneurship"` passes
/// that page-level check the moment `"leadership"` alone is selected, but
/// `"finance"`/`"entrepreneurship"` still shouldn't count toward their own
/// badges unless they were *also* selected - otherwise a focus list of N
/// topics can surface more than N badges on the landing page.
fn topic_part_matches_focus(part: &str, search_focus_topics: &[String]) -> bool {
    search_focus_topics.is_empty() || search_focus_topics.iter().any(|f| f.eq_ignore_ascii_case(part))
}

/// Remove the seven fields from a serialized page's nested `analysis`
/// object that duplicate `StoredPage`'s own top-level fields: title,
/// summary, type, topic, questions, answers, claims. `analysis` (the full
/// LLM response, kept verbatim for fields nothing else surfaces - entities,
/// stance, confidence, the quality breakdown, etc.) otherwise carries a
/// second copy of each, roughly doubling their stored size for zero
/// benefit - every query, the text index, ranking, and every template read
/// the top-level copies exclusively (confirmed nothing in this codebase
/// reads them via `.analysis.*`). Used only at the one write path
/// (`Store::upsert`) rather than on `DocumentAnalysis` itself, since that
/// type is also the direct `/api/analyze` response body, which must keep
/// returning the full schema callers already depend on. Reading a page
/// back is unaffected either way: every field this removes has
/// `#[serde(default)]` on `DocumentAnalysis`, so an older document that
/// still has them and a fresh one that no longer does both deserialize
/// identically. A no-op if `doc` has no `analysis` sub-document (shouldn't
/// happen for a real `StoredPage`, but not worth failing over).
fn strip_duplicate_analysis_fields(doc: &mut mongodb::bson::Document) {
    if let Ok(analysis_doc) = doc.get_document_mut("analysis") {
        for key in ["title", "summary", "type", "topic", "questions", "answers", "claims"] {
            analysis_doc.remove(key);
        }
    }
}

impl Store {
    /// Connect to MongoDB and ensure required indexes exist.
    pub async fn connect(config: &DbConfig) -> Result<Self, String> {
        let mut options = ClientOptions::parse(&config.uri)
            .await
            .map_err(|e| format!("Failed to parse MongoDB URI: {}", e))?;
        options.app_name = Some("clairity".to_string());

        let client = Client::with_options(options)
            .map_err(|e| format!("Failed to create MongoDB client: {}", e))?;

        let database = client.database(&config.database);
        let pages: Collection<StoredPage> = database.collection("pages");
        let excluded_patterns: Collection<ExcludedPattern> =
            database.collection("excluded_patterns");
        let meta: Collection<mongodb::bson::Document> = database.collection("meta");
        let llm_jobs: Collection<mongodb::bson::Document> = database.collection("llm_jobs");
        let batch_jobs: Collection<mongodb::bson::Document> = database.collection("llm_batch_jobs");
        let batch_pending: Collection<mongodb::bson::Document> = database.collection("llm_batch_pending");

        let store = Self {
            pages,
            excluded_patterns,
            meta,
            llm_jobs,
            batch_jobs,
            batch_pending,
        };
        store.ensure_indexes().await?;
        store.backfill_untitled_status().await;
        Ok(store)
    }

    /// Insert a single-request LLM job before calling the provider. Repeating
    /// the same ID is idempotent only when the original request is identical.
    pub async fn save_llm_job(
        &self,
        job_id: &str,
        provider: &str,
        model: Option<&str>,
        idempotency_key: &str,
        request: &mongodb::bson::Document,
    ) -> Result<(), String> {
        if job_id.trim().is_empty() || provider.trim().is_empty() || idempotency_key.trim().is_empty() {
            return Err("Cannot persist an LLM job without job ID, provider, and stable idempotency key".to_string());
        }
        let now_ms = Utc::now().timestamp_millis();
        self.llm_jobs.update_one(
            doc! { "_id": job_id },
            doc! { "$setOnInsert": {
                "status": "queued",
                "provider": provider,
                "model": model,
                "idempotency_key": idempotency_key,
                "provider_request_id": mongodb::bson::Bson::Null,
                "request": request.clone(),
                "result": mongodb::bson::Bson::Null,
                "error": mongodb::bson::Bson::Null,
                "created_at_ms": now_ms,
                "updated_at_ms": now_ms,
                "completed_at_ms": mongodb::bson::Bson::Null,
                "schema_version": 1_i32,
            }},
        ).upsert(true).await
          .map_err(|e| format!("Failed to persist LLM job {}: {}", job_id, e))?;

        let stored = self.llm_jobs.find_one(doc! { "_id": job_id }).await
            .map_err(|e| format!("Failed to verify LLM job {}: {}", job_id, e))?
            .ok_or_else(|| format!("LLM job {} disappeared after upsert", job_id))?;
        let durable: DurableLlmJob = mongodb::bson::from_document(stored)
            .map_err(|e| format!("Persisted LLM job {} is invalid: {}", job_id, e))?;
        if durable.provider != provider
            || durable.model.as_deref() != model
            || durable.idempotency_key.as_deref() != Some(idempotency_key)
            || durable.request != *request
        {
            return Err(format!("Durable LLM job key collision: {} identifies a different request or idempotency key", job_id));
        }
        Ok(())
    }

    /// Mark a single request as actively executing. Idempotent for a job
    /// already in this state; terminal states cannot be reopened accidentally.
    pub async fn mark_llm_job_running(&self, job_id: &str, execution_owner: &str) -> Result<(), String> {
        let result = self.llm_jobs.update_one(
            doc! { "_id": job_id, "status": "queued" },
            doc! { "$set": { "status": "running", "execution_owner": execution_owner, "updated_at_ms": Utc::now().timestamp_millis() } },
        ).await.map_err(|e| format!("Failed to start LLM job {}: {}", job_id, e))?;
        if result.matched_count == 0 {
            let existing = self.llm_jobs.find_one(doc! { "_id": job_id }).await
                .map_err(|e| format!("Failed to verify LLM job {}: {}", job_id, e))?;
            if existing.as_ref().and_then(|d| d.get_str("status").ok()) == Some("running") {
                return Ok(());
            }
            return Err(format!("LLM job {} is missing or is not queued", job_id));
        }
        Ok(())
    }

    /// Atomically claim a queued single-request job for exactly one recovery
    /// worker. Unlike mark_llm_job_running, this deliberately does not treat an
    /// already-running record as success: that would let two workers submit it.
    pub async fn claim_queued_llm_job(&self, job_id: &str, execution_owner: &str) -> Result<bool, String> {
        let result = self.llm_jobs.update_one(
            doc! { "_id": job_id, "status": "queued" },
            doc! { "$set": { "status": "running", "execution_owner": execution_owner,
                "updated_at_ms": Utc::now().timestamp_millis() } },
        ).await.map_err(|e| format!("Failed to claim queued LLM job {}: {}", job_id, e))?;
        Ok(result.modified_count == 1)
    }

    /// Persist the provider's completion/message ID immediately after a successful
    /// synchronous response and before parsing or completing the durable job.
    /// The ID is immutable: retries may confirm the same value but cannot replace it.
    pub async fn record_llm_provider_request_id(
        &self,
        job_id: &str,
        provider_request_id: &str,
    ) -> Result<(), String> {
        if provider_request_id.trim().is_empty() {
            return Err("Cannot persist an empty provider request ID".to_string());
        }
        let update = self.llm_jobs.update_one(
            doc! {
                "_id": job_id,
                "status": "running",
                "$or": [
                    { "provider_request_id": { "$exists": false } },
                    { "provider_request_id": mongodb::bson::Bson::Null },
                    { "provider_request_id": provider_request_id },
                ],
            },
            doc! { "$set": {
                "provider_request_id": provider_request_id,
                "updated_at_ms": Utc::now().timestamp_millis(),
            }},
        ).await.map_err(|e| format!("Failed to persist provider request ID for {}: {}", job_id, e))?;
        if update.matched_count == 0 {
            return Err(format!(
                "Cannot persist provider request ID for {}: job is missing, not running, or already has a different provider ID",
                job_id
            ));
        }
        Ok(())
    }

    /// Preserve a submitted batch as ambiguous when polling/result retrieval
    /// is interrupted. A provider may still be processing or may have completed;
    /// never turn that state into a failed job that can be blindly resubmitted.
    pub async fn mark_llm_job_ambiguous(&self, job_id: &str, reason: &str) -> Result<(), String> {
        let update = self.llm_jobs.update_one(
            doc! { "_id": job_id, "status": "running" },
            doc! { "$set": {
                "status": "ambiguous",
                "error": reason,
                "reconciliation_outcome": "still_unknown",
                "updated_at_ms": Utc::now().timestamp_millis(),
            }},
        ).await.map_err(|e| format!("Failed to preserve ambiguous LLM job {}: {}", job_id, e))?;
        if update.matched_count == 0 {
            return Err(format!("Cannot mark LLM job {} ambiguous: it is not running", job_id));
        }
        Ok(())
    }

    /// Persist the provider batch ID before polling. The ID is immutable so a
    /// retry/reconciliation cannot silently switch a durable job to another batch.
    pub async fn record_llm_provider_batch_id(
        &self,
        job_id: &str,
        batch_id: &str,
    ) -> Result<(), String> {
        if batch_id.trim().is_empty() {
            return Err("Cannot persist an empty provider batch ID".to_string());
        }
        let update = self.llm_jobs.update_one(
            doc! {
                "_id": job_id,
                "status": { "$in": ["running", "ambiguous"] },
                "$or": [
                    { "provider_batch_id": { "$exists": false } },
                    { "provider_batch_id": mongodb::bson::Bson::Null },
                    { "provider_batch_id": batch_id },
                ],
            },
            doc! { "$set": {
                "provider_batch_id": batch_id,
                "updated_at_ms": Utc::now().timestamp_millis(),
            }},
        ).await.map_err(|e| format!("Failed to persist provider batch ID for {}: {}", job_id, e))?;
        if update.matched_count == 0 {
            return Err(format!(
                "Cannot persist provider batch ID for {}: job is missing, not active, or already has a different batch ID",
                job_id
            ));
        }
        Ok(())
    }

    /// Store the provider result before returning it to the caller.
    pub async fn complete_llm_job(&self, job_id: &str, result_doc: &mongodb::bson::Document) -> Result<(), String> {
        let now_ms = Utc::now().timestamp_millis();
        let update = self.llm_jobs.update_one(
            doc! { "_id": job_id, "status": { "$in": ["queued", "running"] } },
            doc! { "$set": { "status": "completed", "result": result_doc.clone(), "error": mongodb::bson::Bson::Null,
                "updated_at_ms": now_ms, "completed_at_ms": now_ms } },
        ).await.map_err(|e| format!("Failed to persist result for LLM job {}: {}", job_id, e))?;
        if update.matched_count == 0 {
            let existing = self.llm_jobs.find_one(doc! { "_id": job_id }).await
                .map_err(|e| format!("Failed to verify completed LLM job {}: {}", job_id, e))?;
            if existing.as_ref().and_then(|d| d.get_str("status").ok()) == Some("completed")
                && existing.as_ref().and_then(|d| d.get_document("result").ok()) == Some(result_doc) {
                return Ok(());
            }
            return Err(format!("LLM job {} is missing, terminal, or has a conflicting result", job_id));
        }
        Ok(())
    }

    /// Record a terminal request error without deleting the original request.
    pub async fn fail_llm_job(&self, job_id: &str, error: &str) -> Result<(), String> {
        let now_ms = Utc::now().timestamp_millis();
        let update = self.llm_jobs.update_one(
            doc! { "_id": job_id, "status": { "$in": ["queued", "running"] } },
            doc! { "$set": { "status": "failed", "error": error, "updated_at_ms": now_ms, "completed_at_ms": now_ms } },
        ).await.map_err(|e| format!("Failed to persist failure for LLM job {}: {}", job_id, e))?;
        if update.matched_count == 0 {
            return Err(format!("LLM job {} is missing or already terminal", job_id));
        }
        Ok(())
    }

    /// Reconcile single-request jobs left non-terminal by a process restart.
    /// A queued job is known not to have entered provider execution and remains
    /// safe for a future retry. A running job is ambiguous: the provider may
    /// have accepted/completed it before the process died, so never resubmit it
    /// automatically (that could duplicate a billable request).
    pub async fn recover_interrupted_llm_jobs(&self, current_owner: &str) -> Result<Vec<DurableLlmJob>, String> {
        let now_ms = Utc::now().timestamp_millis();
        self.llm_jobs.update_many(
            doc! { "status": "running", "execution_owner": { "$ne": current_owner } },
            doc! { "$set": {
                "status": "ambiguous",
                "error": "Process restarted while provider execution was in progress; provider outcome is unknown and automatic retry is unsafe",
                "updated_at_ms": now_ms,
            } },
        ).await.map_err(|e| format!("Failed to classify interrupted LLM jobs: {}", e))?;

        let mut cursor = self.llm_jobs.find(doc! { "status": { "$in": ["queued", "ambiguous"] } }).await
            .map_err(|e| format!("Failed to load recovered LLM jobs: {}", e))?;
        let mut jobs = Vec::new();
        while let Some(document) = cursor.try_next().await
            .map_err(|e| format!("Failed to read recovered LLM jobs: {}", e))? {
            jobs.push(mongodb::bson::from_document(document)
                .map_err(|e| format!("Invalid recovered LLM job: {}", e))?);
        }
        Ok(jobs)
    }

    /// Record a reconciliation observation without making an ambiguous job
    /// eligible for dispatch. Unknown and Pending remain ambiguous.
    pub async fn record_llm_reconciliation_outcome(
        &self,
        job_id: &str,
        outcome: &str,
    ) -> Result<(), String> {
        if !matches!(outcome, "pending" | "still_unknown") {
            return Err(format!("Invalid non-terminal reconciliation outcome: {}", outcome));
        }
        let now_ms = Utc::now().timestamp_millis();
        let update = self.llm_jobs.update_one(
            doc! { "_id": job_id, "status": "ambiguous" },
            doc! { "$set": {
                "reconciliation_outcome": outcome,
                "reconciliation_checked_at_ms": now_ms,
                "updated_at_ms": now_ms,
            }},
        ).await.map_err(|e| format!("Failed to record reconciliation outcome for {}: {}", job_id, e))?;
        if update.matched_count == 0 {
            return Err(format!("Ambiguous LLM job {} changed state during reconciliation", job_id));
        }
        Ok(())
    }

    /// Only authoritative provider evidence that a request was not accepted
    /// may move it back to queued, where the normal single-claim retry path
    /// can safely dispatch it.
    pub async fn mark_ambiguous_llm_job_not_accepted(&self, job_id: &str) -> Result<(), String> {
        let now_ms = Utc::now().timestamp_millis();
        let update = self.llm_jobs.update_one(
            doc! { "_id": job_id, "status": "ambiguous" },
            doc! { "$set": {
                "status": "queued",
                "reconciliation_outcome": "not_accepted",
                "reconciliation_checked_at_ms": now_ms,
                "error": "Provider reconciliation established that the original request was not accepted",
                "updated_at_ms": now_ms,
            }},
        ).await.map_err(|e| format!("Failed to record not-accepted outcome for {}: {}", job_id, e))?;
        if update.matched_count == 0 {
            return Err(format!("Ambiguous LLM job {} changed state during reconciliation", job_id));
        }
        Ok(())
    }

    /// Persist a provider-retrieved original response for an ambiguous job.
    /// This path never re-dispatches the request.
    pub async fn complete_reconciled_llm_job(
        &self,
        job_id: &str,
        result_doc: &mongodb::bson::Document,
    ) -> Result<(), String> {
        let now_ms = Utc::now().timestamp_millis();
        let update = self.llm_jobs.update_one(
            doc! { "_id": job_id, "status": "ambiguous" },
            doc! { "$set": {
                "status": "completed",
                "result": result_doc.clone(),
                "error": mongodb::bson::Bson::Null,
                "reconciliation_outcome": "completed",
                "reconciliation_checked_at_ms": now_ms,
                "updated_at_ms": now_ms,
                "completed_at_ms": now_ms,
            }},
        ).await.map_err(|e| format!("Failed to persist reconciled result for {}: {}", job_id, e))?;
        if update.matched_count == 0 {
            return Err(format!("Ambiguous LLM job {} changed state during reconciliation", job_id));
        }
        Ok(())
    }

    /// Resolve an ambiguous job through an explicit administrator decision.
    /// "retry" requires an explicit duplicate-billing acknowledgement and returns
    /// the job to the normal exclusive-claim queue. "dismiss" closes the record
    /// as operator-resolved-unknown without pretending that the provider completed it.
    pub async fn resolve_ambiguous_llm_job_by_operator(
        &self,
        job_id: &str,
        decision: &str,
        duplicate_billing_acknowledged: bool,
    ) -> Result<(), String> {
        if !matches!(decision, "retry" | "dismiss") {
            return Err("Operator decision must be 'retry' or 'dismiss'".to_string());
        }
        if decision == "retry" && !duplicate_billing_acknowledged {
            return Err("Retry requires explicit acknowledgement that duplicate provider billing is possible".to_string());
        }
        let now_ms = Utc::now().timestamp_millis();
        let (status, resolution, error) = if decision == "retry" {
            ("queued", "operator_authorized_retry", "Administrator authorized retry; original provider outcome remains unknown")
        } else {
            ("operator_resolved_unknown", "operator_dismissed_unknown", "Administrator closed unresolved job without asserting provider completion")
        };
        let update = self.llm_jobs.update_one(
            doc! { "_id": job_id, "status": "ambiguous" },
            doc! { "$set": {
                "status": status,
                "operator_resolution": resolution,
                "operator_resolved_at_ms": now_ms,
                "operator_resolved_by": "admin",
                "reconciliation_outcome": resolution,
                "reconciliation_checked_at_ms": now_ms,
                "error": error,
                "updated_at_ms": now_ms,
            }},
        ).await.map_err(|e| format!("Failed to resolve ambiguous LLM job {}: {}", job_id, e))?;
        if update.matched_count == 0 {
            return Err(format!("LLM job {} is not ambiguous or was already resolved", job_id));
        }
        Ok(())
    }

    /// Return all single-request jobs which did not reach a terminal state.
    pub async fn load_unresolved_llm_jobs(&self) -> Result<Vec<DurableLlmJob>, String> {
        let mut cursor = self.llm_jobs.find(doc! { "status": { "$in": ["queued", "running", "ambiguous"] } }).await
            .map_err(|e| format!("Failed to query unresolved LLM jobs: {}", e))?;
        let mut jobs = Vec::new();
        while let Some(document) = cursor.try_next().await
            .map_err(|e| format!("Failed to read unresolved LLM jobs: {}", e))? {
            jobs.push(mongodb::bson::from_document(document)
                .map_err(|e| format!("Invalid durable LLM job: {}", e))?);
        }
        Ok(jobs)
    }

    /// Persist one fully-preprocessed page waiting for batch submission.
    /// Canonical URL is the stable key, so duplicate crawls replace one item.
    pub async fn save_pending_batch_page(&self, page: &PendingPage) -> Result<(), String> {
        let canonical_url = page.canonical_url.clone();
        let page = mongodb::bson::to_bson(page)
            .map_err(|e| format!("Failed to serialize pending batch page: {}", e))?;
        self.batch_pending
            .update_one(
                doc! { "_id": canonical_url },
                doc! { "$set": { "page": page } },
            )
            .upsert(true)
            .await
            .map_err(|e| format!("Failed to persist pending batch page: {}", e))?;
        Ok(())
    }

    /// Restore buffered pages, excluding any already represented by a durable
    /// submitting/submitted batch record. This makes the handoff safe if the
    /// process died after writing the batch record but before cleanup.
    pub async fn load_pending_batch_pages(&self) -> Result<Vec<PendingPage>, String> {
        let mut active = self.batch_jobs
            .find(doc! { "status": { "$in": ["submitting", "submitted"] } })
            .await
            .map_err(|e| format!("Failed to query active LLM batches: {}", e))?;
        let mut active_urls = HashSet::new();
        while let Some(document) = active.try_next().await
            .map_err(|e| format!("Failed to read active LLM batches: {}", e))? {
            if let Some(value) = document.get("pages").cloned() {
                let pages: Vec<PendingPage> = mongodb::bson::from_bson(value)
                    .map_err(|e| format!("Failed to deserialize active batch pages: {}", e))?;
                active_urls.extend(pages.into_iter().map(|p| p.canonical_url));
            }
        }

        let mut cursor = self.batch_pending.find(doc! {}).await
            .map_err(|e| format!("Failed to query pending LLM batch pages: {}", e))?;
        let mut pages = Vec::new();
        while let Some(document) = cursor.try_next().await
            .map_err(|e| format!("Failed to read pending LLM batch pages: {}", e))? {
            let Some(value) = document.get("page").cloned() else { continue; };
            let page: PendingPage = mongodb::bson::from_bson(value)
                .map_err(|e| format!("Failed to deserialize a pending LLM batch page: {}", e))?;
            if !active_urls.contains(&page.canonical_url) {
                pages.push(page);
            }
        }
        Ok(pages)
    }

    /// Delete pending-buffer copies only after their corresponding batch has
    /// completed successfully. The active batch record remains the recovery
    /// source until this cleanup succeeds.
    pub async fn delete_pending_batch_pages(&self, pages: &[PendingPage]) -> Result<(), String> {
        let urls: Vec<String> = pages.iter().map(|p| p.canonical_url.clone()).collect();
        if urls.is_empty() { return Ok(()); }
        self.batch_pending
            .delete_many(doc! { "_id": { "$in": urls } })
            .await
            .map_err(|e| format!("Failed to delete completed pending batch pages: {}", e))?;
        Ok(())
    }

    /// Persist the complete payload for a provider batch before submitting it.
    /// The initial `submitting` state deliberately records the pages before the
    /// external side effect, so a crash cannot silently discard the work.
    pub async fn save_batch_job(
        &self,
        job_key: &str,
        pages: &[PendingPage],
        submitted_at: DateTime<Utc>,
        status: &str,
    ) -> Result<(), String> {
        if job_key.trim().is_empty() {
            return Err("Cannot persist an LLM batch without a job key".to_string());
        }
        if pages.is_empty() {
            return Err(format!("Cannot persist empty LLM batch {}", job_key));
        }
        if status != "submitting" {
            return Err(format!(
                "A new durable LLM batch must start in 'submitting' state, got '{}'",
                status
            ));
        }

        let mut page_urls = HashSet::with_capacity(pages.len());
        for page in pages {
            if page.canonical_url.trim().is_empty() {
                return Err(format!("LLM batch {} contains a page without a canonical URL", job_key));
            }
            if !page_urls.insert(page.canonical_url.as_str()) {
                return Err(format!(
                    "LLM batch {} contains duplicate canonical URL {}",
                    job_key, page.canonical_url
                ));
            }
        }

        let now_ms = Utc::now().timestamp_millis();
        let pages_bson = mongodb::bson::to_bson(pages)
            .map_err(|e| format!("Failed to serialize LLM batch pages: {}", e))?;

        // This is an insert-if-absent operation, not an overwrite. In
        // particular, retrying this method must never reset a provider ID or
        // erase page checkpoints written after the original submission.
        self.batch_jobs
            .update_one(
                doc! { "_id": job_key },
                doc! { "$setOnInsert": {
                    "status": "submitting",
                    "pages": pages_bson.clone(),
                    "submitted_at_ms": submitted_at.timestamp_millis(),
                    "completed_page_indices": Vec::<i64>::new(),
                    "schema_version": 1_i32,
                    "created_at_ms": now_ms,
                    "updated_at_ms": now_ms,
                }},
            )
            .upsert(true)
            .await
            .map_err(|e| format!("Failed to persist LLM batch job: {}", e))?;

        // A deterministic key must always refer to the same payload. Reject
        // accidental key collisions rather than silently changing the work
        // represented by an already-submitted provider job.
        let existing = self.batch_jobs
            .find_one(doc! { "_id": job_key })
            .await
            .map_err(|e| format!("Failed to verify persisted LLM batch {}: {}", job_key, e))?
            .ok_or_else(|| format!("Persisted LLM batch {} disappeared after upsert", job_key))?;
        let existing_record: DurableBatchJob = mongodb::bson::from_document(existing)
            .map_err(|e| format!("Persisted LLM batch {} has an invalid record: {}", job_key, e))?;
        let existing_pages = mongodb::bson::to_bson(&existing_record.pages)
            .map_err(|e| format!("Failed to verify persisted LLM batch {}: {}", job_key, e))?;
        if existing_pages != pages_bson {
            return Err(format!(
                "Durable LLM batch key collision: {} already identifies a different page payload",
                job_key
            ));
        }
        if !matches!(existing_record.status.as_str(), "submitting" | "submitted") {
            return Err(format!(
                "Durable LLM batch {} has unexpected state '{}'",
                job_key, existing_record.status
            ));
        }
        Ok(())
    }

    /// Return durable submissions whose provider ID was not recorded.
    /// These are reconciled by provider metadata; they are never blindly retried.
    pub async fn load_unresolved_batch_job_keys(&self) -> Result<Vec<String>, String> {
        let mut cursor = self.batch_jobs
            .find(doc! { "status": "submitting" })
            .await
            .map_err(|e| format!("Failed to query unresolved LLM batches: {}", e))?;
        let mut keys = Vec::new();
        while let Some(document) = cursor.try_next().await
            .map_err(|e| format!("Failed to read unresolved LLM batches: {}", e))? {
            if let Ok(key) = document.get_str("_id") {
                if !key.is_empty() { keys.push(key.to_string()); }
            }
        }
        Ok(keys)
    }

    /// Return every durable batch job key, regardless of lifecycle state.
    /// Used to detect provider-side Clairity jobs whose MongoDB record is missing.
    pub async fn load_all_batch_job_keys(&self) -> Result<Vec<String>, String> {
        let mut cursor = self.batch_jobs
            .find(doc! {})
            .projection(doc! { "_id": 1 })
            .await
            .map_err(|e| format!("Failed to query durable LLM batch jobs: {}", e))?;
        let mut keys = Vec::new();
        while let Some(document) = cursor.try_next().await
            .map_err(|e| format!("Failed to read durable LLM batch jobs: {}", e))? {
            if let Ok(key) = document.get_str("_id") {
                if !key.is_empty() { keys.push(key.to_string()); }
            }
        }
        Ok(keys)
    }

    /// Attach the provider's batch ID only after it has accepted the job.
    pub async fn mark_batch_job_submitted(&self, job_key: &str, batch_id: &str) -> Result<(), String> {
        if job_key.trim().is_empty() || batch_id.trim().is_empty() {
            return Err("Cannot mark an LLM batch submitted without both job key and provider batch ID".to_string());
        }

        let now_ms = Utc::now().timestamp_millis();
        let result = self.batch_jobs
            .update_one(
                doc! { "_id": job_key, "status": "submitting" },
                doc! { "$set": {
                    "status": "submitted",
                    "batch_id": batch_id,
                    "updated_at_ms": now_ms,
                    "schema_version": 1_i32,
                }},
            )
            .await
            .map_err(|e| format!("Failed to record provider batch ID: {}", e))?;

        if result.matched_count == 0 {
            // Make the operation safely repeatable after an uncertain MongoDB
            // acknowledgement, but reject missing records and conflicting IDs.
            let existing = self.batch_jobs
                .find_one(doc! { "_id": job_key })
                .await
                .map_err(|e| format!("Failed to verify provider batch ID for {}: {}", job_key, e))?;
            match existing {
                Some(doc)
                    if doc.get_str("status").ok() == Some("submitted")
                        && doc.get_str("batch_id").ok() == Some(batch_id) => Ok(()),
                Some(doc) => Err(format!(
                    "Cannot attach provider batch ID to {}: existing state is '{}' with batch ID '{}'",
                    job_key,
                    doc.get_str("status").unwrap_or("unknown"),
                    doc.get_str("batch_id").unwrap_or("missing")
                )),
                None => Err(format!(
                    "Cannot attach provider batch ID to {}: durable job record does not exist",
                    job_key
                )),
            }?;
        }
        Ok(())
    }

    /// Restore only jobs with a known provider ID. A leftover `submitting`
    /// record is intentionally not resubmitted automatically: the provider may
    /// have accepted it just before the process died, and blind retry could bill
    /// twice. Such records remain in Mongo for manual reconciliation.
    pub async fn load_submitted_batch_jobs(
        &self,
    ) -> Result<Vec<(String, String, Vec<PendingPage>, DateTime<Utc>, Vec<usize>)>, String> {
        let mut cursor = self.batch_jobs
            .find(doc! { "status": "submitted" })
            .await
            .map_err(|e| format!("Failed to query persisted LLM batches: {}", e))?;
        let mut jobs = Vec::new();
        while let Some(document) = cursor.try_next().await
            .map_err(|e| format!("Failed to read persisted LLM batches: {}", e))? {
            let job_key = document.get_str("_id").unwrap_or_default().to_string();
            let batch_id = document.get_str("batch_id").unwrap_or_default().to_string();
            let Some(pages_value) = document.get("pages").cloned() else { continue; };
            let pages: Vec<PendingPage> = mongodb::bson::from_bson(pages_value)
                .map_err(|e| format!("Failed to deserialize persisted batch {}: {}", job_key, e))?;
            let submitted_ms = document.get_i64("submitted_at_ms").unwrap_or_else(|_| Utc::now().timestamp_millis());
            let submitted_at = DateTime::<Utc>::from_timestamp_millis(submitted_ms).unwrap_or_else(Utc::now);
            let completed_page_indices = document
                .get_array("completed_page_indices")
                .map(|values| values.iter().filter_map(|v| v.as_i64().map(|n| n as usize)).collect())
                .unwrap_or_else(|_| Vec::new());
            if !job_key.is_empty() && !batch_id.is_empty() {
                jobs.push((job_key, batch_id, pages, submitted_at, completed_page_indices));
            }
        }
        Ok(jobs)
    }

    /// Persist the complete provider response before processing any page.
    /// Existing payloads are immutable: a retry must consume the same snapshot.
    pub async fn save_batch_result_payload(
        &self,
        job_key: &str,
        results: &[crate::llm::BatchResult],
    ) -> Result<(), String> {
        let payload = mongodb::bson::to_bson(results)
            .map_err(|e| format!("Failed to serialize results for batch {}: {}", job_key, e))?;
        let now_ms = Utc::now().timestamp_millis();
        self.batch_jobs.update_one(
            doc! { "_id": job_key, "status": "submitted", "result_payload": { "$exists": false } },
            doc! { "$set": { "result_payload": payload.clone(), "result_fetched_at_ms": now_ms, "updated_at_ms": now_ms } },
        ).await.map_err(|e| format!("Failed to persist results for batch {}: {}", job_key, e))?;

        let stored = self.batch_jobs.find_one(doc! { "_id": job_key }).await
            .map_err(|e| format!("Failed to verify persisted results for batch {}: {}", job_key, e))?
            .ok_or_else(|| format!("Batch {} disappeared after result persistence", job_key))?;
        let stored_payload = stored.get("result_payload")
            .ok_or_else(|| format!("Batch {} has no persisted result payload", job_key))?;
        if *stored_payload != payload {
            return Err(format!("Batch {} already has a different persisted result payload", job_key));
        }
        Ok(())
    }

    /// Load the immutable result snapshot, if the provider results were fetched before.
    pub async fn load_batch_result_payload(
        &self,
        job_key: &str,
    ) -> Result<Option<Vec<crate::llm::BatchResult>>, String> {
        let stored = self.batch_jobs.find_one(doc! { "_id": job_key, "status": "submitted" }).await
            .map_err(|e| format!("Failed to load results for batch {}: {}", job_key, e))?;
        let Some(stored) = stored else { return Ok(None); };
        let Some(payload) = stored.get("result_payload").cloned() else { return Ok(None); };
        mongodb::bson::from_bson(payload)
            .map(Some)
            .map_err(|e| format!("Persisted result payload for batch {} is invalid: {}", job_key, e))
    }

    /// Durably checkpoint one page after its result is stored (or a terminal
    /// per-page analysis error is recorded). The set update makes duplicate
    /// acknowledgements harmless.
    pub async fn mark_batch_page_completed(&self, job_key: &str, page_index: usize) -> Result<(), String> {
        let result = self.batch_jobs
            .update_one(
                doc! { "_id": job_key, "status": "submitted" },
                doc! { "$addToSet": { "completed_page_indices": page_index as i64 },
                       "$set": { "updated_at_ms": Utc::now().timestamp_millis() } },
            )
            .await
            .map_err(|e| format!("Failed to checkpoint batch page {} in {}: {}", page_index, job_key, e))?;
        if result.matched_count == 0 {
            return Err(format!(
                "Cannot checkpoint page {}: submitted LLM batch {} was not found",
                page_index, job_key
            ));
        }
        Ok(())
    }

    /// Remove a durable job only after it has been completed or deliberately
    /// moved back to the crawler's retry path.
    pub async fn delete_batch_job(&self, job_key: &str) -> Result<(), String> {
        self.batch_jobs
            .delete_one(doc! { "_id": job_key })
            .await
            .map_err(|e| format!("Failed to delete persisted LLM batch {}: {}", job_key, e))?;
        Ok(())
    }

    /// Load the persisted request counters, if any (defaults to all zero
    /// for a fresh database).
    pub async fn load_stats(&self) -> Result<RequestStatsSnapshot, String> {
        let doc = self
            .meta
            .find_one(doc! { "_id": STATS_DOC_ID })
            .await
            .map_err(|e| format!("Failed to load stats: {}", e))?;
        let Some(doc) = doc else {
            return Ok(RequestStatsSnapshot::default());
        };
        Ok(RequestStatsSnapshot {
            analyze_requests: doc.get_i64("analyze_requests").unwrap_or(0) as u64,
            search_requests: doc.get_i64("search_requests").unwrap_or(0) as u64,
            tokens_issued: doc.get_i64("tokens_issued").unwrap_or(0) as u64,
            pages_indexed: doc.get_i64("pages_indexed").unwrap_or(0) as u64,
            pages_skipped: doc.get_i64("pages_skipped").unwrap_or(0) as u64,
            pages_failed: doc.get_i64("pages_failed").unwrap_or(0) as u64,
            llm_prompt_tokens: doc.get_i64("llm_prompt_tokens").unwrap_or(0) as u64,
            llm_completion_tokens: doc.get_i64("llm_completion_tokens").unwrap_or(0) as u64,
            llm_cached_tokens: doc.get_i64("llm_cached_tokens").unwrap_or(0) as u64,
            words_analyzed: doc.get_i64("words_analyzed").unwrap_or(0) as u64,
        })
    }

    /// Persist the current request counters, overwriting whatever was
    /// stored before.
    pub async fn save_stats(&self, stats: &RequestStatsSnapshot) -> Result<(), String> {
        self.meta
            .update_one(
                doc! { "_id": STATS_DOC_ID },
                doc! { "$set": {
                    "analyze_requests": stats.analyze_requests as i64,
                    "search_requests": stats.search_requests as i64,
                    "tokens_issued": stats.tokens_issued as i64,
                    "pages_indexed": stats.pages_indexed as i64,
                    "pages_skipped": stats.pages_skipped as i64,
                    "pages_failed": stats.pages_failed as i64,
                    "llm_prompt_tokens": stats.llm_prompt_tokens as i64,
                    "llm_completion_tokens": stats.llm_completion_tokens as i64,
                    "llm_cached_tokens": stats.llm_cached_tokens as i64,
                    "words_analyzed": stats.words_analyzed as i64,
                } },
            )
            .upsert(true)
            .await
            .map_err(|e| format!("Failed to save stats: {}", e))?;
        Ok(())
    }

    /// Load admin-configurable runtime settings, if any (defaults if
    /// nothing's been saved yet).
    pub async fn load_settings(&self) -> Result<Settings, String> {
        let doc = self
            .meta
            .find_one(doc! { "_id": SETTINGS_DOC_ID })
            .await
            .map_err(|e| format!("Failed to load settings: {}", e))?;
        let defaults = Settings::default();
        let Some(doc) = doc else {
            return Ok(defaults);
        };
        let allowed_languages = doc
            .get_str("allowed_languages")
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let search_focus_types = doc
            .get_str("search_focus_types")
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let search_focus_topics = doc
            .get_str("search_focus_topics")
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let landing_page_types = doc
            .get_str("landing_page_types")
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let landing_page_topics = doc
            .get_str("landing_page_topics")
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let document_types: Vec<String> = doc
            .get_str("document_types")
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        // Unlike allowed_languages/search_focus_*, empty here isn't a
        // meaningful "no filter" state - the LLM schema needs at least one
        // allowed type - so fall back to the default list rather than
        // sending the LLM an empty `One of: , or null`.
        let document_types = if document_types.is_empty() {
            defaults.document_types.clone()
        } else {
            document_types
        };
        let non_html_extensions: Vec<String> = doc
            .get_str("non_html_extensions")
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let non_html_extensions = if non_html_extensions.is_empty() {
            defaults.non_html_extensions.clone()
        } else {
            non_html_extensions
        };
        Ok(Settings {
            max_concurrent_domains: doc
                .get_i64("max_concurrent_domains")
                .unwrap_or(defaults.max_concurrent_domains as i64)
                .max(1) as usize,
            crawl_interval_secs: doc
                .get_i64("crawl_interval_secs")
                .unwrap_or(defaults.crawl_interval_secs as i64)
                .max(0) as u64,
            max_indexed_pages: doc
                .get_i64("max_indexed_pages")
                .unwrap_or(defaults.max_indexed_pages as i64)
                .max(0) as u64,
            crawl_scope_override: doc
                .get_str("crawl_scope_override")
                .map(|s| s.to_lowercase())
                .unwrap_or(defaults.crawl_scope_override),
            max_queue_size: doc
                .get_i64("max_queue_size")
                .unwrap_or(defaults.max_queue_size as i64)
                .max(1) as usize,
            max_queue_domains: doc
                .get_i64("max_queue_domains")
                .unwrap_or(defaults.max_queue_domains as i64)
                .max(0) as usize,
            random_order: doc.get_bool("random_order").unwrap_or(defaults.random_order),
            require_title: doc.get_bool("require_title").unwrap_or(defaults.require_title),
            count_usable_only: doc
                .get_bool("count_usable_only")
                .unwrap_or(defaults.count_usable_only),
            respect_robots_txt: doc
                .get_bool("respect_robots_txt")
                .unwrap_or(defaults.respect_robots_txt),
            link_density_threshold: doc
                .get_f64("link_density_threshold")
                .unwrap_or(defaults.link_density_threshold)
                .max(0.0),
            allowed_languages,
            require_html_lang_match: doc.get_bool("require_html_lang_match").unwrap_or(defaults.require_html_lang_match),
            max_content_words: doc
                .get_i64("max_content_words")
                .unwrap_or(defaults.max_content_words as i64)
                .max(0) as usize,
            min_content_words: doc
                .get_i64("min_content_words")
                .unwrap_or(defaults.min_content_words as i64)
                .max(0) as usize,
            oversized_document_action: doc
                .get_str("oversized_document_action")
                .map(|s| s.to_string())
                .unwrap_or(defaults.oversized_document_action),
            max_content_words_mode: doc
                .get_str("max_content_words_mode")
                .map(|s| s.to_string())
                .unwrap_or(defaults.max_content_words_mode),
            adaptive_word_pool: doc
                .get_f64("adaptive_word_pool")
                .unwrap_or(defaults.adaptive_word_pool)
                .max(0.0),
            batch_processing_enabled: doc
                .get_bool("batch_processing_enabled")
                .unwrap_or(defaults.batch_processing_enabled),
            batch_size: doc
                .get_i64("batch_size")
                .unwrap_or(defaults.batch_size as i64)
                .max(1) as usize,
            batch_timeout_hours: doc
                .get_i64("batch_timeout_hours")
                .unwrap_or(defaults.batch_timeout_hours as i64)
                .max(1) as u64,
            llm_price_per_million_input_tokens: doc
                .get_f64("llm_price_per_million_input_tokens")
                .unwrap_or(defaults.llm_price_per_million_input_tokens)
                .max(0.0),
            llm_price_per_million_output_tokens: doc
                .get_f64("llm_price_per_million_output_tokens")
                .unwrap_or(defaults.llm_price_per_million_output_tokens)
                .max(0.0),
            llm_max_budget_usd: doc
                .get_f64("llm_max_budget_usd")
                .unwrap_or(defaults.llm_max_budget_usd)
                .max(0.0),
            llm_budget_baseline_prompt_tokens: doc
                .get_i64("llm_budget_baseline_prompt_tokens")
                .unwrap_or(defaults.llm_budget_baseline_prompt_tokens as i64)
                .max(0) as u64,
            llm_budget_baseline_completion_tokens: doc
                .get_i64("llm_budget_baseline_completion_tokens")
                .unwrap_or(defaults.llm_budget_baseline_completion_tokens as i64)
                .max(0) as u64,
            llm_budget_baseline_cached_tokens: doc
                .get_i64("llm_budget_baseline_cached_tokens")
                .unwrap_or(defaults.llm_budget_baseline_cached_tokens as i64)
                .max(0) as u64,
            llm_prompt_caching_enabled: doc
                .get_bool("llm_prompt_caching_enabled")
                .unwrap_or(defaults.llm_prompt_caching_enabled),
            search_mode: doc
                .get_str("search_mode")
                .map(|s| s.to_string())
                .unwrap_or(defaults.search_mode),
            semantic_min_similarity: doc
                .get_f64("semantic_min_similarity")
                .unwrap_or(defaults.semantic_min_similarity),
            keyword_min_score: doc
                .get_f64("keyword_min_score")
                .unwrap_or(defaults.keyword_min_score),
            quality_ranking_enabled: doc
                .get_bool("quality_ranking_enabled")
                .unwrap_or(defaults.quality_ranking_enabled),
            ranking_quality_influence: doc
                .get_f64("ranking_quality_influence")
                .unwrap_or(defaults.ranking_quality_influence),
            ranking_strategy: doc
                .get_str("ranking_strategy")
                .map(|s| s.to_string())
                .unwrap_or(defaults.ranking_strategy),
            ranking_weight_answer_quality: doc
                .get_f64("ranking_weight_answer_quality")
                .unwrap_or(defaults.ranking_weight_answer_quality),
            ranking_weight_evidence_quality: doc
                .get_f64("ranking_weight_evidence_quality")
                .unwrap_or(defaults.ranking_weight_evidence_quality),
            ranking_weight_solving_quality: doc
                .get_f64("ranking_weight_solving_quality")
                .unwrap_or(defaults.ranking_weight_solving_quality),
            ranking_weight_unanswered_penalty: doc
                .get_f64("ranking_weight_unanswered_penalty")
                .unwrap_or(defaults.ranking_weight_unanswered_penalty),
            ranking_weight_unsupported_claims_penalty: doc
                .get_f64("ranking_weight_unsupported_claims_penalty")
                .unwrap_or(defaults.ranking_weight_unsupported_claims_penalty),
            ranking_weight_limitations: doc
                .get_f64("ranking_weight_limitations")
                .unwrap_or(defaults.ranking_weight_limitations),
            ranking_weight_warnings: doc
                .get_f64("ranking_weight_warnings")
                .unwrap_or(defaults.ranking_weight_warnings),
            ranking_weight_paywall: doc
                .get_f64("ranking_weight_paywall")
                .unwrap_or(defaults.ranking_weight_paywall),
            ranking_weight_low_citations: doc
                .get_f64("ranking_weight_low_citations")
                .unwrap_or(defaults.ranking_weight_low_citations),
            crawler_paused: doc.get_bool("crawler_paused").unwrap_or(defaults.crawler_paused),
            priority_seed_mode: doc
                .get_str("priority_seed_mode")
                .map(|s| s.to_string())
                .unwrap_or(defaults.priority_seed_mode),
            crawl_link_mode: doc
                .get_str("crawl_link_mode")
                .map(|s| s.to_string())
                .unwrap_or(defaults.crawl_link_mode),
            near_duplicate_detection: doc
                .get_str("near_duplicate_detection")
                .map(|s| s.to_string())
                .unwrap_or(defaults.near_duplicate_detection),
            near_duplicate_similarity_threshold: doc
                .get_f64("near_duplicate_similarity_threshold")
                .unwrap_or(defaults.near_duplicate_similarity_threshold),
            search_focus_types,
            search_focus_topics,
            show_badge_type: doc.get_bool("show_badge_type").unwrap_or(defaults.show_badge_type),
            show_badge_topic: doc.get_bool("show_badge_topic").unwrap_or(defaults.show_badge_topic),
            show_badge_confidence: doc
                .get_bool("show_badge_confidence")
                .unwrap_or(defaults.show_badge_confidence),
            show_badge_qualities: doc
                .get_bool("show_badge_qualities")
                .unwrap_or(defaults.show_badge_qualities),
            show_badge_penalties: doc
                .get_bool("show_badge_penalties")
                .unwrap_or(defaults.show_badge_penalties),
            show_badge_limitations: doc
                .get_bool("show_badge_limitations")
                .unwrap_or(defaults.show_badge_limitations),
            show_badge_warnings: doc
                .get_bool("show_badge_warnings")
                .unwrap_or(defaults.show_badge_warnings),
            show_badge_paywall: doc
                .get_bool("show_badge_paywall")
                .unwrap_or(defaults.show_badge_paywall),
            show_badge_citations: doc
                .get_bool("show_badge_citations")
                .unwrap_or(defaults.show_badge_citations),
            show_badge_relevance: doc
                .get_bool("show_badge_relevance")
                .unwrap_or(defaults.show_badge_relevance),
            show_badge_education_level: doc
                .get_bool("show_badge_education_level")
                .unwrap_or(defaults.show_badge_education_level),
            show_badge_stance: doc
                .get_bool("show_badge_stance")
                .unwrap_or(defaults.show_badge_stance),
            show_badge_language: doc
                .get_bool("show_badge_language")
                .unwrap_or(defaults.show_badge_language),
            show_badge_promotional: doc
                .get_bool("show_badge_promotional")
                .unwrap_or(defaults.show_badge_promotional),
            show_summary: doc.get_bool("show_summary").unwrap_or(defaults.show_summary),
            show_authors: doc.get_bool("show_authors").unwrap_or(defaults.show_authors),
            show_result_url: doc
                .get_bool("show_result_url")
                .unwrap_or(defaults.show_result_url),
            show_detail_sections: doc
                .get_bool("show_detail_sections")
                .unwrap_or(defaults.show_detail_sections),
            show_section_problems: doc
                .get_bool("show_section_problems")
                .unwrap_or(defaults.show_section_problems),
            show_section_entities: doc
                .get_bool("show_section_entities")
                .unwrap_or(defaults.show_section_entities),
            show_section_related_topics: doc
                .get_bool("show_section_related_topics")
                .unwrap_or(defaults.show_section_related_topics),
            max_displayed_types: doc
                .get_i64("max_displayed_types")
                .unwrap_or(defaults.max_displayed_types as i64)
                .max(0) as usize,
            max_displayed_topics: doc
                .get_i64("max_displayed_topics")
                .unwrap_or(defaults.max_displayed_topics as i64)
                .max(0) as usize,
            landing_page_types,
            landing_page_topics,
            document_types,
            non_html_extensions,
            llm_daily_budget_usd: doc
                .get_f64("llm_daily_budget_usd")
                .unwrap_or(defaults.llm_daily_budget_usd)
                .max(0.0),
            llm_daily_baseline_prompt_tokens: doc
                .get_i64("llm_daily_baseline_prompt_tokens")
                .unwrap_or(defaults.llm_daily_baseline_prompt_tokens as i64)
                .max(0) as u64,
            llm_daily_baseline_completion_tokens: doc
                .get_i64("llm_daily_baseline_completion_tokens")
                .unwrap_or(defaults.llm_daily_baseline_completion_tokens as i64)
                .max(0) as u64,
            llm_daily_baseline_cached_tokens: doc
                .get_i64("llm_daily_baseline_cached_tokens")
                .unwrap_or(defaults.llm_daily_baseline_cached_tokens as i64)
                .max(0) as u64,
            llm_daily_baseline_date: doc
                .get_str("llm_daily_baseline_date")
                .map(|s| s.to_string())
                .unwrap_or(defaults.llm_daily_baseline_date),
            link_only_retention_days: doc
                .get_i64("link_only_retention_days")
                .unwrap_or(defaults.link_only_retention_days as i64)
                .max(0) as u64,
            link_only_max_count: doc
                .get_i64("link_only_max_count")
                .unwrap_or(defaults.link_only_max_count as i64)
                .max(0) as u64,
            revisit_link_only_before_gc: doc
                .get_bool("revisit_link_only_before_gc")
                .unwrap_or(defaults.revisit_link_only_before_gc),
            min_quality_total_enabled: doc
                .get_bool("min_quality_total_enabled")
                .unwrap_or(defaults.min_quality_total_enabled),
            min_quality_total: doc
                .get_f64("min_quality_total")
                .unwrap_or(defaults.min_quality_total),
            store_overflow_stubs: doc
                .get_bool("store_overflow_stubs")
                .unwrap_or(defaults.store_overflow_stubs),
        })
    }

    /// Persist admin-configurable runtime settings.
    pub async fn save_settings(&self, settings: &Settings) -> Result<(), String> {
        self.meta
            .update_one(
                doc! { "_id": SETTINGS_DOC_ID },
                doc! { "$set": {
                    "max_concurrent_domains": settings.max_concurrent_domains as i64,
                    "crawl_interval_secs": settings.crawl_interval_secs as i64,
                    "max_indexed_pages": settings.max_indexed_pages as i64,
                    "crawl_scope_override": &settings.crawl_scope_override,
                    "max_queue_size": settings.max_queue_size as i64,
                    "max_queue_domains": settings.max_queue_domains as i64,
                    "random_order": settings.random_order,
                    "require_title": settings.require_title,
                    "count_usable_only": settings.count_usable_only,
                    "respect_robots_txt": settings.respect_robots_txt,
                    "link_density_threshold": settings.link_density_threshold,
                    "allowed_languages": settings.allowed_languages.join(", "),
                    "require_html_lang_match": settings.require_html_lang_match,
                    "max_content_words": settings.max_content_words as i64,
                    "min_content_words": settings.min_content_words as i64,
                    "oversized_document_action": &settings.oversized_document_action,
                    "max_content_words_mode": &settings.max_content_words_mode,
                    "adaptive_word_pool": settings.adaptive_word_pool,
                    "batch_processing_enabled": settings.batch_processing_enabled,
                    "batch_size": settings.batch_size as i64,
                    "batch_timeout_hours": settings.batch_timeout_hours as i64,
                    "llm_price_per_million_input_tokens": settings.llm_price_per_million_input_tokens,
                    "llm_price_per_million_output_tokens": settings.llm_price_per_million_output_tokens,
                    "llm_max_budget_usd": settings.llm_max_budget_usd,
                    "llm_budget_baseline_prompt_tokens": settings.llm_budget_baseline_prompt_tokens as i64,
                    "llm_budget_baseline_completion_tokens": settings.llm_budget_baseline_completion_tokens as i64,
                    "llm_budget_baseline_cached_tokens": settings.llm_budget_baseline_cached_tokens as i64,
                    "llm_prompt_caching_enabled": settings.llm_prompt_caching_enabled,
                    "search_mode": &settings.search_mode,
                    "semantic_min_similarity": settings.semantic_min_similarity,
                    "keyword_min_score": settings.keyword_min_score,
                    "quality_ranking_enabled": settings.quality_ranking_enabled,
                    "ranking_quality_influence": settings.ranking_quality_influence,
                    "ranking_strategy": &settings.ranking_strategy,
                    "ranking_weight_answer_quality": settings.ranking_weight_answer_quality,
                    "ranking_weight_evidence_quality": settings.ranking_weight_evidence_quality,
                    "ranking_weight_solving_quality": settings.ranking_weight_solving_quality,
                    "ranking_weight_unanswered_penalty": settings.ranking_weight_unanswered_penalty,
                    "ranking_weight_unsupported_claims_penalty": settings.ranking_weight_unsupported_claims_penalty,
                    "ranking_weight_limitations": settings.ranking_weight_limitations,
                    "ranking_weight_warnings": settings.ranking_weight_warnings,
                    "ranking_weight_paywall": settings.ranking_weight_paywall,
                    "ranking_weight_low_citations": settings.ranking_weight_low_citations,
                    "crawler_paused": settings.crawler_paused,
                    "priority_seed_mode": &settings.priority_seed_mode,
                    "crawl_link_mode": &settings.crawl_link_mode,
                    "near_duplicate_detection": &settings.near_duplicate_detection,
                    "near_duplicate_similarity_threshold": settings.near_duplicate_similarity_threshold,
                    "search_focus_types": settings.search_focus_types.join(", "),
                    "search_focus_topics": settings.search_focus_topics.join(", "),
                    "show_badge_type": settings.show_badge_type,
                    "show_badge_topic": settings.show_badge_topic,
                    "show_badge_confidence": settings.show_badge_confidence,
                    "show_badge_qualities": settings.show_badge_qualities,
                    "show_badge_penalties": settings.show_badge_penalties,
                    "show_badge_limitations": settings.show_badge_limitations,
                    "show_badge_warnings": settings.show_badge_warnings,
                    "show_badge_paywall": settings.show_badge_paywall,
                    "show_badge_citations": settings.show_badge_citations,
                    "show_badge_relevance": settings.show_badge_relevance,
                    "show_badge_education_level": settings.show_badge_education_level,
                    "show_badge_stance": settings.show_badge_stance,
                    "show_badge_language": settings.show_badge_language,
                    "show_badge_promotional": settings.show_badge_promotional,
                    "show_summary": settings.show_summary,
                    "show_authors": settings.show_authors,
                    "show_result_url": settings.show_result_url,
                    "show_detail_sections": settings.show_detail_sections,
                    "show_section_problems": settings.show_section_problems,
                    "show_section_entities": settings.show_section_entities,
                    "show_section_related_topics": settings.show_section_related_topics,
                    "max_displayed_types": settings.max_displayed_types as i64,
                    "max_displayed_topics": settings.max_displayed_topics as i64,
                    "landing_page_types": settings.landing_page_types.join(", "),
                    "landing_page_topics": settings.landing_page_topics.join(", "),
                    "document_types": settings.document_types.join(", "),
                    "non_html_extensions": settings.non_html_extensions.join(", "),
                    "llm_daily_budget_usd": settings.llm_daily_budget_usd,
                    "llm_daily_baseline_prompt_tokens": settings.llm_daily_baseline_prompt_tokens as i64,
                    "llm_daily_baseline_completion_tokens": settings.llm_daily_baseline_completion_tokens as i64,
                    "llm_daily_baseline_cached_tokens": settings.llm_daily_baseline_cached_tokens as i64,
                    "llm_daily_baseline_date": &settings.llm_daily_baseline_date,
                    "link_only_retention_days": settings.link_only_retention_days as i64,
                    "link_only_max_count": settings.link_only_max_count as i64,
                    "revisit_link_only_before_gc": settings.revisit_link_only_before_gc,
                    "min_quality_total_enabled": settings.min_quality_total_enabled,
                    "min_quality_total": settings.min_quality_total,
                    "store_overflow_stubs": settings.store_overflow_stubs,
                } },
            )
            .upsert(true)
            .await
            .map_err(|e| format!("Failed to save settings: {}", e))?;
        Ok(())
    }

    /// Correct any page stored before the "no title -> link_only" rule
    /// existed: a page with no title but `status: "indexed"` (from an
    /// older version of `StoredPage::from_analysis`) would still show up
    /// in search results. Downgrades those to `link_only` so the rule
    /// holds for the whole index, not just pages analyzed going forward.
    /// Safe to run on every startup - a no-op once nothing matches.
    /// Best-effort: logged, not fatal, if it fails.
    async fn backfill_untitled_status(&self) {
        let result = self
            .pages
            .update_many(
                doc! { "title": mongodb::bson::Bson::Null, "status": STATUS_INDEXED },
                doc! { "$set": { "status": STATUS_LINK_ONLY } },
            )
            .await;

        match result {
            Ok(r) if r.modified_count > 0 => {
                tracing::info!(
                    "Backfilled {} untitled page(s) from indexed to link_only",
                    r.modified_count
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("Failed to backfill untitled page status: {}", e),
        }
    }

    /// Create the unique URL index and the text search index if they don't exist.
    async fn ensure_indexes(&self) -> Result<(), String> {
        let unique_url_index = IndexModel::builder()
            .keys(doc! { "url": 1 })
            .options(IndexOptions::builder().unique(true).build())
            .build();

        self.pages
            .create_index(unique_url_index)
            .await
            .map_err(|e| format!("Failed to create url index: {}", e))?;

        // MongoDB allows only one text index per collection. If an earlier
        // version of this index (missing `url`) already exists, creating
        // the new one fails with an option conflict - drop the old one
        // and retry rather than erroring out permanently.
        let text_index = IndexModel::builder()
            .keys(doc! {
                "url": "text",
                "title": "text",
                "summary": "text",
                "questions": "text",
                "answers": "text",
                "claims": "text",
            })
            .build();

        if let Err(e) = self.pages.create_index(text_index.clone()).await {
            tracing::warn!(
                "Failed to create text index ({}), dropping any existing text index and retrying",
                e
            );
            self.drop_existing_text_index().await;
            self.pages
                .create_index(text_index)
                .await
                .map_err(|e| format!("Failed to create text index after retry: {}", e))?;
        }

        let unique_pattern_index = IndexModel::builder()
            .keys(doc! { "pattern": 1 })
            .options(IndexOptions::builder().unique(true).build())
            .build();
        self.excluded_patterns
            .create_index(unique_pattern_index)
            .await
            .map_err(|e| format!("Failed to create pattern index: {}", e))?;

        let llm_job_status_index = IndexModel::builder()
            .keys(doc! { "status": 1, "created_at_ms": 1 })
            .build();
        self.llm_jobs.create_index(llm_job_status_index).await
            .map_err(|e| format!("Failed to create LLM job status index: {}", e))?;

        // Recovery frequently filters by lifecycle status and looks up a
        // provider batch ID. These indexes keep that reconciliation bounded
        // as the durable-job collection grows. MongoDB already provides the
        // unique _id index for the stable Clairity job key.
        let batch_status_index = IndexModel::builder()
            .keys(doc! { "status": 1, "submitted_at_ms": 1 })
            .build();
        self.batch_jobs
            .create_index(batch_status_index)
            .await
            .map_err(|e| format!("Failed to create LLM batch status index: {}", e))?;

        let provider_batch_index = IndexModel::builder()
            .keys(doc! { "batch_id": 1 })
            .options(IndexOptions::builder().sparse(true).build())
            .build();
        self.batch_jobs
            .create_index(provider_batch_index)
            .await
            .map_err(|e| format!("Failed to create LLM provider batch ID index: {}", e))?;

        Ok(())
    }

    /// Find and drop whatever text index currently exists on `pages`, if
    /// any. MongoDB's text indexes all collapse to the same internal key
    /// shape (`_fts`/`_ftsx`) regardless of which fields they cover, so
    /// this is how we detect one without knowing its generated name ahead
    /// of time.
    async fn drop_existing_text_index(&self) {
        let mut cursor = match self.pages.list_indexes().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Failed to list indexes while looking for text index: {}", e);
                return;
            }
        };

        while let Ok(Some(index)) = cursor.try_next().await {
            if index.keys.get("_fts").is_some() {
                if let Some(name) = index.options.as_ref().and_then(|o| o.name.clone()) {
                    if let Err(e) = self.pages.drop_index(name.clone()).await {
                        tracing::warn!("Failed to drop old text index '{}': {}", name, e);
                    } else {
                        tracing::info!("Dropped old text index '{}'", name);
                    }
                }
            }
        }
    }

    /// Add a crawl exclusion pattern. A no-op (not an error) if it already exists.
    pub async fn add_exclusion(&self, pattern: &str) -> Result<(), String> {
        let doc = ExcludedPattern {
            pattern: pattern.to_string(),
            created_at: Utc::now(),
        };
        let update_doc =
            mongodb::bson::to_document(&doc).map_err(|e| format!("Failed to serialize: {}", e))?;
        self.excluded_patterns
            .update_one(
                doc! { "pattern": pattern },
                doc! { "$setOnInsert": update_doc },
            )
            .upsert(true)
            .await
            .map_err(|e| format!("Failed to add exclusion: {}", e))?;
        Ok(())
    }

    /// Remove a crawl exclusion pattern. Returns whether one was removed.
    pub async fn remove_exclusion(&self, pattern: &str) -> Result<bool, String> {
        let result = self
            .excluded_patterns
            .delete_one(doc! { "pattern": pattern })
            .await
            .map_err(|e| format!("Failed to remove exclusion: {}", e))?;
        Ok(result.deleted_count > 0)
    }

    /// List all configured crawl exclusion patterns.
    pub async fn list_exclusions(&self) -> Result<Vec<String>, String> {
        let mut cursor = self
            .excluded_patterns
            .find(doc! {})
            .sort(doc! { "created_at": 1 })
            .await
            .map_err(|e| format!("Failed to list exclusions: {}", e))?;

        let mut patterns = Vec::new();
        while let Some(entry) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read exclusions: {}", e))?
        {
            patterns.push(entry.pattern);
        }
        Ok(patterns)
    }

    /// Insert or update a page, keyed by URL.
    pub async fn upsert(&self, page: &StoredPage) -> Result<(), String> {
        let filter = doc! { "url": &page.url };
        let mut update_doc = mongodb::bson::to_document(page)
            .map_err(|e| format!("Failed to serialize page: {}", e))?;
        strip_duplicate_analysis_fields(&mut update_doc);
        self.pages
            .update_one(filter, doc! { "$set": update_doc })
            .upsert(true)
            .await
            .map_err(|e| format!("Failed to upsert page: {}", e))?;
        Ok(())
    }

    /// Store a bare "discovered but never fetched" stub for `url`, so a
    /// link dropped for exceeding `Settings::max_queue_size` (see
    /// `EnqueueReport::dropped_queue_full_urls`) survives - deduped,
    /// findable - instead of vanishing with zero trace. Always
    /// `STATUS_LINK_ONLY`, unconditionally: unlike `StoredPage::from_analysis`,
    /// this doesn't derive status from `Settings::require_title`, since a
    /// stub has no title/content at all and must never show up as a search
    /// result regardless of that setting.
    ///
    /// A no-op if anything is already stored for `url` - `upsert`'s `$set`
    /// would otherwise overwrite a real indexed page's content with this
    /// empty stub, which is strictly worse than the drop it's meant to fix.
    /// A small race remains (another task could store the real page between
    /// this check and the write below), but a URL that was just dropped for
    /// being over the queue cap - meaning it isn't in the queue at all -
    /// being concurrently fetched by some other path in that same instant is
    /// vanishingly unlikely, and this stub only ever writes `link_only`
    /// content, never worse than what a genuine race would produce.
    pub async fn store_link_stub_if_new(&self, url: &str) -> Result<(), String> {
        if self.find_by_url(url).await?.is_some() {
            return Ok(());
        }
        let stub = StoredPage {
            url: url.to_string(),
            title: None,
            summary: None,
            r#type: None,
            topic: None,
            questions: Vec::new(),
            answers: Vec::new(),
            claims: Vec::new(),
            word_count: None,
            reasoning_model: None,
            analysis: crate::models::DocumentAnalysis::default(),
            internal_links: Vec::new(),
            external_links: Vec::new(),
            fetched_at: Utc::now(),
            status: STATUS_LINK_ONLY.to_string(),
            score: None,
        };
        self.upsert(&stub).await
    }

    /// Look up a page by URL. Used both as a cache and by the crawler's seen-check.
    pub async fn find_by_url(&self, url: &str) -> Result<Option<StoredPage>, String> {
        self.pages
            .find_one(doc! { "url": url })
            .await
            .map_err(|e| format!("Failed to query page: {}", e))
    }

    /// Find an already-`indexed` page with the exact same title (case-
    /// insensitive, whitespace-trimmed), excluding `exclude_url` itself -
    /// used by `pipeline::near_duplicate_reason`'s title-based check.
    /// Cheap - a single indexed field lookup, no embedding call - so unlike
    /// the embeddings/LLM near-duplicate modes this runs unconditionally,
    /// regardless of `Settings::near_duplicate_detection`. Deliberately
    /// exact-match, not fuzzy: this catches identical syndicated titles
    /// (the common case for reposted/scraped content), not near-misses,
    /// keeping the false-positive rate low without needing a real text-
    /// similarity dependency.
    pub async fn find_url_with_title(&self, title: &str, exclude_url: &str) -> Result<Option<String>, String> {
        let normalized = title.trim();
        if normalized.is_empty() {
            return Ok(None);
        }
        let pattern = format!("^{}$", regex::escape(normalized));
        let page = self
            .pages
            .find_one(doc! {
                "title": { "$regex": &pattern, "$options": "i" },
                "url": { "$ne": exclude_url },
                "status": STATUS_INDEXED,
            })
            .await
            .map_err(|e| format!("Failed to query page by title: {}", e))?;
        Ok(page.map(|p| p.url))
    }

    /// Fetch every indexed page, no limit. Used for one-off admin operations
    /// like rebuilding the crawl queue from what's already indexed - fine
    /// at the scale MAX_INDEXED_PAGES caps things to, not meant for
    /// hot-path use.
    pub async fn all_pages(&self) -> Result<Vec<StoredPage>, String> {
        let mut cursor = self
            .pages
            .find(doc! {})
            .await
            .map_err(|e| format!("Failed to fetch pages: {}", e))?;

        let mut results = Vec::new();
        while let Some(page) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read pages: {}", e))?
        {
            results.push(page);
        }
        Ok(results)
    }

    /// Look up multiple pages by URL in one query. Used by
    /// `pipeline::hybrid_search` to load full documents for URLs that only
    /// came back from the semantic (Qdrant) side, not the keyword (Mongo
    /// `$text`) side, which already returns full `StoredPage`s on its own.
    pub async fn find_by_urls(&self, urls: &[String]) -> Result<Vec<StoredPage>, String> {
        if urls.is_empty() {
            return Ok(Vec::new());
        }
        let filter = doc! { "url": { "$in": urls }, "status": STATUS_INDEXED };
        let mut cursor = self
            .pages
            .find(filter)
            .await
            .map_err(|e| format!("Failed to find pages by url: {}", e))?;

        let mut results = Vec::new();
        while let Some(page) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read pages: {}", e))?
        {
            results.push(page);
        }
        Ok(results)
    }

    /// Delete a page by URL. Returns whether a page was actually removed.
    pub async fn delete_by_url(&self, url: &str) -> Result<bool, String> {
        let result = self
            .pages
            .delete_one(doc! { "url": url })
            .await
            .map_err(|e| format!("Failed to delete page: {}", e))?;
        Ok(result.deleted_count > 0)
    }

    /// Remove every reference to `url` from other pages' `internal_links`/
    /// `external_links` arrays. Used alongside `delete_by_url` when a link
    /// is confirmed dead (see `pipeline::is_reachable`), so it doesn't keep
    /// getting rediscovered and re-queued via other pages' links after the
    /// dead page itself is gone. Returns how many pages were modified.
    pub async fn scrub_links_to(&self, url: &str) -> Result<u64, String> {
        let result = self
            .pages
            .update_many(
                doc! {},
                doc! { "$pull": { "internal_links": url, "external_links": url } },
            )
            .await
            .map_err(|e| format!("Failed to scrub links to {}: {}", url, e))?;
        Ok(result.modified_count)
    }

    /// Delete every indexed page. Returns how many were removed. Used by
    /// the admin "wipe index" action - a full reset, not something the
    /// crawler or `/analyze` ever call on their own.
    pub async fn delete_all_pages(&self) -> Result<u64, String> {
        let result = self
            .pages
            .delete_many(doc! {})
            .await
            .map_err(|e| format!("Failed to delete all pages: {}", e))?;
        Ok(result.deleted_count)
    }

    /// List indexed pages, most recently fetched first. Unlike `search`,
    /// this doesn't require a text query - it's a plain overview/browse.
    /// Every indexed (searchable) page's URL - a narrow projection, so this
    /// stays cheap even on a large corpus. Used by the near-duplicate
    /// corpus scan (`pipeline::find_near_duplicate_clusters`), which only
    /// needs URLs to look up in Qdrant, not full documents.
    pub async fn indexed_urls(&self) -> Result<Vec<String>, String> {
        let raw: Collection<mongodb::bson::Document> = self.pages.clone_with_type();
        let mut cursor = raw
            .find(doc! { "status": STATUS_INDEXED })
            .projection(doc! { "url": 1, "_id": 0 })
            .await
            .map_err(|e| format!("Failed to fetch indexed URLs: {}", e))?;

        let mut urls = Vec::new();
        while let Some(doc) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read indexed URLs: {}", e))?
        {
            if let Ok(url) = doc.get_str("url") {
                urls.push(url.to_string());
            }
        }
        Ok(urls)
    }

    /// Free-form filtered listing for `/admin/corpus/query` - `filter` is an
    /// arbitrary Mongo query document built from admin-submitted per-field
    /// criteria (see `admin::build_corpus_query_filter`), not user input
    /// passed straight through. Same shape as `list_pages`, just with a
    /// caller-supplied filter instead of the fixed `doc! {}`.
    pub async fn query_pages(&self, filter: mongodb::bson::Document, limit: i64) -> Result<Vec<StoredPage>, String> {
        let mut cursor = self
            .pages
            .find(filter)
            .sort(doc! { "fetched_at": -1 })
            .limit(limit)
            .await
            .map_err(|e| format!("Failed to query pages: {}", e))?;

        let mut results = Vec::new();
        while let Some(page) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read query results: {}", e))?
        {
            results.push(page);
        }
        Ok(results)
    }

    pub async fn list_pages(&self, limit: i64, skip: u64) -> Result<Vec<StoredPage>, String> {
        let mut cursor = self
            .pages
            .find(doc! {})
            .sort(doc! { "fetched_at": -1 })
            .skip(skip)
            .limit(limit)
            .await
            .map_err(|e| format!("Failed to list pages: {}", e))?;

        let mut results = Vec::new();
        while let Some(page) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read pages: {}", e))?
        {
            results.push(page);
        }
        Ok(results)
    }

    /// Count every stored document, regardless of status - includes
    /// `link_only` pages (kept only for their links) alongside genuinely
    /// `indexed` ones. See `count_usable` for just the latter.
    pub async fn count(&self) -> Result<u64, String> {
        self.pages
            .count_documents(doc! {})
            .await
            .map_err(|e| format!("Failed to count pages: {}", e))
    }

    /// Count only pages with `status: "indexed"` - genuinely usable search
    /// results, excluding `link_only` pages (overview/listing pages,
    /// titleless pages, or pages in a filtered-out language, kept only so
    /// the crawler can use their links).
    pub async fn count_usable(&self) -> Result<u64, String> {
        self.pages
            .count_documents(doc! { "status": STATUS_INDEXED })
            .await
            .map_err(|e| format!("Failed to count usable pages: {}", e))
    }

    /// Most common topics across indexed pages, for landing-page badges.
    /// Restricted by `settings.search_focus_types`/`search_focus_topics`
    /// (see `Settings::matches_focus`), same as search results - a badge
    /// never advertises a topic that a search focus would then hide.
    ///
    /// `topic` is free text and often a comma-separated list (e.g.
    /// "economics, capitalism"), not a clean single category - this splits
    /// on commas, trims, and counts each part separately so badges are
    /// individual topics rather than raw multi-value strings.
    ///
    /// Queries through a raw `Document` view of the collection rather than
    /// the typed `StoredPage` one: a projection this narrow (`topic` only)
    /// omits every other field, including required ones like `url` and
    /// `analysis` - deserializing that into `StoredPage` would fail on
    /// every row (most of its fields aren't `#[serde(default)]`), silently
    /// leaving this always empty.
    pub async fn topic_counts(
        &self,
        limit: usize,
        settings: &Settings,
    ) -> Result<Vec<(String, u64)>, String> {
        let raw: Collection<mongodb::bson::Document> = self.pages.clone_with_type();
        let mut cursor = raw
            .find(doc! {
                "topic": { "$ne": mongodb::bson::Bson::Null },
                "status": STATUS_INDEXED,
            })
            .projection(doc! { "topic": 1, "type": 1, "_id": 0 })
            .await
            .map_err(|e| format!("Failed to fetch topics: {}", e))?;

        let mut counts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        while let Some(doc) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read topics: {}", e))?
        {
            let Some(topic) = doc.get_str("topic").ok() else {
                continue;
            };
            if !settings.matches_focus(doc.get_str("type").ok(), Some(topic)) {
                continue;
            }
            for part in topic.split(',') {
                let part = part.trim().to_lowercase();
                if part.is_empty() {
                    continue;
                }
                // `matches_focus` above only proves this *page* has at
                // least one topic in `search_focus_topics` - not that
                // every one of its (possibly several) comma-separated
                // topics does. See `topic_part_matches_focus`'s own doc
                // comment for why that distinction matters.
                if !topic_part_matches_focus(&part, &settings.search_focus_topics) {
                    continue;
                }
                *counts.entry(part).or_insert(0) += 1;
            }
        }

        let mut counted: Vec<(String, u64)> = counts.into_iter().collect();
        counted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        counted.truncate(limit);
        Ok(counted)
    }

    /// Most common document types across indexed pages (e.g. "blog",
    /// "research", "faq"), for landing-page badges. Unlike `topic`, `type`
    /// is a single value from a small fixed vocabulary (see the prompt
    /// schema), so no comma-splitting is needed. Restricted by
    /// `settings.search_focus_types`/`search_focus_topics` - see
    /// `topic_counts`.
    pub async fn type_counts(
        &self,
        limit: usize,
        settings: &Settings,
    ) -> Result<Vec<(String, u64)>, String> {
        let raw: Collection<mongodb::bson::Document> = self.pages.clone_with_type();
        let mut cursor = raw
            .find(doc! {
                "type": { "$ne": mongodb::bson::Bson::Null },
                "status": STATUS_INDEXED,
            })
            .projection(doc! { "type": 1, "topic": 1, "_id": 0 })
            .await
            .map_err(|e| format!("Failed to fetch types: {}", e))?;

        let mut counts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        while let Some(doc) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read types: {}", e))?
        {
            let Some(r#type) = doc.get_str("type").ok() else {
                continue;
            };
            if !settings.matches_focus(Some(r#type), doc.get_str("topic").ok()) {
                continue;
            }
            let r#type = r#type.trim().to_lowercase();
            if !r#type.is_empty() {
                *counts.entry(r#type).or_insert(0) += 1;
            }
        }

        let mut counted: Vec<(String, u64)> = counts.into_iter().collect();
        counted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        counted.truncate(limit);
        Ok(counted)
    }

    /// Pages whose `type` matches `type` (case-insensitive), best
    /// (highest self-reported confidence) first. Also restricted by
    /// `settings.search_focus_topics` (the type is already pinned by the
    /// `type` argument, but a topic focus still applies) - clicking a type
    /// badge shouldn't escape the current search focus.
    pub async fn find_by_type(
        &self,
        r#type: &str,
        limit: i64,
        settings: &Settings,
    ) -> Result<Vec<StoredPage>, String> {
        let pattern = regex::escape(r#type);
        let filter = doc! {
            "type": { "$regex": format!("^{}$", pattern), "$options": "i" },
            "status": STATUS_INDEXED,
        };

        let mut cursor = self
            .pages
            .find(filter)
            .limit(limit)
            .await
            .map_err(|e| format!("Failed to query pages by type: {}", e))?;

        let mut results = Vec::new();
        while let Some(page) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read pages: {}", e))?
        {
            results.push(page);
        }
        results.retain(|page| settings.matches_focus(page.r#type.as_deref(), page.topic.as_deref()));

        results.sort_by(|a, b| {
            let confidence_a = a.analysis.confidence.unwrap_or(0.0);
            let confidence_b = b.analysis.confidence.unwrap_or(0.0);
            confidence_b
                .partial_cmp(&confidence_a)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        Ok(results)
    }

    /// Pages whose `topic` field contains `topic` (case-insensitive
    /// substring, since `topic` is often a comma-separated multi-value
    /// string), best (highest self-reported confidence) first. Also
    /// restricted by `settings.search_focus_types` - see `find_by_type`.
    pub async fn find_by_topic(
        &self,
        topic: &str,
        limit: i64,
        settings: &Settings,
    ) -> Result<Vec<StoredPage>, String> {
        let pattern = regex::escape(topic);
        let filter = doc! {
            "topic": { "$regex": &pattern, "$options": "i" },
            "status": STATUS_INDEXED,
        };

        let mut cursor = self
            .pages
            .find(filter)
            .limit(limit)
            .await
            .map_err(|e| format!("Failed to query pages by topic: {}", e))?;

        let mut results = Vec::new();
        while let Some(page) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read pages: {}", e))?
        {
            results.push(page);
        }
        results.retain(|page| settings.matches_focus(page.r#type.as_deref(), page.topic.as_deref()));

        results.sort_by(|a, b| {
            let confidence_a = a.analysis.confidence.unwrap_or(0.0);
            let confidence_b = b.analysis.confidence.unwrap_or(0.0);
            confidence_b
                .partial_cmp(&confidence_a)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        Ok(results)
    }

    /// Full-text search over indexed pages, ranked by relevance and
    /// filtered to `min_score` or above (see `Settings.keyword_min_score`).
    /// Falls back to a substring match (url/title/summary) when the text
    /// index finds nothing above that floor - `$text` only matches whole
    /// words/stems, so a partial word, a slug fragment, or something oddly
    /// tokenized would otherwise silently return zero results even when
    /// it's obviously in the data; an exact-phrase substring hit is treated
    /// as a strong match regardless (see `pipeline::hybrid_search`).
    pub async fn search(&self, query: &str, limit: i64, min_score: f64) -> Result<Vec<StoredPage>, String> {
        let results = self.text_search(query, limit, min_score).await?;
        if !results.is_empty() {
            return Ok(results);
        }
        self.substring_search(query, limit).await
    }

    /// Corpus composition and health, for the `/admin/corpus` insight page:
    /// domain distribution, language distribution, quality-score
    /// distribution (indexed pages only - `link_only` pages are excluded
    /// from search either way, so their quality isn't actionable), and how
    /// many indexed pages haven't been re-fetched in `stale_days`. Computed
    /// in a single pass over a narrow projection rather than one query per
    /// stat, since Mongo has no field to group on directly for
    /// domain/quality-bucket (both are derived client-side).
    pub async fn corpus_stats(
        &self,
        top_languages: usize,
        stale_days: i64,
    ) -> Result<CorpusStats, String> {
        #[derive(Deserialize)]
        struct Row {
            url: String,
            status: String,
            fetched_at: DateTime<Utc>,
            #[serde(default)]
            r#type: Option<String>,
            #[serde(default)]
            topic: Option<String>,
            #[serde(default)]
            word_count: Option<usize>,
            #[serde(default)]
            analysis: Option<AnalysisFields>,
        }
        #[derive(Deserialize, Default)]
        struct AnalysisFields {
            #[serde(default)]
            language: Option<String>,
            #[serde(default)]
            quality: crate::models::analysis::Quality,
        }

        let raw: Collection<mongodb::bson::Document> = self.pages.clone_with_type();
        let mut cursor = raw
            .find(doc! {})
            .projection(doc! {
                "url": 1,
                "status": 1,
                "fetched_at": 1,
                "type": 1,
                "topic": 1,
                "analysis.language": 1,
                "analysis.quality": 1,
                "word_count": 1,
                "_id": 0,
            })
            .await
            .map_err(|e| format!("Failed to scan pages for corpus stats: {}", e))?;

        let mut total = 0u64;
        let mut indexed = 0u64;
        let mut link_only = 0u64;
        let mut stale_count = 0u64;
        let mut domain_counts: std::collections::HashMap<String, (u64, u64, u64)> =
            std::collections::HashMap::new();
        let mut language_counts: std::collections::HashMap<String, u64> =
            std::collections::HashMap::new();
        let mut type_counts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        let mut topic_counts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        // Every indexed page's quality total, bucketed into quintiles after
        // the scan rather than fixed-width ranges (see the loop below and
        // `quintile_buckets`) - a curated or slowly-grown corpus often
        // clusters tightly (e.g. mostly scoring 1..3), and fixed `-1/0/1/2`
        // boundaries would then dump the vast majority of pages into one or
        // two buckets, hiding any structure among them. Quintiles always
        // split the *actual* observed pages into five even groups, wherever
        // they happen to sit.
        let mut quality_totals: Vec<f64> = Vec::new();
        let mut word_counts: Vec<usize> = Vec::new();
        let stale_cutoff = Utc::now() - chrono::Duration::days(stale_days);

        while let Some(doc) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read corpus stats: {}", e))?
        {
            let row: Row = match mongodb::bson::from_document(doc) {
                Ok(row) => row,
                Err(_) => continue,
            };

            total += 1;
            let is_indexed = row.status == STATUS_INDEXED;
            if is_indexed {
                indexed += 1;
            } else {
                link_only += 1;
            }

            if let Some(host) = url::Url::parse(&row.url)
                .ok()
                .and_then(|u| u.host_str().map(|s| s.to_string()))
            {
                let entry = domain_counts.entry(host).or_insert((0, 0, 0));
                entry.0 += 1;
                if is_indexed {
                    entry.1 += 1;
                } else {
                    entry.2 += 1;
                }
            }

            if is_indexed {
                if let Some(r#type) = &row.r#type {
                    let r#type = r#type.trim().to_lowercase();
                    if !r#type.is_empty() {
                        *type_counts.entry(r#type).or_insert(0) += 1;
                    }
                }
                if let Some(topic) = &row.topic {
                    for part in topic.split(',') {
                        let part = part.trim().to_lowercase();
                        if !part.is_empty() {
                            *topic_counts.entry(part).or_insert(0) += 1;
                        }
                    }
                }
            }

            if let Some(analysis) = &row.analysis {
                // Indexed-only, same convention as `type_counts`/`topic_counts`
                // just above and the "(indexed pages)" headings the admin
                // template already uses for both - counting `link_only`
                // pages here too used to make a working `allowed_languages`
                // filter look broken, since a correctly-excluded non-English
                // page still showed up in this breakdown.
                if is_indexed {
                    if let Some(lang) = &analysis.language {
                        *language_counts.entry(lang.to_lowercase()).or_insert(0) += 1;
                    }
                    quality_totals.push(analysis.quality.total());

                    if row.fetched_at < stale_cutoff {
                        stale_count += 1;
                    }
                }
            }

            if is_indexed {
                if let Some(word_count) = row.word_count {
                    word_counts.push(word_count);
                }
            }
        }

        let mut by_domain: Vec<DomainStat> = domain_counts
            .into_iter()
            .map(|(domain, (total, indexed, link_only))| DomainStat {
                domain,
                total,
                indexed,
                link_only,
            })
            .collect();
        by_domain.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.domain.cmp(&b.domain)));
        // Deliberately unbounded - an admin trying to spot an unwanted
        // domain among many needs the whole list, not a top-N sample that
        // silently hides anything past it (this used to be truncated to
        // `top_domains`, and the breakdown wasn't even rendered anywhere on
        // /admin/corpus, so a domain contributing mostly link_only clutter
        // was invisible either way - see the corpus template's domain card
        // and its filter box).

        let mut by_language: Vec<(String, u64)> = language_counts.into_iter().collect();
        by_language.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        by_language.truncate(top_languages);

        // Deliberately unbounded, unlike by_language above - an
        // admin genuinely wants to see the full type/topic breakdown, not a
        // top-N sample of it. The card that renders this scrolls within a
        // fixed height instead (see .admin-kv in style.scss) rather than
        // the data itself being cut.
        let mut by_type: Vec<(String, u64)> = type_counts.into_iter().collect();
        by_type.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut by_topic: Vec<(String, u64)> = topic_counts.into_iter().collect();
        by_topic.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let word_count_stats = if word_counts.is_empty() {
            None
        } else {
            word_counts.sort_unstable();
            let sample_size = word_counts.len() as u64;
            let sum: u64 = word_counts.iter().map(|&w| w as u64).sum();
            let average = sum as f64 / sample_size as f64;
            let mid = word_counts.len() / 2;
            let median = if word_counts.len() % 2 == 0 {
                (word_counts[mid - 1] + word_counts[mid]) as f64 / 2.0
            } else {
                word_counts[mid] as f64
            };
            Some(WordCountStats {
                sample_size,
                average,
                median,
                min: word_counts[0],
                max: word_counts[word_counts.len() - 1],
            })
        };

        Ok(CorpusStats {
            total,
            indexed,
            link_only,
            by_domain,
            by_language,
            by_type,
            by_topic,
            quality_buckets: quintile_buckets(quality_totals),
            stale_count,
            word_count_stats,
        })
    }

    /// Delete every page whose URL host matches `domain` (case-insensitive,
    /// with or without a `www.` prefix), scrubbing them from other pages'
    /// link lists too so they don't get rediscovered. Returns the deleted
    /// URLs (the caller is expected to also remove them from Qdrant, if
    /// semantic search is configured - `Store` doesn't know about that
    /// itself). Used by the corpus-sanitize admin action to prune a domain
    /// that turned out to be low-value (e.g. mostly link-only stub pages).
    pub async fn delete_by_domain(&self, domain: &str) -> Result<Vec<String>, String> {
        let pattern = format!(r"^https?://(www\.)?{}([/:]|$)", regex::escape(domain));
        self.delete_matching(doc! { "url": { "$regex": &pattern, "$options": "i" } })
            .await
    }

    /// Delete every page whose URL contains `pattern` as a case-insensitive
    /// substring - the same matching `crawler::is_excluded` uses for crawl
    /// exclusions, so this deletes exactly what adding `pattern` as an
    /// exclusion would have kept out in the first place. Narrower than
    /// `delete_by_domain` - useful for pruning a specific path/section of a
    /// domain (e.g. an aggregator/listicle path) without touching the rest
    /// of that domain's otherwise-good pages. Returns the deleted URLs -
    /// see `delete_by_domain` on why.
    pub async fn delete_by_url_pattern(&self, pattern: &str) -> Result<Vec<String>, String> {
        let escaped = regex::escape(pattern);
        self.delete_matching(doc! { "url": { "$regex": &escaped, "$options": "i" } })
            .await
    }

    /// Delete every indexed page whose quality score (see `Quality::total`)
    /// is below `threshold`. Mirrors `Quality::total`'s formula server-side
    /// (sum of the five dimensions, absent treated as 0.0) so the deletion
    /// matches what the admin sees on the corpus quality histogram. Returns
    /// the deleted URLs - see `delete_by_domain` on why.
    pub async fn delete_below_quality(&self, threshold: f64) -> Result<Vec<String>, String> {
        let quality_sum = doc! {
            "$add": [
                { "$ifNull": ["$analysis.quality.answer_quality", 0.0] },
                { "$ifNull": ["$analysis.quality.evidence_quality", 0.0] },
                { "$ifNull": ["$analysis.quality.solving_quality", 0.0] },
                { "$ifNull": ["$analysis.quality.unanswered_penalty", 0.0] },
                { "$ifNull": ["$analysis.quality.unsupported_claims_penalty", 0.0] },
            ],
        };
        self.delete_matching(doc! {
            "status": STATUS_INDEXED,
            "$expr": { "$lt": [quality_sum, threshold] },
        })
        .await
    }

    /// Delete every page not fetched in over `older_than_days` days.
    /// Returns the deleted URLs - see `delete_by_domain` on why.
    pub async fn delete_stale(&self, older_than_days: i64) -> Result<Vec<String>, String> {
        let cutoff = Utc::now() - chrono::Duration::days(older_than_days);
        let cutoff = mongodb::bson::DateTime::from_system_time(cutoff.into());
        self.delete_matching(doc! { "fetched_at": { "$lt": cutoff } })
            .await
    }

    /// Delete every `link_only` page - bulk cleanup for stub-page clutter
    /// (thin content, link-heavy pages, pages dropped for a full queue,
    /// pages filtered by language) that were never going to appear in
    /// search anyway. Unlike every other bulk-delete action above,
    /// deliberately does **not** scrub these URLs from other pages'
    /// `internal_links`/`external_links` arrays and does not add anything
    /// to the crawl exclusions - a `link_only` page's entire value was
    /// just "the crawler knows this URL exists," so leaving the link
    /// intact on its parent page(s) is what lets it be rediscovered later
    /// (via `crawler::rebuild_queue_from_index`, or a future re-fetch of
    /// that parent) instead of being permanently forgotten the way the
    /// other actions' scrubbing intentionally makes their targets. Returns
    /// the deleted URLs purely for the caller's own bookkeeping (e.g.
    /// clearing them from the in-memory seen-list) - there's nothing to
    /// scrub in Qdrant either, since `link_only` pages are never embedded.
    pub async fn delete_link_only_pages(&self) -> Result<Vec<String>, String> {
        let raw: Collection<mongodb::bson::Document> = self.pages.clone_with_type();
        let mut cursor = raw
            .find(doc! { "status": STATUS_LINK_ONLY })
            .projection(doc! { "url": 1, "_id": 0 })
            .await
            .map_err(|e| format!("Failed to find link-only pages: {}", e))?;

        let mut urls = Vec::new();
        while let Some(doc) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read link-only pages: {}", e))?
        {
            if let Ok(url) = doc.get_str("url") {
                urls.push(url.to_string());
            }
        }
        if urls.is_empty() {
            return Ok(Vec::new());
        }

        self.pages
            .delete_many(doc! { "url": { "$in": urls.clone() } })
            .await
            .map_err(|e| format!("Failed to delete link-only pages: {}", e))?;
        Ok(urls)
    }

    /// Cheap count of `link_only` pages - the short-circuit
    /// `crawler::bot::run_link_only_gc` checks *before* running the more
    /// expensive candidate query (`link_only_gc_candidates`) below, so a GC
    /// tick with nothing to do (the common case once the corpus settles)
    /// costs one count query, not a full scan.
    pub async fn count_link_only(&self) -> Result<u64, String> {
        self.pages
            .count_documents(doc! { "status": STATUS_LINK_ONLY })
            .await
            .map_err(|e| format!("Failed to count link-only pages: {}", e))
    }

    /// URLs of `link_only` pages the periodic GC sweep (see
    /// `Settings::link_only_retention_days`/`link_only_max_count`,
    /// `crawler::bot::run_link_only_gc`) would remove this run - a pure
    /// selection query, no deletion happens here. Fetches every current
    /// `link_only` page's URL and `fetched_at` (a narrow two-field
    /// projection - cheap per document, though still one document read per
    /// `link_only` page in the corpus; acceptable since this only runs
    /// every `LINK_ONLY_GC_TICK_INTERVAL` ticks, not on every request) and
    /// hands them to `select_link_only_gc_candidates` for the actual
    /// selection logic - see that function's doc comment for why the
    /// selection itself is factored out as a pure, independently
    /// unit-tested function rather than inlined here.
    ///
    /// Returned oldest-first: a caller with only room to revisit or delete
    /// a bounded subset (see `Settings::revisit_link_only_before_gc`)
    /// should prefer the front of this list, since those are the pages
    /// that have been waiting longest.
    pub async fn link_only_gc_candidates(&self, retention_days: u64, max_count: u64) -> Result<Vec<String>, String> {
        if retention_days == 0 && max_count == 0 {
            return Ok(Vec::new());
        }
        let raw: Collection<mongodb::bson::Document> = self.pages.clone_with_type();
        let mut cursor = raw
            .find(doc! { "status": STATUS_LINK_ONLY })
            .projection(doc! { "url": 1, "fetched_at": 1, "_id": 0 })
            .await
            .map_err(|e| format!("Failed to list link-only pages for GC: {}", e))?;

        let mut pages = Vec::new();
        while let Some(doc) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read link-only pages for GC: {}", e))?
        {
            let (Ok(url), Ok(fetched_at)) = (doc.get_str("url"), doc.get_datetime("fetched_at")) else {
                continue;
            };
            pages.push((url.to_string(), fetched_at.timestamp_millis()));
        }
        Ok(select_link_only_gc_candidates(
            pages,
            retention_days,
            max_count,
            Utc::now().timestamp_millis(),
        ))
    }

    /// Delete specific pages by URL, without scrubbing them from other
    /// pages' link lists - shared by the link-only GC sweep
    /// (`crawler::bot::run_link_only_gc`). Same "don't scrub" reasoning as
    /// `delete_link_only_pages`: a `link_only` stub is meant to stay
    /// rediscoverable via whatever other page still links to it, not
    /// permanently forgotten by wiping every mention of it - see that
    /// method's own doc comment.
    pub async fn delete_by_urls(&self, urls: &[String]) -> Result<u64, String> {
        if urls.is_empty() {
            return Ok(0);
        }
        let result = self
            .pages
            .delete_many(doc! { "url": { "$in": urls } })
            .await
            .map_err(|e| format!("Failed to delete pages by url: {}", e))?;
        Ok(result.deleted_count)
    }

    /// Find every URL matching `filter`, delete those documents, and scrub
    /// them from other pages' link lists. Shared by the corpus-sanitize
    /// bulk-delete actions above. Returns the deleted URLs.
    async fn delete_matching(&self, filter: mongodb::bson::Document) -> Result<Vec<String>, String> {
        let raw: Collection<mongodb::bson::Document> = self.pages.clone_with_type();
        let mut cursor = raw
            .find(filter)
            .projection(doc! { "url": 1, "_id": 0 })
            .await
            .map_err(|e| format!("Failed to find matching pages: {}", e))?;

        let mut urls = Vec::new();
        while let Some(doc) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read matching pages: {}", e))?
        {
            if let Ok(url) = doc.get_str("url") {
                urls.push(url.to_string());
            }
        }
        if urls.is_empty() {
            return Ok(Vec::new());
        }

        self.pages
            .delete_many(doc! { "url": { "$in": urls.clone() } })
            .await
            .map_err(|e| format!("Failed to delete matching pages: {}", e))?;
        self.scrub_links_to_many(&urls).await?;
        Ok(urls)
    }

    /// Bulk version of `scrub_links_to`: removes every URL in `urls` from
    /// other pages' `internal_links`/`external_links` arrays in one query.
    pub async fn scrub_links_to_many(&self, urls: &[String]) -> Result<u64, String> {
        if urls.is_empty() {
            return Ok(0);
        }
        let result = self
            .pages
            .update_many(
                doc! {},
                doc! { "$pull": { "internal_links": { "$in": urls }, "external_links": { "$in": urls } } },
            )
            .await
            .map_err(|e| format!("Failed to scrub links: {}", e))?;
        Ok(result.modified_count)
    }

    async fn text_search(&self, query: &str, limit: i64, min_score: f64) -> Result<Vec<StoredPage>, String> {
        let filter = doc! {
            "$text": { "$search": query },
            "status": STATUS_INDEXED,
        };
        // A projection containing only the $meta score field puts MongoDB
        // into inclusion mode, silently dropping every other field (title,
        // summary, etc.) from the results. Every field StoredPage needs
        // must be listed explicitly alongside it.
        let projection = doc! {
            "score": { "$meta": "textScore" },
            "url": 1,
            "title": 1,
            "summary": 1,
            "type": 1,
            "topic": 1,
            "questions": 1,
            "answers": 1,
            "claims": 1,
            "analysis": 1,
            "internal_links": 1,
            "external_links": 1,
            "fetched_at": 1,
            "status": 1,
        };
        let sort = doc! { "score": { "$meta": "textScore" } };

        let mut cursor = self
            .pages
            .find(filter)
            .projection(projection)
            .sort(sort)
            .limit(limit)
            .await
            .map_err(|e| format!("Failed to search pages: {}", e))?;

        let mut results = Vec::new();
        while let Some(page) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read search results: {}", e))?
        {
            let page: StoredPage = page;
            // Already sorted best-first, so dropping anything below the
            // floor here never skips a stronger match further down.
            if page.score.unwrap_or(0.0) >= min_score {
                results.push(page);
            }
        }
        Ok(results)
    }

    /// Case-insensitive substring match against url/title/summary, used
    /// when `text_search` finds nothing.
    async fn substring_search(&self, query: &str, limit: i64) -> Result<Vec<StoredPage>, String> {
        let pattern = regex::escape(query);
        let filter = doc! {
            "$or": [
                { "url": { "$regex": &pattern, "$options": "i" } },
                { "title": { "$regex": &pattern, "$options": "i" } },
                { "summary": { "$regex": &pattern, "$options": "i" } },
            ],
            "status": STATUS_INDEXED,
        };

        let mut cursor = self
            .pages
            .find(filter)
            .limit(limit)
            .await
            .map_err(|e| format!("Failed to search pages (substring fallback): {}", e))?;

        let mut results = Vec::new();
        while let Some(page) = cursor
            .try_next()
            .await
            .map_err(|e| format!("Failed to read search results: {}", e))?
        {
            results.push(page);
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::DocumentAnalysis;

    #[test]
    fn durable_single_llm_job_schema_round_trips_request_and_result() {
        let job = DurableLlmJob {
            job_id: "single-test".to_string(),
            status: "completed".to_string(),
            provider: "openai".to_string(),
            execution_owner: None,
            idempotency_key: Some("clairity-key-123".to_string()),
            provider_request_id: Some("chatcmpl-test".to_string()),
            provider_batch_id: Some("batch-test".to_string()),
            reconciliation_outcome: Some("completed".to_string()),
            reconciliation_checked_at_ms: Some(20),
            operator_resolution: None,
            operator_resolved_at_ms: None,
            operator_resolved_by: None,
            model: Some("gpt-test".to_string()),
            request: mongodb::bson::doc! { "input": "hello" },
            result: Some(mongodb::bson::doc! { "output": "world" }),
            error: None,
            created_at_ms: 10,
            updated_at_ms: 20,
            completed_at_ms: Some(20),
            schema_version: 1,
        };
        let document = mongodb::bson::to_document(&job).expect("serialize durable single job");
        let restored: DurableLlmJob = mongodb::bson::from_document(document)
            .expect("deserialize durable single job");
        assert_eq!(restored.job_id, job.job_id);
        assert_eq!(restored.provider, "openai");
        assert_eq!(restored.idempotency_key.as_deref(), Some("clairity-key-123"));
        assert_eq!(restored.provider_request_id.as_deref(), Some("chatcmpl-test"));
        assert_eq!(restored.provider_batch_id.as_deref(), Some("batch-test"));
        assert_eq!(restored.reconciliation_outcome.as_deref(), Some("completed"));
        assert_eq!(restored.reconciliation_checked_at_ms, Some(20));
        assert_eq!(restored.request, job.request);
        assert_eq!(restored.result, job.result);
        assert_eq!(restored.completed_at_ms, Some(20));
    }

    #[test]
    fn durable_single_llm_job_schema_round_trips_ambiguous_restart_state() {
        let document = mongodb::bson::doc! {
            "_id": "interrupted-single",
            "status": "ambiguous",
            "provider": "openai",
            "request": { "input": "hello" },
            "error": "provider outcome unknown",
        };
        let restored: DurableLlmJob = mongodb::bson::from_document(document)
            .expect("deserialize ambiguous recovered job");
        assert_eq!(restored.status, "ambiguous");
        assert_eq!(restored.error.as_deref(), Some("provider outcome unknown"));
        assert_eq!(restored.idempotency_key, None);
        assert_eq!(restored.provider_request_id, None);
        assert_eq!(restored.reconciliation_outcome, None);
        assert_eq!(restored.reconciliation_checked_at_ms, None);
    }

    #[test]
    fn durable_single_llm_job_schema_reads_legacy_minimal_records() {
        let document = mongodb::bson::doc! {
            "_id": "legacy-single",
            "status": "running",
            "provider": "openai",
            "request": { "input": "hello" },
        };
        let restored: DurableLlmJob = mongodb::bson::from_document(document)
            .expect("deserialize legacy single job");
        assert_eq!(restored.job_id, "legacy-single");
        assert_eq!(restored.model, None);
        assert_eq!(restored.result, None);
        assert_eq!(restored.error, None);
        assert_eq!(restored.schema_version, 0);
    }

    #[test]
    fn durable_batch_job_schema_round_trips_persisted_lifecycle_fields() {
        let job = DurableBatchJob {
            job_key: "clairity-batch-test".to_string(),
            status: "submitted".to_string(),
            pages: Vec::new(),
            batch_id: Some("provider-batch-123".to_string()),
            submitted_at_ms: 1_735_689_600_000,
            completed_page_indices: vec![0, 2],
            result_payload: None,
            result_fetched_at_ms: None,
            schema_version: 1,
            created_at_ms: 1_735_689_599_000,
            updated_at_ms: 1_735_689_601_000,
        };

        let document = mongodb::bson::to_document(&job).expect("serialize durable batch job");
        let restored: DurableBatchJob =
            mongodb::bson::from_document(document).expect("deserialize durable batch job");

        assert_eq!(restored.job_key, job.job_key);
        assert_eq!(restored.status, job.status);
        assert_eq!(restored.batch_id, job.batch_id);
        assert_eq!(restored.submitted_at_ms, job.submitted_at_ms);
        assert_eq!(restored.completed_page_indices, vec![0, 2]);
        assert_eq!(restored.schema_version, 1);
        assert_eq!(restored.created_at_ms, job.created_at_ms);
        assert_eq!(restored.updated_at_ms, job.updated_at_ms);
    }

    #[test]
    fn durable_batch_result_payload_round_trips_success_error_and_usage() {
        let results = vec![
            crate::llm::BatchResult {
                custom_id: "job-p00000".to_string(),
                response: Ok("{\"title\":\"A\"}".to_string()),
                usage: Some(crate::llm::TokenUsage { prompt_tokens: 10, completion_tokens: 5, cached_tokens: 2 }),
            },
            crate::llm::BatchResult {
                custom_id: "job-p00001".to_string(),
                response: Err("provider item failed".to_string()),
                usage: None,
            },
        ];
        let payload = mongodb::bson::to_bson(&results).expect("serialize provider results");
        let restored: Vec<crate::llm::BatchResult> = mongodb::bson::from_bson(payload)
            .expect("deserialize provider results");
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0].custom_id, "job-p00000");
        assert_eq!(restored[0].response.as_ref().unwrap(), "{\"title\":\"A\"}");
        let usage = restored[0].usage.expect("usage should round-trip");
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.cached_tokens, 2);
        assert_eq!(restored[1].custom_id, "job-p00001");
        assert_eq!(restored[1].response.as_ref().unwrap_err(), "provider item failed");
        assert!(restored[1].usage.is_none());
    }

    #[test]
    fn durable_batch_job_schema_reads_older_records_without_new_metadata() {
        let document = mongodb::bson::doc! {
            "_id": "legacy-job",
            "status": "submitting",
            "pages": [],
            "submitted_at_ms": 1_735_689_600_000_i64,
        };

        let restored: DurableBatchJob =
            mongodb::bson::from_document(document).expect("deserialize legacy durable batch job");

        assert_eq!(restored.job_key, "legacy-job");
        assert_eq!(restored.status, "submitting");
        assert_eq!(restored.batch_id, None);
        assert!(restored.completed_page_indices.is_empty());
        assert_eq!(restored.schema_version, 0);
    }

    #[test]
    fn topic_part_matches_focus_passes_everything_when_focus_list_is_empty() {
        assert!(topic_part_matches_focus("finance", &[]));
    }

    #[test]
    fn topic_part_matches_focus_requires_the_specific_part_to_be_selected() {
        let focus = vec!["leadership".to_string(), "finance".to_string()];
        // Only these two exact parts should count...
        assert!(topic_part_matches_focus("leadership", &focus));
        assert!(topic_part_matches_focus("finance", &focus));
        // ...not some other topic that merely shared a page with one of
        // them - this is the regression case: a page tagged "leadership,
        // entrepreneurship" is in-focus as a *page* (it has "leadership"),
        // but "entrepreneurship" itself was never selected and shouldn't
        // get its own badge counted.
        assert!(!topic_part_matches_focus("entrepreneurship", &focus));
    }

    #[test]
    fn topic_part_matches_focus_is_case_insensitive() {
        let focus = vec!["Leadership".to_string()];
        assert!(topic_part_matches_focus("leadership", &focus));
    }

    #[test]
    fn strip_duplicate_analysis_fields_removes_only_the_seven_duplicated_keys() {
        let analysis = DocumentAnalysis {
            title: Some("A real article".to_string()),
            summary: Some("A summary".to_string()),
            r#type: Some("news".to_string()),
            topic: Some("technology".to_string()),
            questions: vec!["Q?".to_string()],
            answers: vec!["A.".to_string()],
            claims: vec!["C.".to_string()],
            language: Some("en".to_string()),
            education_level: Some("undergraduate".to_string()),
            ..Default::default()
        };
        let page = StoredPage::from_analysis(
            "https://a.com".to_string(),
            analysis,
            vec![],
            vec![],
            &Settings::default(),
        );
        let mut doc = mongodb::bson::to_document(&page).unwrap();
        strip_duplicate_analysis_fields(&mut doc);

        let analysis_doc = doc.get_document("analysis").unwrap();
        for key in ["title", "summary", "type", "topic", "questions", "answers", "claims"] {
            assert!(!analysis_doc.contains_key(key), "analysis.{} should have been stripped", key);
        }
        // Fields with no top-level equivalent are untouched.
        assert_eq!(analysis_doc.get_str("language").unwrap(), "en");
        assert_eq!(analysis_doc.get_str("education_level").unwrap(), "undergraduate");

        // The top-level copies - the ones everything actually reads - are untouched.
        assert_eq!(doc.get_str("title").unwrap(), "A real article");
        assert_eq!(doc.get_str("summary").unwrap(), "A summary");
        assert_eq!(doc.get_str("type").unwrap(), "news");
        assert_eq!(doc.get_str("topic").unwrap(), "technology");
        assert_eq!(doc.get_array("questions").unwrap().len(), 1);
        assert_eq!(doc.get_array("answers").unwrap().len(), 1);
        assert_eq!(doc.get_array("claims").unwrap().len(), 1);
    }

    #[test]
    fn quintile_buckets_is_a_single_placeholder_when_empty() {
        let buckets = quintile_buckets(vec![]);
        assert_eq!(buckets, vec![("no indexed pages yet".to_string(), 0)]);
    }

    #[test]
    fn quintile_buckets_splits_twenty_values_into_five_even_groups() {
        let values: Vec<f64> = (0..20).map(|i| i as f64).collect();
        let buckets = quintile_buckets(values);
        assert_eq!(buckets.len(), 5);
        let total: u64 = buckets.iter().map(|(_, count)| count).sum();
        assert_eq!(total, 20);
        for (_, count) in &buckets {
            assert_eq!(*count, 4);
        }
    }

    #[test]
    fn quintile_buckets_handles_fewer_than_five_values() {
        let buckets = quintile_buckets(vec![1.0, 2.0]);
        let total: u64 = buckets.iter().map(|(_, count)| count).sum();
        assert_eq!(total, 2);
        assert!(buckets.len() <= 5);
    }

    #[test]
    fn quintile_buckets_reflects_a_tightly_clustered_corpus() {
        // Mimics the reported case: almost everything scores 1.0..3.0, a
        // couple of outliers below - fixed -1/0/1/2 cutoffs would dump the
        // vast majority into one or two buckets; quintiles shouldn't.
        let mut values = vec![-1.5, -0.2];
        values.extend((0..20).map(|i| 1.0 + (i as f64) * 0.1)); // 1.0..2.9
        let buckets = quintile_buckets(values);
        assert_eq!(buckets.len(), 5);
        for (_, count) in &buckets {
            assert!(*count >= 3 && *count <= 5, "bucket count {} not roughly even", count);
        }
    }

    #[test]
    fn from_analysis_is_indexed_when_titled_and_not_an_overview_page() {
        let analysis = DocumentAnalysis {
            title: Some("A real article".to_string()),
            ..Default::default()
        };
        let page = StoredPage::from_analysis(
            "https://a.com".to_string(),
            analysis,
            vec![],
            vec![],
            &Settings::default(),
        );
        assert_eq!(page.status, STATUS_INDEXED);
    }

    #[test]
    fn from_analysis_is_link_only_when_title_is_missing() {
        let analysis = DocumentAnalysis {
            title: None,
            ..Default::default()
        };
        let page = StoredPage::from_analysis(
            "https://a.com".to_string(),
            analysis,
            vec![],
            vec![],
            &Settings::default(),
        );
        assert_eq!(page.status, STATUS_LINK_ONLY);
    }

    #[test]
    fn from_analysis_allows_missing_title_when_require_title_is_off() {
        let analysis = DocumentAnalysis {
            title: None,
            ..Default::default()
        };
        let settings = Settings {
            require_title: false,
            ..Settings::default()
        };
        let page = StoredPage::from_analysis(
            "https://a.com".to_string(),
            analysis,
            vec![],
            vec![],
            &settings,
        );
        assert_eq!(page.status, STATUS_INDEXED);
    }

    #[test]
    fn from_analysis_is_link_only_when_flagged_an_overview_page_even_with_a_title() {
        let analysis = DocumentAnalysis {
            title: Some("Tag: capitalism".to_string()),
            is_overview_page: Some(true),
            ..Default::default()
        };
        let page = StoredPage::from_analysis(
            "https://a.com".to_string(),
            analysis,
            vec![],
            vec![],
            &Settings::default(),
        );
        assert_eq!(page.status, STATUS_LINK_ONLY);
    }

    #[test]
    fn from_analysis_is_link_only_when_language_not_allowed() {
        let analysis = DocumentAnalysis {
            title: Some("Ein Artikel".to_string()),
            language: Some("de".to_string()),
            ..Default::default()
        };
        let settings = Settings {
            allowed_languages: vec!["en".to_string()],
            ..Settings::default()
        };
        let page = StoredPage::from_analysis(
            "https://a.com".to_string(),
            analysis,
            vec![],
            vec![],
            &settings,
        );
        assert_eq!(page.status, STATUS_LINK_ONLY);
    }

    #[test]
    fn from_analysis_keeps_unknown_language_when_allowed_languages_set() {
        let analysis = DocumentAnalysis {
            title: Some("An article".to_string()),
            language: None,
            ..Default::default()
        };
        let settings = Settings {
            allowed_languages: vec!["en".to_string()],
            ..Settings::default()
        };
        let page = StoredPage::from_analysis(
            "https://a.com".to_string(),
            analysis,
            vec![],
            vec![],
            &settings,
        );
        assert_eq!(page.status, STATUS_INDEXED);
    }

    #[test]
    fn stored_page_deserializes_when_optional_string_keys_are_entirely_missing() {
        // Simulates what a narrow projection (e.g. `{"topic": 1}`) returns:
        // a document where `title`/`summary`/`type`/`topic` aren't merely
        // null, they're absent as keys. Without `#[serde(default)]` on
        // those fields, this fails to deserialize at all - which is
        // exactly what silently emptied out the topic badges.
        let doc = mongodb::bson::doc! {
            "url": "https://a.com",
            "questions": [],
            "answers": [],
            "claims": [],
            "analysis": mongodb::bson::to_bson(&DocumentAnalysis::default()).unwrap(),
            "internal_links": [],
            "external_links": [],
            "fetched_at": Utc::now().to_rfc3339(),
            "status": "indexed",
        };
        let page: StoredPage = mongodb::bson::from_document(doc).expect("should deserialize");
        assert_eq!(page.title, None);
        assert_eq!(page.topic, None);
    }

    fn snapshot_with_prompt_tokens(prompt_tokens: u64) -> RequestStatsSnapshot {
        RequestStatsSnapshot {
            llm_prompt_tokens: prompt_tokens,
            ..Default::default()
        }
    }

    #[test]
    fn daily_budget_gate_disabled_never_trips_regardless_of_spend() {
        let settings = Settings {
            llm_daily_budget_usd: 0.0,
            llm_price_per_million_input_tokens: 10.0,
            ..Settings::default()
        };
        let snapshot = snapshot_with_prompt_tokens(1_000_000);
        let gate = settings.daily_budget_gate(&snapshot, "2026-07-22");
        assert!(!gate.at_daily_budget_limit);
    }

    #[test]
    fn daily_budget_gate_rolls_baseline_forward_on_first_use() {
        // No baseline date yet (fresh Settings) - the very first call should
        // report a fresh roll to today, snapshotting current usage as the
        // new starting point, and day_spend should be zero since nothing's
        // been spent *since* that just-rolled baseline.
        let settings = Settings {
            llm_daily_budget_usd: 1.0,
            llm_price_per_million_input_tokens: 10.0,
            ..Settings::default()
        };
        let snapshot = snapshot_with_prompt_tokens(500_000);
        let gate = settings.daily_budget_gate(&snapshot, "2026-07-22");
        assert_eq!(
            gate.rolled_baseline,
            Some((500_000, 0, 0, "2026-07-22".to_string()))
        );
        assert_eq!(gate.day_spend_usd, 0.0);
        assert!(!gate.at_daily_budget_limit);
    }

    #[test]
    fn daily_budget_gate_rolls_baseline_forward_on_a_new_utc_day() {
        let settings = Settings {
            llm_daily_budget_usd: 1.0,
            llm_price_per_million_input_tokens: 10.0,
            llm_daily_baseline_date: "2026-07-21".to_string(),
            llm_daily_baseline_prompt_tokens: 100_000,
            ..Settings::default()
        };
        // Yesterday's baseline was 100_000 - today's snapshot has grown to
        // 900_000, but since the stored date is stale, the gate should roll
        // to today's live count (900_000) rather than measuring spend from
        // yesterday's baseline.
        let snapshot = snapshot_with_prompt_tokens(900_000);
        let gate = settings.daily_budget_gate(&snapshot, "2026-07-22");
        assert_eq!(
            gate.rolled_baseline,
            Some((900_000, 0, 0, "2026-07-22".to_string()))
        );
        assert_eq!(gate.day_spend_usd, 0.0);
    }

    #[test]
    fn daily_budget_gate_measures_spend_from_the_existing_same_day_baseline() {
        let settings = Settings {
            llm_daily_budget_usd: 10.0,
            llm_price_per_million_input_tokens: 10.0,
            llm_daily_baseline_date: "2026-07-22".to_string(),
            llm_daily_baseline_prompt_tokens: 100_000,
            ..Settings::default()
        };
        let snapshot = snapshot_with_prompt_tokens(1_100_000);
        let gate = settings.daily_budget_gate(&snapshot, "2026-07-22");
        // No roll needed - the baseline is already dated today.
        assert_eq!(gate.rolled_baseline, None);
        // (1_100_000 - 100_000) / 1_000_000 * $10 = $10.00
        assert_eq!(gate.day_spend_usd, 10.0);
        assert!(gate.at_daily_budget_limit);
    }

    #[test]
    fn daily_budget_gate_trips_only_once_spend_reaches_the_cap() {
        let settings = Settings {
            llm_daily_budget_usd: 10.0,
            llm_price_per_million_input_tokens: 10.0,
            llm_daily_baseline_date: "2026-07-22".to_string(),
            llm_daily_baseline_prompt_tokens: 0,
            ..Settings::default()
        };
        let under = settings.daily_budget_gate(&snapshot_with_prompt_tokens(500_000), "2026-07-22");
        assert!(!under.at_daily_budget_limit);
        let at_cap = settings.daily_budget_gate(&snapshot_with_prompt_tokens(1_000_000), "2026-07-22");
        assert!(at_cap.at_daily_budget_limit);
    }

    #[test]
    fn select_link_only_gc_candidates_disabled_returns_nothing() {
        let pages = vec![("https://a.com/1".to_string(), 0)];
        assert_eq!(select_link_only_gc_candidates(pages, 0, 0, 1_000), Vec::<String>::new());
    }

    #[test]
    fn select_link_only_gc_candidates_retention_selects_only_older_than_cutoff() {
        let day_ms = 24 * 60 * 60 * 1000;
        let now = 10 * day_ms;
        let pages = vec![
            ("https://a.com/old".to_string(), 0),       // 10 days old
            ("https://a.com/mid".to_string(), 6 * day_ms), // 4 days old
            ("https://a.com/new".to_string(), 9 * day_ms), // 1 day old
        ];
        // retention = 5 days: only "old" (10d) and "mid" (4d is NOT older
        // than 5d... wait, mid is 4 days old, under the 5-day cutoff).
        let selected = select_link_only_gc_candidates(pages, 5, 0, now);
        assert_eq!(selected, vec!["https://a.com/old".to_string()]);
    }

    #[test]
    fn select_link_only_gc_candidates_count_cap_selects_oldest_beyond_cap() {
        let pages = vec![
            ("https://a.com/1".to_string(), 100),
            ("https://a.com/2".to_string(), 200),
            ("https://a.com/3".to_string(), 300),
            ("https://a.com/4".to_string(), 400),
        ];
        // No retention, cap at 2 - the two oldest (1, 2) should be selected,
        // leaving the two newest (3, 4) alone.
        let selected = select_link_only_gc_candidates(pages, 0, 2, 1_000_000);
        assert_eq!(
            selected,
            vec!["https://a.com/1".to_string(), "https://a.com/2".to_string()]
        );
    }

    #[test]
    fn select_link_only_gc_candidates_count_cap_is_a_noop_when_under_the_cap() {
        let pages = vec![("https://a.com/1".to_string(), 100), ("https://a.com/2".to_string(), 200)];
        let selected = select_link_only_gc_candidates(pages, 0, 10, 1_000_000);
        assert_eq!(selected, Vec::<String>::new());
    }

    #[test]
    fn select_link_only_gc_candidates_combines_retention_and_count_cap_without_double_counting() {
        let day_ms = 24 * 60 * 60 * 1000;
        let now = 10 * day_ms;
        let pages = vec![
            ("https://a.com/ancient".to_string(), 0),        // 10 days old - retention hit
            ("https://a.com/older".to_string(), 3 * day_ms), // 7 days old - retention hit
            ("https://a.com/recent1".to_string(), 8 * day_ms),
            ("https://a.com/recent2".to_string(), 9 * day_ms),
        ];
        // Retention = 5 days catches "ancient" and "older" (2 pages).
        // Remaining after that: 2 pages ("recent1", "recent2"). Cap = 1
        // means 1 more must go - the oldest of what's left ("recent1").
        let selected = select_link_only_gc_candidates(pages, 5, 1, now);
        assert_eq!(
            selected,
            vec![
                "https://a.com/ancient".to_string(),
                "https://a.com/older".to_string(),
                "https://a.com/recent1".to_string(),
            ]
        );
    }

    #[test]
    fn select_link_only_gc_candidates_orders_oldest_first() {
        let pages = vec![
            ("https://a.com/3".to_string(), 300),
            ("https://a.com/1".to_string(), 100),
            ("https://a.com/2".to_string(), 200),
        ];
        let selected = select_link_only_gc_candidates(pages, 0, 0, 1_000_000);
        // Disabled (both 0) returns nothing regardless of order, so use a
        // count cap of 0 with retention on to actually exercise ordering -
        // covered by the dedicated cap test above. This test instead checks
        // the cap path directly picks in ascending fetched_at order.
        assert_eq!(selected, Vec::<String>::new());

        let pages = vec![
            ("https://a.com/3".to_string(), 300),
            ("https://a.com/1".to_string(), 100),
            ("https://a.com/2".to_string(), 200),
        ];
        let selected = select_link_only_gc_candidates(pages, 0, 1, 1_000_000);
        assert_eq!(
            selected,
            vec!["https://a.com/1".to_string(), "https://a.com/2".to_string()]
        );
    }

    /// Opt-in MongoDB-backed regression test for the provider-acceptance crash
    /// window. Set CLAIRITY_TEST_MONGODB_URI to a disposable test instance.
    /// The test leaves a durable "submitting" record (provider accepted, local
    /// batch ID write lost), reconciles it after restart, and verifies that the
    /// provider ID is persisted and restored as submitted work.
    #[tokio::test]
    async fn recovered_provider_batch_id_is_persisted_and_restored() {
        let Ok(uri) = std::env::var("CLAIRITY_TEST_MONGODB_URI") else {
            eprintln!("skipping MongoDB recovery test: CLAIRITY_TEST_MONGODB_URI is not set");
            return;
        };
        let database = std::env::var("CLAIRITY_TEST_MONGODB_DATABASE")
            .unwrap_or_else(|_| "clairity_recovery_tests".to_string());
        let store = Store::connect(&DbConfig { uri, database }).await
            .expect("connect test MongoDB");

        let job_key = format!("recovery-test-{}", Utc::now().timestamp_nanos_opt().unwrap_or_default());
        let page = PendingPage {
            url: "https://example.test/article".to_string(),
            canonical_url: "https://example.test/article".to_string(),
            internal_links: Vec::new(),
            external_links: Vec::new(),
            word_count: 12,
            prompt: "test prompt".to_string(),
            cache_boundary: None,
            queued_at: Utc::now(),
        };

        store.save_batch_job(&job_key, &[page], Utc::now(), "submitting").await
            .expect("persist pre-submission durable record");
        assert_eq!(store.load_unresolved_batch_job_keys().await.unwrap(), vec![job_key.clone()]);

        // This is the restart reconciliation write: provider-side inventory
        // found the exact durable job key and supplied its accepted batch ID.
        store.mark_batch_job_submitted(&job_key, "provider-batch-recovered").await
            .expect("persist recovered provider batch ID");
        // An acknowledgement retry must remain idempotent.
        store.mark_batch_job_submitted(&job_key, "provider-batch-recovered").await
            .expect("repeat recovered provider batch ID write");

        assert!(store.load_unresolved_batch_job_keys().await.unwrap().is_empty());
        let restored = store.load_submitted_batch_jobs().await.unwrap();
        let recovered = restored.iter().find(|(key, ..)| key == &job_key)
            .expect("recovered batch is restored after restart");
        assert_eq!(recovered.1, "provider-batch-recovered");

        let conflicting = store.mark_batch_job_submitted(&job_key, "different-provider-batch").await;
        assert!(conflicting.is_err(), "must not overwrite a previously recovered provider ID");
        store.batch_jobs.delete_one(doc! { "_id": &job_key }).await
            .expect("clean up recovery test record");
    }

}
