# API Reference

Signatures are the code's, held to it by `tests/api_doc_parity.rs` (`async` first for an `async fn`, paths cut to their
last segment); the check reads the documented rows, so a public fn this page omits is not caught.
Each list of a type's fields names every public field of that type, typed where a bullet gives a type, and the guides'
trait and impl fences show the traits' own signatures, both held by the same test.
`cargo doc --no-deps -p memory-engine --all-features --open` builds the full API documentation; it is not hosted.

This page summarizes the public API surface of the `memory-engine` crate.

## Entry Points

`MemoryEngine`
: Facade over all memory primitives. Its methods take `&self`; the builder's take `self`, and the `(free function)` rows take neither. Thread-safe via internal connection pool and `RwLock`-protected caches. Share across threads with `Arc<MemoryEngine>`.

`EngineConfig`
: Configuration for file-backed engines, built with `EngineConfig::new(path, embed_dim)` and its `with_*` setters (`with_backend`, `with_read_pool_size` (default: 4), `with_search_config`, `with_backup_dir`, `with_upcaster_registry`, `with_read_only`); its fields are private.

## Public Methods by Category

### Lifecycle

| Method                | Signature                                                  | Description                                                                                                                    |
| --------------------- | ---------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| `builder`             | `(embed_dim: usize) -> MemoryEngineBuilder<InMemory>`      | Start building an engine: `.build()` opens it in memory; `.path(p)` makes it file-backed, created or opened at `p`, whose recorded dimension must equal `embed_dim`. |
| `MemoryEngineBuilder::declared_identity` | `(self, identity: EmbeddingFingerprint) -> Self` (file builder) | Open only a store whose recorded embedding identity equals `identity`, checked read-only before any migration (#1065). |
| `MemoryEngineBuilder::denylist` | `(self, literals: Vec<String>) -> Self` (any builder) | The author's names to hide, which every write then redacts ([reach](redaction.md#the-denylists-reach)); a method's own `denylist` parameter adds to them. An empty list is an explicit "none". Not part of `EngineConfig`: the `restore_*` functions and `into_config` drop it. |
| `denylist` | `(&self) -> Option<&[String]>` | The list the engine was built with, `None` when none was given. |
| `MemoryEngineBuilder::machines` | `(self, names: impl IntoIterator<Item = String>) -> Self` (any builder) | The deployment's machine names: a top-level `machine` equal to one, in an event payload or fact metadata, is stored as written, where `erase --machine` looks (#1136). `build` refuses a name that is not a lowercase DNS label. |
| `read_recorded_embedding` | `(db: &Path) -> Result<RecordedEmbedding>` (free function) | What a store records of its embedding (identity, bare dimension, or nothing), read at any schema version without migrating. |
| `restore_json`        | `(snapshot_path: &Path, config: &EngineConfig) -> Result<Self>` | Restore from a JSON snapshot into a new file-backed engine. Auto-detects gzip/zstd compression. Config path must not exist.    |
| `restore_json_memory` | `(snapshot_path: &Path) -> Result<Self>`                        | Restore from a JSON snapshot into a new in-memory engine. Auto-detects compression.                                            |
| `restore_sqlite`      | `(backup_path: &Path, config: &EngineConfig) -> Result<Self>`   | Restore from a `dump_sqlite()` backup of any schema version into a new file-backed engine, migrated on open. Only accepts clean VACUUM INTO backups (no live WAL DBs). |
| `embed_dim`           | `(&self) -> usize`                                         | Return the configured embedding dimension.                                                                                     |
| `is_file_backed`      | `(&self) -> bool`                                          | Whether the engine uses a file (vs in-memory).                                                                                 |

### Ingest

| Method     | Signature                                                                                        | Description                                                                                                                                                  |
| ---------- | ------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `ingest`   | `async (&self, event: &NewEvent) -> Result<i64>`                                                       | Append an event to the log. Returns the event ID.                                                                                                            |
| `add_fact` | `async (&self, req: &AddFactRequest, embedder: Arc<dyn EmbeddingProvider>, classifier: Option<Arc<dyn PersistenceClassifier>>) -> Result<i64>` | Compute embedding, blake3 hash, resolve scope, optionally auto-pin via classifier, and insert a fact. Embedding is computed before acquiring the write lock. |

The deferred path (#1021) stores a fact without waiting for an embedder; the [embedding queue](#embedding-queue) gives it its vector later:

| Method               | Signature                                      | Description                                                                                                                                                                                                                                                                           |
| -------------------- | ---------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `add_fact_deferred`  | `async (&self, req: &AddFactRequest) -> Result<i64>` | Insert the fact with no vector and queue it, in one transaction, then wake the drain. Same gates and validation as `add_fact`; no classifier (`opts.pinned`, else unpinned), no identity recorded. Full-text search finds it at once; no vector reader sees it until it is embedded. |
| `embed_work_arrived` | `async (&self)`                              | Resolves once a deferred write has committed since the last wake; one stored wake covers every write made while no drain waited.                                                                                                                                                     |

### Embedding queue

The two steps of a deferred-embedding drain (#1021); the drain loop is the consumer's (`memory-engine-mcp`'s `drain::run`).

| Item                      | Signature                                                                                                                             | Description |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------- | ----------- |
| `next_embedding`          | `async (&self) -> Result<NextEmbedding>`                                                                                                    | The item to embed next: `Due(PendingEmbedding)`, `NotBefore(time)` of the earliest waiting item, or `Idle`. Failed items are never offered. |
| `settle_embedding`        | `async (&self, item: &PendingEmbedding, result: Result<Vec<f32>>, fingerprint: &EmbeddingFingerprint, backoff: Backoff) -> Result<Settled>` | Record the embedder's answer. A vector fills the fact (never over another vector) and leaves the queue: `Embedded`; one the store refuses (width, identity) backs the item off: `Retrying`. `Embedder(Unreachable)`: no item changes, `Unreachable`. `Embedder(KeyRejected)`: the queue pauses, `KeyRejected`. `Embedder(InputRejected)`: the item fails, `Rejected`. Any other error backs only the item off by `backoff.delay(attempts + 1)`: `Retrying`. An answered request clears the pause. Refused on a read-only engine. |
| `read_embed_queue_status` | `(db: &Path) -> Result<EmbedQueueStatus>` (free function)                                                                             | The queue's depth, oldest waiting item, failed count, pause and its error, last success and last error, through one read-only SQLite connection: builds no engine, takes no lock, never migrates. A store at another schema version is a `Migration` error. |
| `Backoff`                 | `{ base: Duration, cap: Duration }`; `Backoff::DEFAULT` (1 s, 60 s); `delay(self, n: u32) -> Duration`                                | The per-item retry schedule: `delay(0)` is zero, else `min(cap, base·2^(n−1))`, saturating at `cap`. |
| `Settled`                 | `Embedded`, `Rejected`, `Retrying`, `Unreachable`, `KeyRejected`                                                                      | What `settle_embedding` did; the drain paces itself by it. |
| `next_prompt_embedding` | `async (&self, fingerprint: &EmbeddingFingerprint) -> Result<NextPrompt>` | The kept prompt to embed next under this identity (#1339): `Due(PendingPrompt)`, `NotBefore(time)` or `Idle`. A prompt this identity embedded or refused is not offered again; one that another identity embedded or refused is. The drain asks only when no memory is due. |
| `settle_prompt_embedding` | `async (&self, item: &PendingPrompt, result: Result<Vec<f32>>, fingerprint: &EmbeddingFingerprint, backoff: Backoff) -> Result<Settled>` | As `settle_embedding`, for a prompt. The vector or the refusal is stamped with `fingerprint.digest()`; the store's recorded identity is neither read nor set, and an unreachable embedder or a rejected key changes nothing in the store, the queue's pause included. |
| `prompt_queue_status`, `read_prompt_queue_status` | `async (&self) -> Result<PromptQueueStatus>`; `(db: &Path) -> Result<PromptQueueStatus>` (free function) | The prompts kept, those with no vector yet and those the embedder refused; the free function reads as `read_embed_queue_status` does. |
| `search_prompts` | `async (&self, scopes: &[String], terms: Option<String>, vector: Option<(Vec<f32>, &EmbeddingFingerprint)>, machine: &str, limit: usize) -> Result<Vec<PromptHit>>` | The prompts of past sessions nearest to a query (#1351), in the Homes at `scopes`, best first: the full-text index and the vectors of the query's own embedding identity, each 50 deep, fused by reciprocal rank; a text once, at its newest date. Never a prompt whose text a forget or an erasure blocks, nor one of a session with an open segment on `machine`. A path that names no scope yet is skipped. |
| `get_prompt` | `async (&self, event_id: i64, scopes: &[String], machine: &str) -> Result<Option<PromptHit>>` | The prompt whose event's row is `event_id`, when `search_prompts` over the same Homes from `machine` could return it. Its ID in `recall` is that number, negated; `forget_fact` and `unforget_fact` take the negative ID. |
| `index_stored_prompts` | `async (&self, dry_run: bool) -> Result<prompts::IndexReport>` | Keep the prompts the store already holds as events (#1352), once: each main agent's prompt event with no row, redacted again with today's rules and the author denylist, under the keeping rule; a blocked text stays out. The report holds counts only. A dry run counts the same and writes nothing. |

### Facts

| Method              | Signature                                                     | Description                                           |
| ------------------- | ------------------------------------------------------------- | ----------------------------------------------------- |
| `get_fact`          | `async (&self, id: i64) -> Result<Fact>`                            | Retrieve a fact by ID. Returns `NotFound` if missing. |
| `list_active_facts` | `async (&self, limit: Option<usize>) -> Result<Vec<Fact>>`          | List non-expired facts; `Some(n)` pushes SQL `LIMIT`. |
| `recent_homes`      | `async (&self, n: usize) -> Result<Vec<String>>`                    | The scopes that hold active facts, as paths, the one with the newest work first (#1228). |
| `list_summaries`    | `async (&self, level: &ConsolidationLevel) -> Result<Vec<Summary>>` | List summaries filtered by consolidation level.       |

### Scopes

| Method               | Signature                                     | Description                                                                                       |
| -------------------- | --------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| `ensure_scope_path`  | `async (&self, path: &str) -> Result<i64>`          | Create any missing segment of a scope path and return the leaf's id. Refused on a read-only engine. |
| `resolve_scope_path` | `(&self, path: &str) -> Option<i64>`          | The read-only twin: the path's id from the cached scope tree, or `None`. Never creates a node.      |

### Store lock

| Item                         | Signature                                               | Description                                                                                                                                             |
| ---------------------------- | ------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `StoreLock::acquire`         | `(db: &Path) -> Result<Self, StoreLockError>`      | Take the exclusive advisory lock `<db>.store-lock` without waiting. `Held` when another process holds it, `Io` when it cannot be opened. Released on drop. |
| `StoreLock::path`            | `(&self) -> &Path`                                      | The lock file.                                                                                                                                          |
| `operator_key_path`          | `(db: &Path) -> io::Result<PathBuf>`                    | Where a server whose nightly job is on publishes its operator key: `<db>.operator-key`, symlinks resolved as for the lock. `memory-engine-cli nightly` reads it. |

### Query

| Method          | Signature                                                   | Description                                                                                                                             |
| --------------- | ----------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `query`         | `async (&self, query: &SearchQuery) -> Result<Vec<SearchResult>>` | Hybrid search combining FTS5, vector similarity, and RRF merge. Respects scope filtering. Returns empty results for nonexistent scopes. |
| `execute_query` | `async (&self, query: &MemoryQuery) -> Result<QueryResponse>` | Fluent query builder API composing scope, temporal, search, and filter dimensions; answers a `QueryResponse` (`results: Vec<SearchResult>`, `diagnostics: QueryDiagnostics`). See `MemoryQuery` below.                             |
| `execute_query_with_pending_embedding` | `async (&self, query: &MemoryQuery, embedding: impl Future<Output = Option<Vec<f32>>> + Send) -> Result<QueryResponse>` | `execute_query` whose embedding is still being computed: the full-text search runs while `embedding` is pending and the vector search starts when it yields. The answer is `execute_query`'s for `query` with that embedding, or for `query` as given when it yields `None`; an explicit `SearchMode::Fts` ignores it. |
| `execute_query_with_full_text_first` | `async (&self, query: &MemoryQuery, embedding: impl Future<Output = Option<Vec<f32>>> + Send, full_text: impl FnOnce(QueryResponse) + Send) -> Result<QueryResponse>` | `execute_query_with_pending_embedding`, calling `full_text` at most once, as soon as the full-text search and its fetch end, with the answer a missing embedding would give, while the vector search keeps running. Never called for a query without text, with an embedding of its own or an explicit `SearchMode::Vector`, on a missing scope or a store error. The answer handed over is the live store's alone (no archive fallback); when `embedding` yields `None`, the answer returned is the one handed over. `full_text` must not block. |

`SearchQuery` fields:

- `text: Option<String>` -- FTS query string.
- `embedding: Option<Vec<f32>>` -- query vector for semantic search.
- `mode: SearchMode` -- `Fts`, `Vector`, or `Hybrid`.
- `limit: usize` -- max results.
- `rerank_depth: Option<usize>` -- how many candidates to pass to the reranker before truncating to `limit`; clamped to at least `limit`, and `None` falls back to `limit`.
- `valid_at: Option<Timestamp>` -- temporal filter on valid time; instants outside years 0000-9999 are refused.
- `fact_type: Option<FactType>` -- filter by fact type.
- `scope: Option<ScopeQuery>` -- scope resolution strategy.
- `metadata: Vec<MetadataPredicate>` -- metadata predicates both channels apply (an AND-list).

`MemoryQuery` fields (all optional, AND semantics):

- `scope: Option<ScopeQuery>` -- scope filter.
- `period_start: Option<Timestamp>`, `period_end: Option<Timestamp>` -- temporal period overlap `[start, end)`; `start` must be before `end`, else a validation error, and bounds outside years 0000-9999 are refused.
- `text: Option<String>` -- FTS query (triggers search path).
- `embedding: Option<Vec<f32>>` -- vector query (triggers search path).
- `search_mode: Option<SearchMode>` -- override inferred mode (default: infer from text/embedding).
- `fact_type: Option<FactType>` -- filter by fact type.
- `min_importance_score: Option<f64>` -- minimum materialized importance score.
- `pinned_only: bool` -- return only pinned facts.
- `limit: Option<usize>` -- max results (default: 50).
- `valid_at: Option<Timestamp>` -- point-in-time filter (mutually exclusive with period); instants outside years 0000-9999 are refused.
- `metadata: Vec<MetadataPredicate>` -- metadata predicates every result passes (an AND-list; `metadata(p)` appends
  one), applied by both search channels and the store-path listings.
- `include_expired_probe: bool` -- also count expired facts matching the FTS query (one extra SQL count; needs `text`).
- `include_archives: bool` -- also brute-force search the archived `.pak` files when the live results leave room under
  the limit; a slow fallback (`archive` feature). Archived facts pass the query's own filters, valid time included, and
  follow the live results in their own order.

`SearchResult` fields:

- `fact: Fact` -- the matched fact.
- `score: f64` -- relevance score (search path) or `importance_score` (store path); an archived fact's score has its own
  scale.
- `match_type: MatchType` -- `Fts`, `Vector`, `Both`, `ImportanceRank` or `Archive` (non-exhaustive).
- `fts: Option<ChannelScore>` -- the full-text channel's `rank` (1 is its best) and raw `score`; `None` when it did not find the fact, and on the store and archive paths.
- `vector: Option<ChannelScore>` -- the vector channel's `rank` and raw `score`, `None` under the same rule.

### Consolidation

| Method        | Signature                                                                                                                                 | Description                                                                                                                                                                                                         |
| ------------- | ----------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `consolidate` | `async (&self, generator: Arc<dyn SummaryGenerator>, embedder: Arc<dyn EmbeddingProvider>, config: &ConsolidationConfig) -> Result<ConsolidationStats>` | Run three-pass consolidation: local dedup, cluster fusion, global integration. The generator produces summary text; the embedder projects it into the fact vector space. Drops the removed duplicates' edges from the graph. |
| `near_pairs` | `async (&self, class: VisibilityClass, config: &ConsolidationConfig) -> Result<NearPairs>` | List the near pairs of one visibility class, newest memories first, and expire nothing (#1277). |
| `near_pairs_of` | `async (&self, class: VisibilityClass, config: &ConsolidationConfig, members: &[FactId]) -> Result<NearPairs>` | `near_pairs` restricted to the pairs of a member of `members` with another member or a memory a cycle already processed: the comparisons grow with the members times the Home, not the Home squared. |
| `visibility_class` | `async (&self, home: i64, user: i64) -> Result<VisibilityClass>` | The class of a Home (the user's scope, a project under it, a machine's bucket), checked against the stored scopes. |
| `run_unit_cycle` | `async (&self, class: VisibilityClass, cycle: &dyn DreamCycle) -> Result<UnitReport>` | Run a dream cycle over one class and return its unapplied report ([dream cycle](../advanced/dream-cycle.md)). |
| `apply_unit_report` | `async (&self, unit: &UnitReport) -> Result<ApplyResult>` | Apply a unit's report inside its class, or refuse it whole. |

`ConsolidationConfig` fields:

- `dedup_threshold: f32` -- cosine similarity threshold for dedup, in `[0.0, 1.0]` (default 0.90). Facts with similarity **>=** this value are merged; `1.0` merges only exact duplicates.
- `cluster_threshold: f32` -- cosine similarity threshold for grouping related facts into a cluster (single-linkage), lower than `dedup_threshold` (default 0.85).
- `min_cluster_size: usize` -- minimum facts to form a cluster (must be `>= 2`; default 2).

### Nightly job

One unit of [the nightly job](mcp-server.md#the-nightly-job) (#1289, ADR-0022): `prepare_unit` reads and decides, and
`commit_unit` writes once. The order of the units, their yielding to session starts and the schedule are the server's.
The record types are in `types::nightly` (namespaced, never flat).

| Method | Signature | Description |
| ------ | --------- | ----------- |
| `prepare_unit` | `async (&self, class: VisibilityClass, run: Timestamp) -> Result<PreparedUnit>` | Run one unit over `class` with the deterministic cycle and list the near pairs of the memories it read; write nothing. `run` is when the run began, which names it. |
| `PreparedUnit::record` | `(&self) -> &UnitRecord` | What the unit read and decided. |
| `PreparedUnit::finishing` | `(&self, finished: &[(i64, Option<NoSummary>)]) -> UnitRecord` | The record as a commit that finishes the segments `finished` would keep it, less the importance each rescoring replaces: what a dry run reports. |
| `commit_unit` | `async (&self, unit: &PreparedUnit, finished: &[(i64, Option<NoSummary>)]) -> Result<RunUnit>` | Write the rescorings and outcome tags, the `dream_cycle` marks, the marks of the finished segments and the record in one transaction. Held proposals are kept, not acted on. |
| `failed_unit` | `(home: i64, run: Timestamp, class_of_error: &'static str) -> UnitRecord` | The record of a unit that failed, unwritten; it holds the class of the error, never a message. |
| `fail_unit` | `async (&self, home: i64, run: Timestamp, class_of_error: &'static str) -> Result<RunUnit>` | Keep that record, so that the next run takes the Home again. |
| `decide_proposal` | `async (&self, unit: i64, position: usize, act: ProposalAct) -> Result<Decision>` | The owner's decision on the proposal held at `unit`/`position` (#1396): apply it, reject it, or revert it once applied. The change and its record are one transaction, a proposal is decided once, and the same change is not held again. `NotFound` at an empty address; `CycleError::Proposal` with the refusal (decided, changed since the report, not applied, what was applied changed since, not clean, unsupported), nothing written. A promotion is applied on the owner's word alone (ADR-0022 §7 as amended): the checks that passed are its trace. `IndexInconsistent` comes after the decision was kept. |
| `pending_segments` | `async (&self) -> Result<Vec<i64>>` | The IDs of the ended lifecycle segments the job has not marked. |
| `session_work` | `async (&self, id: i64, listed: &[i64]) -> Result<Vec<SegmentWork>>` | What the segments of `listed` that belong to the session of segment `id` ask of the job, in ID order: the Homes each touched, whether one of its memories still waits for a vector, how it ended without a summary. The session's events are read once for all of them; `listed` is the caller's reading of `pending_segments`. `NotFound` when no segment has the ID `id`. |
| `nightly_signals` | `async (&self, homes: &[i64]) -> Result<Vec<HomeSignal>>` | What a run orders its Homes by (#1366), one entry per Home: when a session start was last served one of its memories, and whether it holds a how-to note that no unit has read yet. |
| `nightly_backlog` | `async (&self) -> Result<Vec<i64>>` | The Homes whose latest kept unit was full or failed. |
| `keep_nightly_run` | `async (&self, run: &NightlyRun) -> Result<()>` | Keep `run` as the job's last run, in place of the one before. |
| `nightly_names` | `async (&self, units: &[RunUnit]) -> Result<RunNames>` | The names a report gives what `units` point at: each Home's scope path and the session of each segment without a summary. |
| `record_denylist_state` | `async (&self, record: &DenylistAtStart) -> Result<()>` | Keep what became of the author denylist at a server's start, in place of the start before (#1356): counts and a time, never a name. |
| `read_denylist_state` | `(db: &Path) -> Result<Option<DenylistAtStart>>` (free function) | That record, `None` before a first one, through one read-only SQLite connection, as `read_last_nightly`. |
| `read_last_nightly` | `(db: &Path) -> Result<Option<RunReport>>` (free function) | The last run with its units and the names of their Homes and segments, `None` before a first run, through one read-only SQLite connection: builds no engine, takes no lock, never migrates. |
| `read_nightly_runs` | `(db: &Path) -> Result<Vec<RunLine>>` (free function) | Every kept run, newest first, with its units, failed units, held proposals and observations (#1365), read as `read_last_nightly` reads. The last run is listed also while it holds no unit; an older run with no unit left no trace. |
| `read_nightly_run` | `(db: &Path, run: &str) -> Result<Option<KeptRun>>` (free function) | The kept run of that key with its units and their names, from one read transaction; its own record (trigger, end, waiting count) is there for the last run only. `None` when no such run is kept. |
| `read_nightly_proposal` | `(db: &Path, unit: i64, position: usize) -> Result<Option<Proposal>>` (free function) | The proposal at `position` (from 0) in the `held` of the kept unit, with the memories it names as the store holds them now: text, kind, Home and whether it is still active; an erased memory is named and not found. `None` when the unit is not kept or holds nothing there. |
| `read_nightly_next` | `(db: &Path) -> Result<Waiting>` (free function) | What waits for the owner over every kept run (#1429): the next ten promotions with their memories, those a session start was served last first, then the most important; how many promotions wait; and the address of each identical copy to retire. Left out: what is decided, and what `apply` would refuse for the state of the store. A text that today's redaction would change is not: only the engine holds the denylist. |

### Pruning

| Method   | Signature                                              | Description                                                               |
| -------- | ------------------------------------------------------ | ------------------------------------------------------------------------- |
| `prune` | `async (&self, policy: &PrunePolicy) -> Result<PruneStats>` | Soft-delete facts with computed importance below `policy.min_importance` (the decay prune; the CLI's `prune`). |

### Retraction and erasure

The model's `forget` tool and the maintenance commands `unforget` and `erase` (#1023, ADR-0020 §8).

| Method | Signature | Description |
| ------ | --------- | ----------- |
| `forget_fact` | `async (&self, id: i64, homes: &[String], reason: &str, record_at: &str, record: &NewEvent) -> Result<(ForgetOutcome, i64)>` | Retract a fact filed at one of `homes` (exact scope paths), and its active identical copies there, behind tombstones, with the call record in the same transaction. Answers `Forgotten`, `AlreadyForgotten` or `NotFound` and the record's id. |
| `unforget_fact` | `async (&self, id: i64) -> Result<UnforgetOutcome>` | Reverse the forget that retracted `id`, restoring every fact it took to its prior state. |
| `erase` | `async (&self, target: &EraseTarget) -> Result<EraseReport>` | Hard-delete facts (`Fact`, or `Facts` for several in one transaction and one purge, #1204; `FactsWithReceipts` also frees each import to be sent again, #1188), what a machine wrote, with what was derived from it, or one kept prompt (`Prompt`, by its event's row, #1339: its row, index entry and vector go, its text stays blocked for good and stays in its event); purge the files after the commit. |
| `erase_dry_run` | `async (&self, target: &EraseTarget) -> Result<EraseReport>` | What `erase` would delete, rolled back: nothing kept, no purge (#1204). |

A tombstone blocks its content from every gated insert: `insert_or_reinforce` (`BootstrapReport::facts_blocked`),
`add_facts_batch` (refused whole, `Conflict(Forgotten)`), `add_facts_batch_partial` (that entry only), conflict
resolution, promotion (`promote_atomic` refuses; `apply_cycle_report` skips and counts `ApplyResult::blocked`) and
activity promotion. Only `add_fact`, `add_fact_precomputed` and `add_fact_deferred`, the single explicit assertion, are
never blocked.

`PrunePolicy` fields:

- `half_life_days: f64` -- base Ebbinghaus half-life (default: 69.0).
- `half_life_overrides: HashMap<FactType, f64>` -- per-type overrides.
- `decay_exempt_types: HashSet<FactType>` -- fact types exempt from decay-driven pruning altogether (default: `{Semantic, Procedural}`); an explicit `half_life_overrides` entry wins and re-enables decay.
- `min_importance: f64` -- expiration threshold (default: 0.1).
- `recency_weight`, `frequency_weight`, `graph_degree_weight`, `base_importance_weight` -- signal weights (default: 0.3, 0.2, 0.3, 0.2).

### Lane correction

A captured event keeps the lane its client declared; the maintenance command `relane` corrects it with an appended `relane` record, and a reader folds the records (ADR-0021 §12, #1215). `Lane` (`types::Lane`) is `Slug(String)` or `Provisional(String)`; `Relaned` is `Appended { record: i64, events: usize }` or `Unchanged { events: usize }`.

| Method | Signature | Description |
| ------ | --------- | ----------- |
| `relane` | `async (&self, machine: &str, event_ids: &[String], lane: Option<&str>, reason: &str, actor: &str) -> Result<Relaned>` | Correct the lane of the captures `event_ids` of `machine` (`None` clears it) by appending one `relane` maintenance record (ADR-0021 §12, #1215); `Unchanged` and nothing written when every capture already has that lane. All or none: each ID must be the delivery ID of one surviving capture, or `NotFound` and nothing is written. The caller holds the store lock. The reason is redacted and counted, an actor redaction would change is refused, errors never echo a value (`Conflict(PolicyParameter)`). |
| `effective_lane` | `async (&self, event_row_id: i64) -> Result<Option<Lane>>` | The lane of an event now: its captured lane folded, in log order, with the `relane` records of its machine; for an MCP call record, the request's own lane, else that of the first linked tool capture. `NotFound` for a missing row; `Internal` for a malformed or unsupported `relane` record of the machine. |

### Lifecycle events

The server's `POST /lifecycle/events` route applies one neutral record per harness event (#1025, ADR-0020 §3, §5, §6;
[MCP server](mcp-server.md#lifecycle-events)). The record types are in `types::lifecycle` (namespaced, never flat).

| Method | Signature | Description |
| ------ | --------- | ----------- |
| `record_lifecycle_event` | `async (&self, delivery: &Delivery, body: Result<NeutralRecord, BodyFault>, denylist: &[String]) -> Result<Recorded>` | Apply one delivery under the capture contract, its content redacted with the built-in rules, the engine's list and `denylist`, which adds to it (never an identifier, #1121), in one transaction with its `(machine, event ID)` receipt. A held key answers `Duplicate` or `Collision` and writes nothing; an unparseable body (`BodyFault::Parse`) is held as metadata only (`Quarantined`); an unmappable one, a refused identifier or a record off the engine's invariants is `Refused` and leaves no key; a record the capture contract does not keep (ADR-0020 §6, a task notification) is `Skipped` with its reason, leaves no key, and the store raises that reason's skip total (#1171); otherwise the event, its activity, the memory a main final message or compaction summary becomes (queued for its vector) and its segment step commit together (`Stored`). `ReadOnly` on a read-only engine; `Storage(Unavailable)` when the store cannot take the write now. |
| `end_idle_segments` | `async (&self, now: Timestamp) -> Result<usize>` | End every open segment whose session the server has heard nothing of for 30 minutes before `now`; returns how many ended. |
| `injection_standing` | `async (&self, machine: &str, event_id: &str, facts: &[i64]) -> Result<InjectionStanding>` | From one snapshot, whether a session start already has its recall-log row (`held`) and how many of the `facts` about to be served no longer hold (`stale`): what a start checks just before it answers (#1228). |
| `sync_memory_folder` | `async (&self, folder: MemoryFolder, denylist: &[String]) -> Result<FolderApplied>` | Bring the store in step with a project's memory folder on one machine, in one transaction (#1432, [MCP server](mcp-server.md#memory-files)): a changed file's memory takes the place of its earlier one, the memory of a file that is gone expires, a file that cannot be stored is refused and its earlier memory stays. A folder that changed its project leaves nothing behind in the earlier one. One read before the last sending applied for it changes nothing (`stale`). `IndexInconsistent` comes after the commit, when the in-memory graph could not follow. |
| `read_memory_folders` | `(db: &Path) -> Result<BTreeMap<String, MachineFolders>>` (free function) | What the store knows of each machine's memory folders, read as `read_quarantined` reads; `erase --machine` drops the machine's entry. |
| `read_quarantined` | `(db: &Path) -> Result<u64>` (free function) | The quarantine records held, through one read-only SQLite connection: builds no engine, takes no lock, never migrates. |
| `read_capture_skips` | `(db: &Path) -> Result<BTreeMap<String, u64>>` (free function) | The capture skips held, by reason (#1171), read the same way: store-wide, and it survives `erase --machine`; it counts skipped deliveries. |

`types::lifecycle` holds `NeutralRecord`, `Content`, `Actor`, `Kind`, `Delivery`, `Recorded`, `BodyFault`, `TASK_NOTIFICATION` (the capture contract's one skip reason, #1171), the order key
`OrderKey` and section 5's rule as a pure function, `step`; `LIFECYCLE_BODY_BYTES` (16 MiB) is the one size bound a
captured record meets. The port is the bounded trait `me_storage::Lifecycle`; Postgres does not implement it.

### Backfill import

The server's `POST /backfill/uploads` route (#1026, [MCP server](mcp-server.md#backfill-uploads)) reads one uploaded
file into neutral items and hands them to the engine one at a time, as one import (`engine::backfill`).

| Method | Signature | Description |
| ------ | --------- | ----------- |
| `import_backfill` | `async (&self, upload: &Upload, items: Vec<ImportItem>, denylist: &[String], mode: BatchMode) -> Result<Imported>` | Redact every item with every rule, the engine's list and `denylist`, which adds to it (never an identifier), refuse and skip what is off the lifecycle core's invariants, sort the rest by order key, and apply them in one store transaction through `Lifecycle::record_deliveries`: an event under the capture contract (labelled `backfill`, its memory dated by its event), a memory as one vectorless fact recorded by one event. `BatchMode::DryRun` rolls back; `BatchMode::Write { preview }` commits only when no item collided and the preview, a digest of every effect, of the whole body (`Upload::body_sha256`, `Upload::census`) and of the store's outcomes, is `preview`. Nothing is embedded; the scope cache, the drain's wake and the redaction totals move only after a commit. `ReadOnly` on a read-only engine; `Storage(Unavailable)` when the store cannot take the write now. An `Upload` with `copy` set is a plugin store's (#1117): its events are labelled with its kind, yield to live capture from 60 s before a session's first live event, and are `ImportOutcome::Superseded` where another import holds their actor and kind in the session. |
| `import_backfill_from` | `async <S, E>(&self, upload: &Upload, source: S, denylist: &[String], mode: BatchMode) -> Result<std::result::Result<(Imported, Vec<BackfillEventSample>), E>> where S: FnOnce(&mut dyn FnMut(ImportItem)) -> std::result::Result<Value, E> + Send + 'static, E: Send + 'static,` | `import_backfill` of items made one at a time (#1189): `source` runs on a blocking thread, and each item it hands over is redacted, cut and bounded before the next is made, so what is held is what the store would write. It answers the upload's census; `Upload::census` is not read. The event sample is made on a dry run and is empty on a write. The inner error is the source's own: nothing was applied, and it comes before any error of the engine. |
| `preview_backfill_with_event_sample` | `async (&self, upload: &Upload, items: Vec<ImportItem>, denylist: &[String]) -> Result<(Imported, Vec<BackfillEventSample>)>` | The same dry run as `import_backfill` with `BatchMode::DryRun`, plus the event sample a reviewer asks for (#1170): up to four prompts and four tool calls, each with its 1-based line and the stored text after redaction, cut to 512 bytes and settled again after the cut (an entry that does not settle is omitted; a further-redacted excerpt of the stored value, never a reconstruction). Eligible are the store's `Stored` captures of a prompt or a tool call, a sensitive-path stub excluded; the ranking is the SHA-256 of the stable event ID with the order key breaking a tie, the four lowest-ranked of each kind returned in order-key order. A collision anywhere samples nothing, and the field is absent from an ordinary dry run. The sample enters no key, digest, store call or row: the returned `Imported` and its `preview` are the ordinary dry run's. |

| Item | Signature | Description |
| ---- | --------- | ----------- |
| `BackfillEventSample` | `Prompt { line: usize, text: String }`, `ToolUse { line: usize, input: Option<String>, result: Option<String> }` | One sampled event text of an opted-in backfill dry run (#1170): its 1-based line and the stored text, redacted and bounded; its `Debug` carries the line alone, so a sample cannot leak into a log. |

`types::lifecycle` holds the import's types: `Upload` with `Upload::copy` (a plugin store's copy, labelled with its
kind, #1117), `ImportItem` (`Event(ImportEvent)` or `Memory(ImportMemory)`), `MemoryItem`, `BatchMode`, `Imported`
with the reader's counts (`Imported::census`), each item's `ImportOutcome` (including `ImportOutcome::Superseded`) and
its `Imported::held_by` (per session, the other origins holding it), each memory's `FactPreview` with
`FactPreview::importance`, and the dry run's `BackfillEventSample` (`Prompt { line, text }`,
`ToolUse { line, input, result }`, no content-bearing `Debug`, #1170); and the store's batch, `Keyed`, `MemoryWrite`,
`Batch` with `Batch::held_by` and `preview_digest`, which the store computes and the engine relies on. `json_digest` is
the SHA-256 and the length of a value's JSON, hashed as it is written (#1189). `BACKFILL_BODY_BYTES` (256 MiB) is the
limit of a file, and `BACKFILL_TRANSCRIPT_BYTES` (512 MiB) that of a transcript (#1190), for the route and the bootstrap
alike. The readers both use are in `memory_engine::bootstrap` (#1172): `transcript::read` and `transcript::read_each` for a
session log, `read_memory_file` for a memory file, each a `Mapped`; `collect_files` lists the files of a folder in path order, those of
subagents left out. What they are made of is public for the server's other
readers: `Raw`, `Keyer`, `each_json_object`, `is_event_id`, `tool_content`, `result_text`, `each_json_line`,
`read_json_lines`, `memory_item`, `parse_timestamp` and `records_an_interrupt`.

### Conflict Resolution

| Method             | Signature                                                                                               | Description                                                                                                                                |
| ------------------ | ------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `resolve_conflict` | `async (&self, arbiter: &dyn ConflictArbiter, old_id: i64, new_fact: &NewFact) -> Result<ConflictResolution>` | Delegate conflict decision to the arbiter. On `Update`, expires old fact and creates a `superseded_by` edge. Runs in a single transaction. |

### Graph

| Method               | Signature                                                         | Description                                                                                                                                                                                                           |
| -------------------- | ----------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `graph_degree`       | `(&self, fact_id: i64) -> usize`                                  | In + out edge count for a fact.                                                                                                                                                                                       |
| `graph_neighbors`    | `(&self, fact_id: i64) -> Vec<i64>`                               | Outgoing neighbor fact IDs.                                                                                                                                                                                           |
| `graph_component`    | `(&self, fact_id: i64) -> Vec<i64>`                               | All fact IDs in the connected component containing `fact_id`.                                                                                                                                                         |
| `graph_stats`        | `(&self) -> (usize, usize)`                                       | `(node_count, edge_count)`.                                                                                                                                                                                           |
| `graph_has_node`     | `(&self, fact_id: i64) -> bool`                                   | Whether a node exists in the graph.                                                                                                                                                                                   |
| `link_session_facts` | `async (&self, session_id: &str, scope: Option<&str>) -> Result<usize>` | Create bidirectional `co_session` edges between all active facts sharing a session. When `scope` is `Some`, only facts within that scope subtree are considered. Idempotent. Returns the number of new edges created. |

### Pinning

| Method       | Signature                        | Description                                                        |
| ------------ | -------------------------------- | ------------------------------------------------------------------ |
| `pin_fact`   | `async (&self, id: i64) -> Result<()>` | Pin a fact (exempt it from pruning). Bypasses pruning and dedup.   |
| `unpin_fact` | `async (&self, id: i64) -> Result<()>` | Unpin a fact (allow pruning).                                      |

### Inspection

| Method          | Signature                                              | Description                                                                                                   |
| --------------- | ------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------- |
| `statistics`    | `async (&self) -> Result<EngineStatistics>`                  | Aggregate counts of facts, edges, summaries, scopes, events, and storage metrics.                             |
| `explain_fact`  | `async (&self, id: i64) -> Result<FactExplanation>`          | Why a fact is in its current state: provenance (with source event when available), graph context, scope path. |
| `fact_history`  | `async (&self, id: i64) -> Result<FactHistory>`              | Bi-temporal timeline of a fact's lifecycle from its temporal stamps.                                          |
| `replay_events` | `async (&self, filter: &ReplayFilter) -> Result<Vec<Event>>` | Replay a filtered segment of the event log. Supports ID range, time window, session, and upcast.              |
| `dump_state`    | `async (&self, format: &DumpFormat) -> Result<()>`           | Export full engine state to JSON or SQLite backup.                                                            |

### Scheduling

| Method          | Signature                                                               | Description                                                                                                                                                                                                                                                                                                                       |
| --------------- | ----------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `list_due`      | `async (&self, now: Timestamp, scope: Option<&str>) -> Result<Vec<Fact>>` | List the active reminders that are due: `t_valid <= now`, and `t_valid` was still ahead when the fact was recorded (`t_valid > t_created`), so a captured or imported memory, whose date is never ahead of its recording, is none (#1359). Those never surfaced come first, the oldest first; then the others, the latest first. Stamps `surfaced_at` on first return so callers can distinguish newly-due from previously-surfaced facts — the old heuristic (`access_count > 0 && last_accessed > t_valid`) was unreliable for bootstrap/past-dated facts. `None` scope = root only. |
| `next_due_time` | `async (&self, scope: Option<&str>) -> Result<Option<Timestamp>>`         | Scheduling hint: earliest future `t_valid` among the active reminders, the facts `list_due` will return. `None` scope = root only.                                                                                                                                                                                                                                    |

### Resume

| Method           | Signature                                                 | Description                                                                                                     |
| ---------------- | --------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| `resume_context` | `async (&self, config: &ResumeConfig) -> Result<ResumeContext>` | 4-tier fact retrieval for session bootstrapping. Returns `NotFound` if the requested scope path does not exist. |

`ResumeConfig` fields:

- `scope_path: Option<String>` -- scope to resume from (ancestors are included).
- `now: Option<Timestamp>` -- evaluation instant for due facts. `None` (the default) defers to `resume_context`, which resolves `Timestamp::now()` once at call time; `Some(_)` pins a specific instant.
- `pinned_cap: usize` -- max pinned facts (default: 50).
- `high_importance_cap: usize` -- max high-importance facts (default: 20).
- `high_importance_min: f64` -- minimum `importance_score` for tier 2 (default: 0.7).
- `due_cap: usize` -- max due facts (default: 10).
- `recent_cap: usize` -- max recent facts (default: 10).

`ResumeContext` fields (4 tiers, mutually exclusive):

- `pinned: Vec<Fact>` -- tier 1: facts never pruned, cross-scope, sorted by `importance_score` descending.
- `high_importance: Vec<Fact>` -- tier 2: top facts by materialized `importance_score`.
- `due: Vec<Fact>` -- tier 3: the reminders `list_due` lists, those never surfaced first.
- `recent: Vec<Fact>` -- tier 4: most recent facts from scope ancestors.

### Bootstrap

| Method | Signature | Description |
| ------ | --------- | ----------- |
| `bootstrap_directory` | `async (&self, dir: &Path, config: &BootstrapConfig) -> Result<BootstrapReport>` | Import every Claude Code session log (`*.jsonl`) under a directory, `subagents/` folders left out, each through the reader and the import of the backfill route (#1172). |
| `bootstrap_memory_directory` | `async (&self, dir: &Path, config: &BootstrapConfig) -> Result<BootstrapReport>` | The same for native memory files (`*.md`), one memory per file, but for each index and activity log. |

Both redact first and store each file in a transaction of its own; the memories are queued for their vectors. A second run
stores only what is new. See [Importing your session logs](../usage/bootstrapping-sessions.md).

`BootstrapConfig` fields:

- `scope: Option<String>` -- the scope path every memory is filed under. `None` = the root.
- `denylist: Vec<String>` -- the author's literals, added to the engine's own list and to the built-in rules, which always run.
- `reprocess: bool` -- import the transcripts that a release before 0.2.0-rc.18 bootstrapped too.
- `dry_run: bool` -- report, and store nothing.

`BootstrapReport` holds one `FileReport` per file: its path as redacted, its `FileOutcome` (`Imported`, `OlderImport` or
`Refused` with the reason), the reader's census, the events stored, known and refused, the secrets redacted, the memories
as `FactPreview`s and, on a dry run, the event sample. `BootstrapReport::totals` sums them as `BootstrapTotals`.

### Config

| Method       | Signature                                       | Description                    |
| ------------ | ----------------------------------------------- | ------------------------------ |
| `get_config` | `async (&self, key: &str) -> Result<Option<String>>`  | Read a config value by key.    |
| `set_config` | `async (&self, key: &str, value: &str) -> Result<()>` | Write a config value (upsert). |

## Re-exported Types

The crate root (`lib.rs`) re-exports these items for convenience:

- **Engine**: `MemoryEngine`, `EngineConfig`
- **Error**: `MemoryError`, `Result`, and the typed causes `ArchiveError`, `ConflictError`, `CycleError`, `MigrationError`, `RerankerError`, `StorageError`
- **Traits**: `ConflictArbiter`, `ConflictResolution`, `ConsolidationConfig`, `ConsolidationStats`, `CrudDecision`, `CycleCtx`, `DeltaProposer`, `DreamCtx`, `DreamCycle`, `EmbeddingProvider`, `InsightStream`, `PersistenceClassifier`, `Reranker`, `SummarizableContent`, `SummaryGenerator`
- **Types**: all public types from the `types` module (`Event`, `Fact`, `Edge`, `Summary`, `NewEvent`, `NewFact`, `NewEdge`, `NewSummary`, `EventType`, `FactType`, `ConsolidationLevel`, `ScopeQuery`, `ScopeNode`, `AddFactOptions`)
- **Embedding queue** (#1021): `Backoff`, `Settled`, `read_embed_queue_status`, and the queue types `PendingEmbedding`, `NextEmbedding`, `EmbedQueueStatus`; `EmbedderError` beside `MemoryError`
- **Prompts** (#1339): `prompts::searchable` (the one rule for which prompts are kept: the searchable text of a main-agent prompt from its redacted text, or a `prompts::NotKept` reason), `read_prompt_queue_status`, and the types `PendingPrompt`, `NextPrompt`, `PromptQueueStatus`, `PromptSearch`, `PromptHit`; the port is the bounded trait `me_storage::PromptStore`, which Postgres does not implement
- **Lifecycle** (#1025): `read_quarantined`, `read_capture_skips` (#1171) and `LIFECYCLE_BODY_BYTES`; the record types are `memory_engine::types::lifecycle`
- **Author denylist** (#1356): `DenylistState`, `DenylistAtStart`, `read_denylist_state`; `redact::excerpt_with` is `redact::excerpt` with a list
- **Nightly job** (#1289): `PreparedUnit`, `read_last_nightly` and, for the review commands (#1365), `read_nightly_runs`, `read_nightly_run`, `read_nightly_proposal` and `read_nightly_next` (#1429); the record types are `memory_engine::types::nightly`
- **Backfill** (#1026): `BACKFILL_BODY_BYTES` and `BACKFILL_TRANSCRIPT_BYTES`; the import types are `memory_engine::types::lifecycle`, and
  the readers are in `memory_engine::bootstrap`
- **Bootstrap** (#1172): `BootstrapConfig` and `BootstrapReport`; the types of the report are in `memory_engine::bootstrap`

## Feature Flags

`crates/memory-engine/Cargo.toml`'s `[features]` table lists the flags; no flag gates the runtime, since `tokio` is a non-optional dependency (#702). `MemoryEngine`'s DB-touching methods are `async fn` and must be `.await`ed from inside a tokio runtime (`#[tokio::main]` or `Runtime::block_on`); there is no `AsyncMemoryEngine` wrapper.

## Error Handling

All fallible methods return `Result<T>`, which is `std::result::Result<T, MemoryError>`.

`MemoryError` is `#[non_exhaustive]`: a `match` on it needs a wildcard arm.

`MemoryError` variants:

| Variant                                                                                                                         | Trigger                                                                                            |
| ------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| `NotFound(String)`                                                                                                              | A requested entity (fact, event, scope, snapshot, …) does not exist.                               |
| `Serialization(serde_json::Error)`                                                                                              | JSON (de)serialization of a payload, snapshot or config failed.                                    |
| `EmbeddingDimension { expected: usize, actual: usize }`                                                                         | An embedding's length differs from the engine's configured dimension.                              |
| `EmbeddingModelMismatch { expected: Box<crate::types::EmbeddingFingerprint>, actual: Box<crate::types::EmbeddingFingerprint> }` | The provider's embedding identity differs from the one the store was created with (ADR 0015).      |
| `EmbeddingReopenRequired { new_dim: usize }`                                                                                    | A reconstruction promoted a new embedding dimension; reopen the engine at `new_dim`.               |
| `Conflict(ConflictError)`                                                                                                       | A precondition or input-validation conflict, or content a forget's tombstone blocks (`Forgotten`, #1023); `ConflictError` names the cause. |
| `Migration(MigrationError)`                                                                                                     | A schema migration or compatibility check failed; `MigrationError` names the cause.                |
| `NotImplemented(String)`                                                                                                        | The operation is recognized but not yet implemented.                                               |
| `Pool(String)`                                                                                                                  | The connection pool could not hand out or manage a connection.                                     |
| `UnsupportedEpoch { db_epoch: u16, supported_epoch: u16 }`                                                                      | The database's storage epoch is too old or too new for this build.                                 |
| `SnapshotTooLarge { cap: u64 }`                                                                                                 | A snapshot's decompressed stream exceeded the size cap (possible decompression bomb).              |
| `Internal(String)`                                                                                                              | An engine invariant was violated: a bug or corrupted state.                                        |
| `IndexInconsistent { fact_id: i64, detail: String }`                                                                            | The write committed, but the in-memory vector index is now inconsistent: rebuild it, do not retry. |
| `Io(std::io::Error)`                                                                                                            | A filesystem I/O operation failed.                                                                 |
| `Reranker(RerankerError)`                                                                                                       | The reranking stage failed; `RerankerError` names the cause.                                       |
| `Archive(ArchiveError)`                                                                                                         | A cold-storage archive operation failed; `ArchiveError` names the cause.                           |
| `ReadOnly`                                                                                                                      | A write was attempted on an engine opened read-only.                                               |
| `Lineage(String)`                                                                                                               | A wisdom-fact lineage or provenance record is missing or inconsistent.                             |
| `Cycle(CycleError)`                                                                                                             | A dream-cycle report failed validation or application; `CycleError` names the cause.               |
| `Storage(StorageError)`                                                                                                         | A failure at the storage seam: an opaque backend error, a missing capability, or `Unavailable` (the store cannot take this write now: busy, locked, full, an I/O failure or a file that cannot be opened; the same write can work later). |
| `Embedder(EmbedderError)`                                                                                                       | The embedding provider got no vector. `EmbedderError` says what a retry can do: `Unreachable` (the request never reached the server), `KeyRejected` (401, 403), `InputRejected` (400, 413, 422: this input will not be embedded as sent), `NoAnswer` (a timeout, a reset, a broken body: no answer came back), `Failed` (any other non-2xx answer). |
