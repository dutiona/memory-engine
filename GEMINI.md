# memory-engine — Gemini Instructions

> For Google Gemini CLI.

## What This Is

Embedded Rust library (edition 2024, **Rust 1.89+** — the MSRV; the root `Cargo.toml` records what sets it) providing durable long-term memory for AI agents. Single facade type `MemoryEngine` (async-native; DB methods are `async fn` over an `Arc<dyn StorageBackend>`, so `tokio` is non-optional) with 5 primitives: Ingest, Query, Consolidate, Prune, Resolve. Zero LLM/network dependencies — consumers inject intelligence via traits (`EmbeddingProvider`, `SummaryGenerator`, `ConflictArbiter`, `PersistenceClassifier`, `Reranker`).

Part of a four-layer cognitive architecture (Knowledge → Memory → Wisdom → Intelligence). This crate is the Memory layer. Companion repos: `knowledge-base` (`~/dev/knowledge-base`, Python MCP server, Knowledge layer), `autonomous-agent-project` (`~/dev/autonomous-agent-project`, research, no code).

## Commands

```bash
cargo build                           # debug build (root crate only)
cargo test                            # all tests (root crate only)
cargo test --all-features             # with HNSW + archive + compression + test-util
cargo clippy --all-targets            # lint (pedantic + nursery enabled)
cargo fmt --check                     # format check
cargo bench                           # Criterion benchmarks
cargo doc --no-deps --open            # API reference
```

