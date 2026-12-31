# Commit classification — durable-llm-batch-jobs

This document maps every commit on `durable-llm-batch-jobs` that is ahead of `dev` to the ordered implementation plan. It includes subsequent Step 1 persistence work and compiler-fix commits.

**Branch:** `durable-llm-batch-jobs`  
**Latest classified commit:** `77e964268e5c14c107934ee900da4aea1405ca8f`

## How to read this classification

The steps are an **ordered implementation plan**, not independent buckets. Later steps depend on the foundations established by earlier steps. A commit is classified by the requirement it advances; its presence does not mean that the whole step is complete.

1. MongoDB persistence — durable records and checkpoints.
2. Batch lifecycle — durable submission, result handling and completion.
3. Startup recovery — restore durable work after process restart.
4. Provider reconciliation — reconcile local records with provider-side jobs.
5. Persistent queue — persist and restore work waiting for submission.
6. Integration tests — verify crash/restart/retry behavior end to end.

Some commits add unit tests for the feature they exercise. They are classified with that feature, not Step 6: Step 6 specifically means end-to-end integration coverage for the ordered workflow.

## Step 1 — MongoDB persistence


- `6afbf73bda413f07f4cb758836e416d8ffbf367d` — Add durable LLM batch-job storage
- `9d0effaf3c16b1312698e2d90b1f534152d1ec8e` — Fix mutable batch checkpoint update
- `73aeee0dfb43462bb6245a166e67205e16f6f5a1` — Simplify initial checkpoint field serialization
- `640d1b7e245f268a95f4fcee5ae67bf31053236b` — Harden durable batch-job persistence for step 1
- `2927e2b149ee6dbaae3490f74ad78fc625047082` — Fix ownership of persisted batch payload BSON
- `981e45c3e95635a38d0de8c4c8cee5a1ea2739c3` — Add durable persistence model for single LLM jobs
- `56fd919f888626494bd93826e08d45834ac1aa03` — Add durable lifecycle handling to the shared synchronous analysis pipeline
- `f806ac4f0c13ba9351d9e7cf6bb9b203fe809207` — Persist API single-request LLM analyses
- `cbe07bf1e9edda9a7b1b34ea513453d38d3d6626` — Persist crawler synchronous LLM analyses
- TODO — Verify durable job and batch records against a live MongoDB instance.
- TODO — Verify idempotent inserts, updates, and page checkpoints against MongoDB.
- TODO — Verify required indexes are created and usable against MongoDB.
- TODO — Verify compatibility with existing and legacy MongoDB records.

## Step 2 — Batch lifecycle


- `8aa78708fc906f2a06fa85cd9727d795864d1e80` — Preserve ambiguous batch submissions for reconciliation
- `befdde6c73444b8cd5038ebd36e89b3edd2847e7` — Do not resubmit provider batches on local timeout
- `9d5cdc4a727736fb76cc900d77ebb6c1876f0d76` — Add durable per-page batch completion checkpoints
- `6d8ee846e4ff81325d0ae883a4c0fa148665f05a` — Track completed page indices in in-flight batches
- `ffd332bd2c86c4dee124520d71d66582e0b199ab` — Checkpoint each completed batch page
- `1825a8af99f91cf762713d6c6dc81e068f6f579c` — Update in-flight batch tests for page checkpoints
- `4f1c6457e091a8a49e5ab3558f9fec440daff0e8` — Make provider batch results serializable for durable recovery
- `828b6bccfba47a7e79aa83159e5b02efbe125b2a` — Persist fetched batch result payloads in MongoDB
- `46bfa99ccc628e0e869d60ccaa7c096be06f84db` — Resume batch processing from durable provider result snapshots
- `45eec49f8e7315a00953290a250455884fc59f93` — Test durable batch result payload serialization

## Step 3 — Startup recovery


