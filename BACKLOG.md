# Backlog

Deferred feature/architecture work — explicitly not built yet, no priority
order implied unless noted. Each item has enough context for a fresh
session (no memory of prior conversations) to pick it up. Update this file
whenever new backlog items come up or an item here gets built (move it to
a "done" note in the PR, then delete it from here).

## Exclusion / filtering overhaul

The current crawl-exclusion mechanism (`Store::add_exclusion` /
`crawler::is_excluded`) is a flat, case-insensitive **substring** match
against the full URL — no wildcards, no anchoring, no distinction between
"this exact subdomain" and "this domain and everything under it". Real
bug today: excluding `example.com` also excludes `notexample.com` and
`example.com.mirror.net`, since both genuinely contain that substring.

**Planned fix**: replace with structured pattern types — exact domain,
`*.domain` subdomain wildcard, path-prefix, and a regex escape hatch —
matched against the parsed host/path, not raw substring-in-string.

## Auto-exclusion by analysis signals (social/promotional score)

`DocumentAnalysis.is_social_media` and `DocumentAnalysis.promotional`
(both `Option<f64>`, 0.0–1.0) are LLM-judged signals already returned on
every analysis. Today, excluding a social-media or heavily-promotional
domain is entirely manual (add to crawl exclusions by hand). Proposed:

- Per signal (social, promotional, extensible to more later): a
  threshold + a three-state mode — **Off** / **List (manual approval)** /
  **Auto**.