**Verification gate — YOU are the runner** (#989). ⚠️ **CI is `workflow_dispatch`-only — it does NOT run on push or PR**, so this matrix is the **primary** verification, not a pre-check with CI as a backstop: nothing runs automatically to catch you skipping it. Run it before every commit. `.github/workflows/ci.yml` runs these same commands *when dispatched* (`gh workflow run ci.yml --ref <branch>`). A local pass that diverges — weaker features, narrower scope, or **piped output** — is a **false pass**, and now an *undetected* one. Treat a PR with no CI run as **unverified by machine**:

```bash
cargo build --workspace --locked                                       # Build (default features) on the committed lock — first, before any command could rewrite it
cargo fmt --all --check                                                # Format
cargo clippy --workspace --all-targets --all-features -- -D warnings   # Clippy (deny warnings)
cargo clippy --workspace --all-targets -- -D warnings                  # Clippy at default features: the code built without ann is linted only here (#757)
cargo build --workspace --all-features                                 # Build (all features)
cargo test  --workspace --all-features                                 # Test — --all-features is mandatory, or ann/archive/eval tests never run
cargo test -p memory-engine                                            # Test the facade at default features: the cfg(not(feature)) tests run only here (#898)
cargo check -p memory-engine                                           # Facade-alone, default features — the TRUE archive-OFF gate (#978)
cargo check -p memory-engine --no-default-features --features backend-sqlite  # Facade-alone, no-default
cargo check --locked --all-targets --all-features -p me-backend-postgres -p memory-engine-embed  # Mixed backend packages: one feature set unified across sqlite and postgres (#1224)
export RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links -D rustdoc::private_intra_doc_links"
cargo doc --no-deps -p memory-engine                                   # Docs, default features (core crate; CI runs the workspace with -D warnings)
cargo doc --no-deps -p memory-engine --all-features                    # Docs, all features
cargo deny check                                                       # Supply-chain (advisories/licenses/bans/sources)
uv run --locked sphinx-build -b html -W --keep-going -E docs docs/_build  # Sphinx site: a warning fails it (#1046); local only, no CI job runs Sphinx
sh utils/scripts/check-shared-adrs.sh                                  # ADR-0015 and ADR-0017 match knowledge-base's copies (#948); for a pair of changes, pass the other branch's commit
cargo +nightly fetch --locked --manifest-path fuzz/Cargo.toml          # Fuzz lock (#1093), before the fuzz build: cargo-fuzz has no --locked; re-seed per fuzz/Cargo.toml
cargo +nightly fuzz build                                              # Fuzz gate (#993) — detached fuzz/ consumes the facade API; needs nightly + cargo-fuzz
cargo +nightly fuzz run backfill_upload fuzz/target/corpus/backfill_upload fuzz/seeds/backfill_upload -- -create_missing_dirs=1 -max_total_time=60 -timeout=10 && find fuzz/artifacts -type d -empty -delete   # Bounded fuzz run (#1120): one minute of the backfill upload route from its seeds; corpus under fuzz/target, a build output, and the empty fuzz/artifacts cargo-fuzz creates is removed (#1161)
```

The `fetch --locked` line before it holds the fuzz build to the committed `fuzz/Cargo.lock` (#1093): cargo-fuzz has no `--locked` and `fuzz build` would rewrite a stale lock, so when the line fails, re-seed the lock as `fuzz/Cargo.toml` says. The `fuzz build` line is the **facade-API gate** (#993): `fuzz/` is a detached workspace that no `--workspace` command compiles, yet it consumes the facade public API by path — so a removal or rename can break it silently. It needs nightly + cargo-fuzz (`just fuzz-build` wraps it) and is incremental (a seconds-long no-op when the facade is unchanged). The `fuzz run` line after it is a one-minute bounded run of the backfill upload route and its four readers from the checked-in seeds (#1120), never a fuzzing campaign; it needs the same toolchain.

The workflow also carries an **MSRV** job — `cargo +1.89 build --workspace --tests --examples` (default _and_ all-features); reproduce it locally if you change a dependency or edition-sensitive code.

**Image build**: when a change touches `Containerfile`, `.containerignore` or `Cargo.lock`, build the server image from the committed tree (commit first: `git archive` reads `HEAD`) and run both binaries from it. It is heavy: it compiles the workspace again, in release, inside the container. It is bounded to 16 CPUs and 32 GiB by a CPU quota and a memory limit (`--cpuset-cpus` fails under rootless podman, which is usually delegated only the cpu, memory and pids controllers); it keeps no intermediate layers, and it removes its image:

```bash
git archive --format=tar HEAD | podman build --pull=newer --layers=false --memory=32g \
    --cpu-period=100000 --cpu-quota=1600000 -t memory-engine:verify -
podman run --rm --network=none memory-engine:verify --version            # memory-engine-mcp, the entrypoint
podman run --rm --network=none --entrypoint memory-engine-cli memory-engine:verify --version
podman rmi memory-engine:verify
```

**Dispatching and monitoring CI** (it will not run itself):

```bash
gh workflow run ci.yml --ref <branch>       # dispatch
gh run list --workflow=ci.yml --limit 1     # find the run
gh run watch <run-id>                       # follow it
```

The workspace contains **18 crates** — the Wave 2 (#816) decomposition is done (S1–S5): a strictly acyclic layered DAG, every dependency pointing **downward**, enforced by `cargo`.

```
L0    me-types            data + error vocabulary
L0.5  me-traits           consumer/contract traits (EmbeddingProvider, DreamCtx, CycleCtx, …)
L1    me-storage          persistence PORT: StorageBackend family + MemoryCtx + spawn_join_err
L2    me-index            backend-free MemoryGraph / ScopeTree projections
      me-backend-sqlite / me-backend-postgres
L3    me-ingest  me-query  me-consolidate  me-prune   me-resolve  me-archive  me-cognitive
L4    memory-engine       the facade (MemoryEngine + builder + bootstrap + inspect + re-exports)
```

Plus `me-test-support` (dev-only) and the three facade consumers: `memory-engine-cli`, `memory-engine-mcp`, `memory-engine-embed`.

An L3 primitive depends on the **port**, never a concrete backend — the facade selects it. Changes to `me-types`' error/type vocabulary, `me-traits`' signatures, or the facade's public API can silently break the CLI, MCP, and embed crates if only one crate is checked. **Always use `--workspace`.** Module map: `docs/reference/crate-layout.md`.

**Verification traps** — never pipe a cargo gate through `head`/`tail` (truncation + dropped exit code → false green; `grep` doesn't truncate but also masks the exit code); `clippy --all-features` compiles tests but does not run them; `cargo build` green ≠ tests green for file moves / dark `[[test]]` targets; triage findings against current `main`, not the issue snapshot (a "magic constant" may be an intentional sentinel — `git log -S` first).

Feature flags: `backend-sqlite` (default, in-process SQLite), `backend-postgres` (`PgBackend` skeleton, gated tests), `ann` (HNSW vector search), `archive` (cold storage .pak files), `compress-gzip`, `compress-zstd`, `test-util` (cross-crate test-only hooks). At least one backend feature must be enabled. There is **no** `async` feature — `tokio` is non-optional (#702).

## Project Structure

Virtual workspace (no root package); the **18 crates live flat under `crates/<crate-name>/`** (dir == crate — the #997 flatten). The `memory-engine` facade is at **`crates/memory-engine/src/…`**, not `src/…`. The domains below — once modules of a monolithic core, now spread across the L0–L4 crate DAG (full map: `docs/reference/crate-layout.md`) — each own their concern:

- `engine/` — `MemoryEngine` facade, `EngineConfig`, and bi-temporal conflict resolution (was `engine.rs` + `conflict/`). Async-native; DB methods `.await` an `Arc<dyn StorageBackend>`.
- `types/` — Core data types: `Event`, `Fact`, `Edge`, `Summary`, `ScopeNode`, enums, option structs (split into submodules).
- `traits.rs` — Consumer-implemented traits. Engine has zero network/LLM deps.
- `error.rs` — `MemoryError` enum with `thiserror`. `Result<T>` alias.
- `store/` — Original SQLite stores: schema + migrations, `EventStore`, `FactStore`, `EdgeStore`, `SummaryStore`, `ScopeStore`.
- `storage/` — #628 pluggable `StorageBackend` trait family: `sqlite/` (live) + `postgres/` (skeleton, `backend-postgres`).
- `search/` — Hybrid retrieval: FTS5 (BM25) + vector (cosine/HNSW) + RRF merge (k=60). `MemoryQuery` fluent builder.
- `graph/` — `MemoryGraph` (petgraph `DiGraph`), loaded from SQLite on startup.
- `consolidation/` — 3-pass pipeline: local dedup → cluster fusion → global integration.
- `forgetting/` — Ebbinghaus decay + multi-signal importance scoring.
- `pool/` — `ConnectionPool`: N readers + 1 writer.
- `scope/` — `ScopeTree` hierarchical cache. Paths like `"user:michael/project:demo"`.
- `resume/` — 4-tier cognitive boot: pinned → high_importance → due → recent.
- `bootstrap/` — Parse Claude Code JSONL session logs into historical facts.
- `inspect/` — Debugging APIs: `explain_fact`, `fact_history`, `replay_events`, `dump_state`, `statistics`.

Sibling crates (flat under `crates/`): `crates/memory-engine-embed/` (HTTP embedding + `HttpDeltaProposer`), `crates/memory-engine-cli/`, `crates/memory-engine-mcp/` (MCP server: `recall`, `remember`, `forget`, `set_level`, ADR-0020 §8; session events on `POST /lifecycle/events`; backfill uploads on `POST /backfill/uploads`; the `memory-engine-plugin-export` binary (plugin-store exports for that route)). Workspace integration tests in `tests/`, benchmarks in `benches/`, examples in `examples/`, fuzz targets in `fuzz/` (detached, nightly), third-party crates carried with a fix in `vendor/` (path dependencies, not workspace members). The Claude Code plugin is `plugins/memory-engine/` (POSIX `sh`, listed by `.claude-plugin/marketplace.json`; its gate is in AGENTS.md).

## Conventions

- **No unsafe code** — `unsafe_code = "forbid"` in Cargo.toml lints
- **Error handling** — `thiserror` derivation, `Result<T, MemoryError>` everywhere
- **Soft deletion** — facts are expired (`t_expired` set), never hard-deleted, except `memory-engine-cli erase` (#1023), the one hard delete, and archival into a `.pak`
- **Event-sourced** — append-only event log is source of truth; facts are consumer-derived
- **Trait boundary** — no LLM/network deps in core; all intelligence via consumer traits
- **Commits** — Conventional Commits (`feat:`, `fix:`, `refactor:`), imperative mood, atomic changes
- **Testing** — TDD approach; integration tests use in-memory SQLite via `MemoryEngine::builder(embed_dim).build()`

## Deep-Dive Docs

Read only when working on the relevant area:

| Topic                                             | File                                     |
| ------------------------------------------------- | ---------------------------------------- |
| Module map                                        | `docs/reference/crate-layout.md`         |
| Architecture + threading                          | `docs/design/architecture-overview.md`   |
| Design rationale + trade-offs                     | `docs/design/design-choices.md`          |
| Research basis (15 papers)                        | `docs/design/research-basis.md`          |
| ADRs                                              | `docs/design/adr/`                       |
| Phase history (frozen; live status → Projects #6) | `docs/ROADMAP.md`                        |
| Phase 5 design (cognitive)                        | `docs/advanced/dream-cycle.md`           |
| Bi-temporal semantics                             | `docs/advanced/bi-temporal-semantics.md` |
| Consolidation pipeline                            | `docs/advanced/consolidation.md`         |
| Hybrid search tuning                              | `docs/advanced/hybrid-search.md`         |

<!-- pm-contract:start -->

## Issue Labeling Convention

This repository is managed with a label-routed GitHub Projects-v2 system. Every issue you open or triage MUST follow this contract. The canonical label lists live in `utils/scripts/github-pm/manifests/labels.core.json` (cross-repo) and `utils/scripts/github-pm/manifests/labels.area.memory-engine.json` (per-repo); the operator guide is `docs/reference/project-management.md`.

### Title format

Use Conventional-Commits grammar: `type(area): description` (e.g. `refactor(retrieval): consolidate RRF merge ordering`). The `area` in the title MUST match the `area:*` label. The `type` maps to the `type:*` label by stem — most are 1:1 (`refactor`→`type:refactor`, `docs`→`type:docs`), with the conventional aliases `fix`→`type:bug`, `feat`→`type:feature`, `perf`→`type:refactor`.

### Hard rule

Every issue MUST carry **exactly one** `type:*` label and **exactly one** `area:*` label. Epics (`type:epic`) MAY omit `area:*` when they span multiple areas. `type:*` labels are **mutually exclusive** — never apply two. `severity:*`, `status:*`, `priority:*`, and `super-qa*` labels are **additive** — apply as many as apply.

### `type:*` — pick exactly one (mutually exclusive)

| Label              | Meaning                                      |
| ------------------ | -------------------------------------------- |
| `type:bug`         | Something broken                             |
| `type:feature`     | New capability                               |
| `type:enhancement` | Improve existing functionality               |
| `type:refactor`    | Restructure, no behavior change (incl. perf) |
| `type:test`        | Test coverage or infrastructure              |
| `type:chore`       | Deps, config, cleanup                        |
| `type:docs`        | Documentation only                           |
| `type:plan`        | Implementation plan (links to PR)            |
| `type:epic`        | Umbrella tracking issue with sub-issues      |
| `type:research`    | Investigation, design-spec, spike, PoC       |
| `type:security`    | Security finding or hardening                |

### `area:*` — pick exactly one (epics may omit)

| Label                | Meaning                                                    |
| -------------------- | ---------------------------------------------------------- |
| `area:core`          | Engine facade, config, and cross-cutting core types        |
| `area:storage`       | Persistence, SQLite store, snapshots, cold storage         |
| `area:retrieval`     | Hybrid search: FTS5 + vector + graph, RRF merge            |
| `area:consolidation` | Consolidation pipeline: dedup, cluster, global passes      |
| `area:forgetting`    | Ebbinghaus decay and multi-signal importance               |
| `area:temporal`      | Bi-temporal semantics, conflict resolution, prediction     |
| `area:cognitive`     | Phase 5 cognitive pipelines: DreamCycle, provenance        |
| `area:knowledge`     | Knowledge-layer integration (knowledge-base)               |
| `area:cli`           | CLI inspector binary (memory-engine-cli)                   |
| `area:mcp`           | MCP server binary (memory-engine-mcp)                      |
| `area:docs`          | Documentation and narrative docs                           |
| `area:build`         | Build system, CI, tooling, dependencies                    |
| `area:qa`            | Quality assurance, testing infrastructure, super-qa sweeps |
| `area:plugin`        | Claude Code plugin (hooks, helper, skills)                 |
| `area:viz`           | Phase-7 web UI / visualization (#13)                       |

### Additive labels (apply zero or more)

- `severity:*` — `critical`, `high`, `medium`, `low`, `info` (super-qa severity).
- `status:*` — `blocked` (upstream/external dependency), `parked` (no immediate timeline), `needs-design` (design before implementation).
- `priority:*` — `critical`, `high` (convenience labels; the full P0–P4 scale lives in the Projects `Priority` field).
- `super-qa*` — `super-qa` (finding from a `/super-qa` audit), `super-qa:auto-fix`, `super-qa:debated`, `super-qa:security-fallback`.

### Linking sub-issues to an epic

Epics own sub-issues via GitHub's native sub-issue relationship. Use the `addSubIssue` GraphQL mutation with `replaceParent: true` so re-parenting is idempotent (a sub-issue can be moved under a new epic without first detaching it). Resolve the node IDs from owner `dutiona`, repo `memory-engine`:

```graphql
mutation {
  addSubIssue(
    input: {
      issueId: "<EPIC_NODE_ID>"
      subIssueId: "<CHILD_NODE_ID>"
      replaceParent: true
    }
  ) {
    issue {
      number
    }
    subIssue {
      number
    }
  }
}
```

Resolve a node ID with: `gh api graphql -f query='query{repository(owner:"dutiona",name:"memory-engine"){issue(number:<N>){id}}}'`.

### Collateral issues

If you discover a problem unrelated to the issue you are working on (a side finding, an incidental bug, a follow-up), do NOT fold it into the current issue or PR. File a **separate** issue, give it its own `type:*` + `area:*` labels per this contract, and link it to the relevant epic (via `addSubIssue` if it belongs under one). Keep one logical concern per issue.

### Project boards

- **Memory Engine — Main** (`users/dutiona/projects/4`): every issue and PR.
- **Bug & Security Triage** (`users/dutiona/projects/5`): issues labeled `type:bug` or `type:security`.
- **Roadmap** (`users/dutiona/projects/6`): curated — items are added by maintainers, not automatically.

The first two are filled by the boards' own auto-add workflows, in each project's settings; no job of this repository does it. Getting `type:*` right is what places an issue on the correct board.

<!-- pm-contract:end -->