- `d68b722ff7a92f9bf00bfbca7b32fd516cf359be` — Restore and checkpoint LLM batch jobs
- `b371da708e951a8d6eff3662d10fdade7746991a` — Load unresolved durable batch submissions
- `69708dc144ebaa6f29e71f818599249c4e950c43` — Recover interrupted single LLM jobs during startup
- `3e88f1042887e407e9c0c9645bb088e79454ca11` — Classify interrupted single LLM jobs during recovery
- `5a3a52df70222de120dcabdbe0d3b8332d646e01` — Test ambiguous single-job recovery schema
- `219a69a40986b9adca91762eeafdcd2b7336d065` — Scope single-job recovery to other process owners
- `e75b6583360a8d9edb532a2ba64d7637974243f4` — Tag single LLM requests with their process owner
- `a8a9bfa39578ff993c0f49caacfc2dc6842053ea` — Avoid classifying another live instance's jobs as abandoned
- `aa55f4a23b6213095a326735d18db85762c9b55f` — Resume queued single LLM requests after restart
- `66c35dc434b63dad2490ac5d4a799143474426f7` — Run queued single LLM recovery at startup
- `347f45f954e39e35c33aa4d01f2dfbf43285d20c` — Add atomic claim for queued single LLM recovery
- `34c6ccf3928b770c1baa7956957e323eda9da4be` — Use exclusive claims for queued LLM recovery
- `4cbbb02b38199fbda2a933ab08d580714f5adcc7` — Define synchronous request recovery capability contract
- `db13a770fa387caf69673ef760a04bcb8c7754d6` — Expose provider request identifiers from synchronous responses
- `1c12f660cd807ef6e635ca58abd68084a3ccb6dc` — Implement OpenAI stored completion lookup
- `306d8208ec1f568e9d86a4ebfc3cce73269edf41` — Declare Anthropic synchronous recovery unsupported
- `2a6f72808c7cc0749fbe5cc74d9ea47a10d2f5ae` — Test provider-specific synchronous recovery behavior
- `c217b36d952e52aa15434ca0278069c1a38285ea` — Remove redundant test backend construction
- `da1ef5919542cfcfcd3fa80b3945dd9f04f7e360` — Test unsupported Mistral and idempotency lookup paths
- `a622a2720beb685dc0ce076f656bcb2b92c18cda` — Test Anthropic message lookup is unsupported
- `5236d7a77263337aa040bba45e84c523327440de` — Assert stored completion is enabled only for OpenAI
- `3f33b266d497b06751e721c60a0b8d1a0736902c` — Persist stable synchronous request correlation and provider-ID fields
- `1cad18a42c7548bb432698e2c03036efe86a1207` — Persist provider request IDs before completing durable analyses
- `7b7ad68f8e0081deaa0d69e20390c9ebff6f4aa3` — Test durable synchronous recovery identifier serialization
- `46699ed1dd6e509428ebb69485c75868f2b71143` — Require a non-empty durable synchronous request key
- `432fb932414e5135cc6ad198a617408ac0c42487` — Persist explicit synchronous reconciliation outcomes
- `80c660897e806f099cafd76fead09ff3299d31d9` — Reconcile ambiguous synchronous jobs without resubmission
- `a55671c2bcd9b92218aabd53f6be08377e078232` — Run ambiguous-job reconciliation at startup
- `a553f6051c90c7f468b640e815ae996fb36c8d13` — Test persisted reconciliation outcome fields
- `1c44281d4a81c6a2bb5a184be56592d7e7efb659` — Record unknown when reconciliation backend is unavailable
- `b14b7497bd9abaeac5f1bdf25b55f46a9be8882b` — Report post-reconciliation startup job states
- `e7bb14588a0e12dd826b7381edb0ed2fc7362ddf` — Test legacy reconciliation field defaults
- `e4853bf4bdc159bed7d4ef3c3f24bab16a122de2` — Persist explicit operator resolution decisions for ambiguous single-request jobs
- `0f7ec51c7d98094800a50758e43d6865ee205c4e` — Add protected admin action for ambiguous LLM job resolution
- `f443a600d4f461af4826859ef1bb9b9d36ee7185` — Route explicit ambiguous LLM job operator resolution
- `ce56658b9f5139d8ed2c892c918a920b4a2f2c3e` — Add metadata-aware synchronous LLM dispatch hook
- `e903bceb6ac9f120d2d9180dcead538c719a6ef9` — Attach durable job metadata to OpenAI stored completions
- `30fa21c330dda232eecaad16250ea1594a4d077c` — Pass durable job IDs on initial and resumed synchronous dispatch
- `4385e89d3e8dfd47165ff23886cd96ec8c6c9a3f` — Add metadata-based synchronous lookup to the recovery contract
- `01b661efaed781297e37bfec5d407198c4612bfa` — Implement OpenAI stored completion lookup by durable metadata
- `c61bc20512c55c862f6c626c1882cf8bea1f6849` — Fall back to metadata lookup during ambiguous-job reconciliation
- `9bb51ce2c14049c90dad761d9f2116723ab3eb47` — Test unique and ambiguous metadata matches
- `193a36f09a5ee8cb789c9215330d34b77d895212` — Correct HTTP response framing in lookup tests
- `166cd7faaad29cde2658535a1225fb4a714626e8` — Update unsupported-provider lookup test for the expanded query
- `4ef0849c2cbf37f25e70d7fae0ac5bec34e8ed23` — Restore durable provider batches independently of crawler worker
- `cce8d468afe1e246ec9d771c18f8aff25ca0fa03` — Coordinate single-job and batch recovery before workers start
- `6c2310be5cf48b7aae7e867a8eaa02614739c991` — Add OpenAI batch HTTP contract coverage
- `c992aa9d20d396963ba4e3b0450f099afeed82ed` — Correct mock HTTP response framing
- `dd5ee75a2bfd9269e872f3a315e38705ea0ab1b3` — Add Anthropic batch HTTP contract coverage
- `85f2dde3ca07abf5304d70c3a560a53aeb7039b1` — Correct Anthropic mock HTTP response framing
- `18b3f949af2baef06d6039e482587af4d1014b66` — Derive Anthropic batch endpoint from configurable API root
- `faa773787e294bc425e3e58ff3bdf8feb5f584e1` — Cover OpenAI batch detail fetch before output download
- `bacbc33cd7e07899ee9d4aad2c28265d67074a4f` — Exercise Anthropic result status retrieval in HTTP test
- `510144ac1b83912a5c4c59e4cbbd042357eddddf` — Add Mistral batch HTTP contract coverage
- `12bfa489b4b1713a96ff05f0a1a20dc5ecd17c3e` — Remove brittle partial-body assertion from Anthropic mock