- **List mode**: a page over threshold adds its *domain* to a candidates
  queue for review. Two separate actions on a candidate, not bundled:
  - **"Add to excluded list"** — stops future crawling of that domain,
    leaves whatever's already indexed from it alone.
  - **"Purge from corpus"** — deletes existing indexed pages from that
    domain (same semantics as the existing `/admin/corpus` "delete by
    domain" bulk action).
  - An admin can do either, both, or neither per candidate.
- **Auto mode**: same trigger, applied immediately without review. Needs
  its own setting for whether auto-exclusion also auto-purges existing
  corpus documents from that domain, since silently deleting content
  without review is a bigger step than just stopping future crawling.
- **Crawl exclusion vs. search exclusion as two separate destinations**:
  crawl exclusion stops future fetching (the existing mechanism); a new
  *search* exclusion keeps a page stored/indexed but filters it out of
  search results specifically — distinct from `link_only`, which exists
  for a different reason (thin/duplicate/wrong-language content, decided
  at index time). Each rule needs to say which destination it targets.
- New page, `/admin/exclusions` (spans both crawl-time and search-time
  exclusion, so not nested under `/admin/corpus` alone) — linked from both
  `/admin/corpus` and `/admin/search` nav. Shows: the rule settings (mode
  + threshold per signal, purge-on-auto toggle), the pending-approval
  queue with the two per-candidate actions above, and a search box over
  everything already excluded (crawl + search, domain/topic/type/document)
  so an admin can check "is X already excluded" without scrolling a flat
  list.
- **Risk flagged, not yet resolved**: auto-excluding (and especially
  auto-*purging*) a whole domain off a single flagged page is one bad LLM
  judgment away from destroying a domain that's actually fine. Leaning
  toward requiring 2 consecutive flagged pages before **Auto** acts (List
  mode can still act on just one, since a human reviews it before
  anything destructive happens) — not decided, revisit before building.

## Domain allow-list for crawling

User's stated workflow: seed N specific domains as the *only* ones
actually crawled for content, while still discovering and keeping links
to other domains encountered along the way (not actively crawled, but not
thrown away either — so adding a domain to the allow-list later doesn't
require rediscovering everything that already pointed at it). Explicitly
flagged "no priority" when raised.

## Live activity log grouping

Idea: collapse the live activity feed into one entry per "job" (a page's
full fetch→analyze→store sequence, or a batch's full
submit→poll→complete sequence), expandable to show every step. Roughly
half is free: most per-page events already share `url` as their event
subject, so grouping those client-side needs no backend change. The batch
lifecycle is harder — "submitting batch"/"batch submitted"/"batch
ready"/"received analysis" events currently use generic subjects like
`(admin)` or per-page URLs, not a shared `batch_id`, so grouping those
would need batch events tagged with their `batch_id` as the subject
first.

## Settings UX overhaul

`Settings` has grown to ~90 fields in one flat Mongo document with no
grouping, versioning, or migration path, spread somewhat arbitrarily
across `/admin/crawler` and `/admin/search`. Proposed: group fields into
collapsible sections by concern, add a per-field reset (not just
reset-everything), and specifically rebuild the `/admin/search`
ranking-weights section with presets ("favor recency," "favor depth,"
etc.) instead of nine raw number inputs with no visualization of what
changing them actually does to result order.

## Persist batch queue across restarts

`BatchQueue` (pending pages awaiting submission, and in-flight batches
awaiting results) is in-memory only. A redeploy — which happens on every
merge to `dev` in this workflow — silently discards already-fetched,
already-prompt-built pages sitting in the buffer, with no recovery and no
log entry marking the loss. Proposed: persist pending + in-flight
`PendingPage`s to Mongo so a restart can resume instead of losing that
work. Highest-value-at-risk data in the whole in-memory-state set (see
`CrawlQueue`/`PriorityQueue`/`SitemapCache`/`RobotsCache`, all of which
have the same non-persistence tradeoff but hold less unrecoverable value
per entry).

## Document date/era extraction + recency ranking

Real example: an indexed article titled "Is the Bush Administration
Imposing Fascism on the United States?" is almost certainly from the
mid-2000s, but nothing in the pipeline captures that, so it can't be
penalized for staleness or preferred for a query that's actually asking
about that era. Proposed:

- Add two fields to the analysis schema (`models/analysis.rs` + the LLM
  prompt schema): `stated_date` (whatever explicit date the document
  itself gives — byline, "last updated," visible text; null if none) and
  `inferred_era` (the LLM's own best-guess year/period from internal
  content clues — technology mentioned, events referenced, prices, who's
  in office — computed **unconditionally**, not just as a fallback when
  `stated_date` is missing).
- **Anti-gaming check ("the fuse"), done in app code, not the LLM**:
  compare the two. Some SEO sites bump a page's "last updated" timestamp
  without changing the substance, faking freshness. If `stated_date` is
  recent but `inferred_era` is much older (threshold TBD, a few years),
  treat `inferred_era` as the real age for ranking and optionally apply an
  explicit small penalty for the mismatch itself, since faking freshness
  is itself a low-quality/manipulative signal worth remembering about the
  domain generally.
- **Ranking integration**: a new `ranking_weight_recency` setting, age
  computed from whichever date wins the check above. Weighted harder for
  `type == "news"` than for evergreen types (tutorial/reference/faq) — a
  2019 tutorial barely matters, a 2003 news article matters a lot.
  Simplest version: a flat recency weight plus a type multiplier for news
  specifically, not a fully general per-type recency curve.
- **Display**: likely worth a result-card badge showing the resolved date
  (and a "dated"/mismatch flag), similar to the existing paywall/
  confidence badges.
- Related to the still-blocked author/byline extraction fix above —
  `stated_date` extraction is the same kind of problem (find an explicit
  signal in the raw HTML/text before it's stripped for the prompt), and
  the two could plausibly be extracted together. Not yet built.

## Consolidate pause/cap/scope gating logic

`crawl_queue`, `priority_queue`, `batch_queue`, and `verify_queue` each
have different, ad hoc rules for which global gates (pause,
`max_indexed_pages`) they respect or bypass, re-checked separately at
each queue's dequeue call site. This already produced one real bug this
session (priority queue was silently blocked by `max_indexed_pages` even
though every doc comment said it should behave like it's exempt from
pause too — fixed, but the *pattern* that caused it is still there).
Proposed: pull the gating rules into one shared "is this queue allowed to
advance right now" check instead of re-deriving it ad hoc every time a
new global gate gets added.

## Author/byline extraction fix

Real bug report: an indexed article with a clear byline (e.g. "Posted on
May 2, 2025 by Michael LaBossiere" on
`https://aphilosopher.drmcl.com/2025/05/02/`) shows no author in the
search result, even though the result-card template already renders
`entities.authors` when it's populated — confirmed by code trace, so this
is an extraction gap, not a display gap. Two generic (non-site-specific)
candidate fixes, per the user's explicit constraint **"Avoid adding a site
specific html tag for the author"**:

- Standard `<meta name="author">` / JSON-LD `author` extraction from the
  raw HTML before it's stripped for the LLM prompt.
- A generic "By NAME" / "Posted ... by NAME" text-pattern match over the
  cleaned document text.

**Blocked**: direct fetch of the example URL fails in this sandbox both
via `curl` (agent-proxy policy denial for non-allowlisted domains) and via
`WebFetch` (genuine 403 from the site itself, likely bot-protection) — so
the actual HTML/byline markup on that page hasn't been inspected yet.
Needs either the user to paste the relevant HTML snippet, or some other
way to inspect the page, before either candidate fix can be implemented
correctly instead of guessed at.

## Property-based testing over discrete Settings interactions

A manual audit this session (see the now-fixed `require_title`/thin-content
contradiction, the `semantic_only` zero-results gap, and the
`crawl_link_mode` naming mismatch) found real bugs by exhaustively tracing
small clusters of boolean/enum settings through the code paths they share.
That technique doesn't scale to `Settings`' full ~90-field surface by hand.
Proposed: add `proptest` as a dev-dependency and write generators over
`Settings` (or targeted sub-clusters of it) that assert invariants like
*"a page reaching a skip-path is never `STATUS_INDEXED`"* or *"`search_mode
= semantic_only` never returns fewer candidates than `keyword_only` alone
would for the same query"* - catching this whole class of contradiction
automatically, on every future settings addition, instead of needing a
fresh manual audit each time. Not started - a real, scoped, buildable
follow-up to this session's manual audit, not just a restatement of it.

## LLM-driven settings advisor

Idea: with ~90 settings across `/admin/crawler` and `/admin/search`
(itself flagged in the "Settings UX overhaul" item above), have an LLM
call analyze current operational stats and propose concrete setting
changes, reviewed as an old/new diff before an admin applies them with
one click - never auto-applied. Two distinct use cases raised, not
necessarily one mechanism:

- **Crawler tuning**: feed it live operational signals (batch
  pending/in-flight counts, queue lengths, drop rates, adaptive word
  pool state, cost-per-page) and ask it to suggest concrete setting
  changes (e.g. `max_concurrent_domains`, `batch_size`,
  `max_queue_size`) to address whatever looks constrained.
- **Search-quality tuning**: harder, needs an actual evaluation loop, not
  just a stats dump. Sketch: pull the current top types/topics, have the
  LLM compose a handful of realistic queries against them, run those
  queries through the real search path, have the LLM judge whether the
  results look right, then propose either ranking-weight adjustments or
  corpus gaps to fill (or domains to drop) based on what it saw.

**Shared mechanism, once both are worked out**: bundle the relevant
settings subset into a prompt with the stats/eval context, ask for a
JSON object of proposed new values back, render an old-vs-new diff on an
admin page, apply only on explicit confirm.

**Open questions, not decided**:
- Which settings are even eligible for the LLM to touch - all of them,
  or a curated allow-list? (Almost certainly not ones with safety
  implications like `max_indexed_pages` or exclusion patterns, without
  more thought.)
- Cost: this is an extra LLM call (or several, for the query-and-judge
  loop) on top of the existing analysis/embedding calls - how often
  would this realistically run, and does it need its own rate limit or
  cooldown?
- What's actually sent as "current statistics" - needs a concrete list,
  not just "the stats," especially for the crawler-tuning half.
- The search-quality half's query-and-judge loop is real, unbuilt
  machinery (compose queries → run them → have the LLM evaluate its own
  search results) - significantly more work than the crawler-tuning half
  alone. Could ship as two separate features on two different timelines
  rather than one.

Not started - raised as an idea, needs a real design pass before
building either half.

## Paid-tier: on-demand article summarization

Idea: for paid customers, a button on a search result that sends the
article for LLM summarization on demand ("click instead of reading the
whole thing") and returns the summary inline, rather than relying on the
summary already generated at index time.

**Blocking gap, not yet resolved**: there is currently no concept of a
"paid customer" anywhere in this codebase - `Settings.api_auth_enabled`/
access tokens (see `src/admin/mod.rs`) gate API quota, not payment tiers,
and there's no billing integration at all. This feature can't be scoped
concretely until that distinction exists (a new user/tier model, or at
minimum a new token flag) - a real prerequisite, not just a detail to
fill in later.

Also open: is this meant to produce a *different* summary than the one
already stored from indexing (e.g. more detail, request-time freshness,
answering a specific question about the article), or literally the same
summary already sitting in `DocumentAnalysis.summary` re-served behind a
paywall? If the latter, no new LLM call is needed at all - just gating an
existing field. If the former, this is a real on-demand `/api/analyze`-
style call per click, with its own cost/latency/rate-limit questions
(same category of concern as the settings-advisor idea above).

Not started - needs the payment-tier question answered before this can
be scoped as an actual implementation plan.

## Deferred design questions (from the numbered task list)

- **Task #35 area, extended**: post-analysis type/topic exclusion — a
  setting to exclude everything the LLM classifies as a given `type`
  (e.g. `forum_thread`) from being indexed, distinct from
  `document_types` (which is just the taxonomy fed into the prompt
  schema, not a filter). Related to the auto-exclusion-by-signal item
  above; could plausibly be unified into the same mechanism (a "type"
  signal alongside "social"/"promotional").
- **Task #66**: title fallback from the HTML `<title>` tag (so a page
  awaiting batch results isn't shown as "Untitled"), combined with a new
  `exclude_page` flag (e.g. for `word_count < 100`) decoupled from title
  presence. User explicitly flagged this needs a design conversation
  before implementation ("We have to think about it") — no further input
  given since. Do not build without checking in first.