Current recovery behavior: OpenAI stored Chat Completions are retrieved by persisted provider completion ID first, then by exact `metadata.clairity_job_id` if the ID lookup is unavailable or returns 404. Metadata search is accepted only when exactly one matching completion is returned; zero or multiple matches remain unknown. New durable Anthropic and Mistral jobs are submitted as one-request provider batches. The Clairity job ID is the request `custom_id`; Mistral also receives it as batch metadata. The provider batch ID is persisted before polling. On restart, a persisted batch ID is polled directly; if it was not persisted before a crash, Mistral discovery uses exact batch metadata, while Anthropic discovery inspects only ended batches and requires an exact result custom-ID match. Existing ambiguous synchronous Anthropic/Mistral jobs are not retroactively converted to batches. No provider idempotency guarantee is assumed. The admin action permits an explicitly acknowledged retry, which may incur duplicate billing, or dismissal as unresolved; neither action fabricates a successful provider result.

Remaining Step 3 work, in implementation order:

- Completed — Attach the durable Clairity job ID as `metadata.clairity_job_id` to OpenAI stored Chat Completions on initial dispatch and queued-job resume.
- Completed — Recover OpenAI stored completions by exact `metadata.clairity_job_id` when the provider completion ID is absent; require exactly one metadata match and leave zero/multiple matches unknown.
- Implemented (verification pending) — Route new durable Anthropic and Mistral single jobs through one-request provider batches, use the durable job ID as the request custom ID, attach Mistral batch metadata, persist the provider batch ID, and recover by that ID or provider-side batch inventory. Anthropic recovery only considers ended batches and requires an exact custom-ID result match; Mistral can correlate in-progress batches by metadata.
- Implemented (verification pending) — Run durable batch reconciliation and restoration from `main.rs` before the server and workers start, independently of `CRAWLER_ENABLED`; crawler execution now only handles crawl queue work.
- Implemented (verification pending) — Add mock HTTP contract tests for OpenAI batch listing/status/output retrieval, Mistral batch listing/status and metadata, and Anthropic batch creation/listing/status/results retrieval with custom-ID mapping.
- Implemented (verification pending) — Exercise restart discovery after simulated provider acceptance using exact durable job metadata; assert that only the exact accepted batch is selected and that missing or multiple matches remain unresolved.
- Implemented (verification pending) — Add an opt-in MongoDB recovery test (`CLAIRITY_TEST_MONGODB_URI`, optional `CLAIRITY_TEST_MONGODB_DATABASE`) that starts from a durable `submitting` record, persists the recovered provider batch ID, verifies idempotent acknowledgement retry, restores the submitted job, and rejects a conflicting batch ID.
- Implemented (verification pending) — Add an opt-in integrated crash-window test (`CLAIRITY_TEST_MONGODB_URI`, optional `CLAIRITY_TEST_MONGODB_DATABASE`) that accepts a batch through a deterministic mock provider, deliberately skips the local provider-ID write to simulate process death, then invokes the same provider reconciliation helper used by startup and verifies the exact ID is persisted and the submitted job is restored. The test is in `src/crawler/bot.rs` and uses a unique durable job key.

## Step 4 — Provider reconciliation


- TODO — Discover and import orphaned OpenAI batches that have no matching in-memory or MongoDB Clairity job record. Independently inventory the configured OpenAI account (including when there are no unresolved local jobs), identify Clairity-owned requests only through explicit, durable request markers such as the Clairity batch `custom_id` convention or request metadata, retrieve completed output/error files, reconstruct the original page/request association, and create durable local records/checkpoints before processing results. Do not claim or import unrelated batches; never infer ownership from timestamps, model, endpoint, or request counts. If a batch's requests lack sufficient identifiers to map results safely to original Clairity pages, report/quarantine it for operator review rather than guessing. Cover completed and in-progress batches where the provider exposes enough reliable correlation data, and document provider-specific limitations.
- `739ae0881ffa7ed800f3dff74bba9d5c7a61c02c` — Add provider batch listing APIs for recovery
- `f50c0e17374f7cbee1e5020c261f6a6c36ee03be` — Add provider batch listing APIs for recovery
- `c02a34f8c7d7a965bbaf5f13d9f2df6b36602e06` — Add provider batch listing APIs for recovery
- `527304653e52c06040f2baab91b0366c1e48134d` — Add metadata-aware batch submission hook
- `62c3b2bcb861f4ef8f395d3fe4f495d01377ee5c` — Attach durable job metadata to OpenAI-compatible batches
- `31bffdfbf396102d0c7920a86975957381f75350` — Refactor metadata-aware provider submit method
- `0289d1e4db944ab57057e5533a3b437384f70e8f` — Reconcile ambiguous batch submissions using provider metadata
- `f6d9a0f7342eacb3e47ff8b9f8c318d468fb9525` — Paginate Mistral batch listing during recovery
- `dc2e1ece5fc0b74e3ebf0796cfcb1a339b49ecfd` — Clone provider metadata value explicitly
- `5321a4d95038bab1572fb19500efd43d2a5ff990` — Add durable batch-key inventory for provider reconciliation
- `b3ed98ba0dbd2789eabf319333557c472d3c5a13` — Detect provider batches missing durable MongoDB records
- `a684130c34dbfb03e96ca7aee515750e131ce6fc` — Correct Anthropic batch listing pagination and timestamps
- `6bf81656cff855d225ea3dc028c78d05ef25ea57` — Run provider orphan inventory even without unresolved jobs
- `8f17e0559f0a34d9d7871864d760aa40b3f016da` — Use Anthropic maximum batch-list page size
- `f4b743b5fcac111d19516d3f0138177c258a2ac1` — Embed durable job key in batch request custom IDs
- `b2f6cbe9ee33bb1c068489d3e8be396f33d02d62` — Test provider-safe batch request correlation IDs
- `eb6e62067e96876b91a954bb6e0ed5ff8caee2c9` — Preserve result mapping for batches submitted before correlation IDs
- `e1671d3e7ac92705937c8045dfe122672a1d66f9` — Reconcile completed Anthropic batches by durable request IDs
- `7d47b760ab7f0f984cb03722de1d94960fbce7a4` — Fail safely on incomplete Anthropic batch pagination
- `454659fc5d7b97b9ab2535dd0e952c701a3ed74a` — Fail safely on incomplete OpenAI batch pagination
- `95cca506f16627533d37ee94dc2c0d777b1ce2c1` — Test exact-match provider batch reconciliation
- `c29132572f16e9bb0888b763e68396ae3f322e7b` — Surface unresolved batch reconciliation in admin events
- `33bbafb41c186883cf428bdfe61a477c92c0bb21` — Clarify provider batch correlation capabilities
- `861deae3dd3d2f8f69f1c85ec07adf18a6c06138` — Detect repeated Mistral batch-list pages and stop stalled pagination.
- `54c6e20be58477b6e7febf5ae42ee49d433315e1` — Keep in-progress Anthropic batches quarantined until reliable correlation data is available.

**New outstanding Step 4 requirement — orphaned OpenAI batch import:**

- TODO — Discover and recover OpenAI batch jobs that Clairity does not know about: no in-memory job and no MongoDB job record. Enumerate provider batches, inspect their request/input and completed output data, identify Clairity-owned work using reliable request-level identifiers or payload evidence, reconstruct and persist the missing job/page associations, and feed recoverable results through the normal indexing pipeline. This must work for batches submitted before the current process started and after loss of Clairity's local job state. Never claim ownership from timestamps, model, endpoint, or request counts alone; quarantine unrelated or ambiguous batches and report why they cannot be imported. Add coverage for completed and in-progress batches, missing correlation data, duplicate imports, and restart during import.

This is broader than the existing orphan inventory, which detects provider batches without corresponding durable MongoDB keys but does not by itself reconstruct and import their work. OpenAI batch listing and output retrieval provide a starting point; safe import still depends on being able to recover each request's original Clairity URL/document association.

**Resolved limitation (not an outstanding implementation TODO):** Anthropic's batch list/retrieve responses expose batch IDs, status, timestamps, and request counts, but do not expose request custom IDs or caller metadata while a batch is in progress. Those fields cannot establish ownership, so Clairity deliberately does not reconcile or attach in-progress Anthropic batches to unresolved durable jobs. Reconciliation inspects only ended batches and requires an exact match against the request custom IDs in the results JSONL. If the provider later exposes a reliable pre-completion correlation mechanism, this capability can be revisited. Timestamps, models, and request counts must never be used to infer ownership.

## Step 5 — Persistent queue


- `0d05ce02f13c0ad5c970d20d6724ca29c43b9dbe` — Persist batch payload types
- `8d1f07a11ffe2129bfb47d0782fd8c1da083c1d1` — Persist and restore pending LLM batch pages
- `1713ca04a5b7e5cda937014f3ca24f4c8827f424` — Restore durable pending batch buffer
- `847297e8de2265975fa208749e6733efb6ef35ea` — Prevent recrawling restored pending batch pages
- TODO — Persist queued crawler URLs as durable frontier records.
- TODO — Persist priority and seed work in the crawler frontier.
- TODO — Persist dequeue and lease state so work is not lost or processed concurrently after restart.
- TODO — Acknowledge crawler queue changes durably before treating work as completed.

## Step 6 — Integration tests

- TODO — Test a crash after job persistence but before provider submission.
- TODO — Test provider acceptance followed by a crash before the provider job ID is persisted.
- TODO — Test interrupted provider result retrieval and recovery after restart.
- TODO — Test a crash after a page result is written but before its completion checkpoint is saved.
- TODO — Test a crash after a completion checkpoint is saved but before batch cleanup finishes.
- TODO — Test restoration of pending and in-flight work after process restart.
- TODO — Test that retries and reconciliation do not create duplicate provider submissions.
- TODO — Test that completed provider results are eventually persisted and are not lost across restart.


**No commit in this branch implements the planned end-to-end crash/restart/retry integration tests.** Unit tests for narrower lifecycle and provider-reconciliation behavior are listed under Steps 2 and 4 above; they do not satisfy Step 6.

## Does not fit the six implementation steps

- `f0044557bc0b6da7de38eb90eceb675baeba286a` — Clarify crawler startup documentation
- `b7b772aa170082101889f584377d8a69cb483f19` — Document durable pending batch buffer

These are documentation-only commits. They describe behavior or startup configuration but do not themselves implement one of the six functional steps.

---

**Important:** This is a commit-to-step map, not a completion report. A step is DONE only when all of its requirements are implemented and the relevant tests pass. Code being present or a commit being classified under a step is not sufficient evidence of completion.
