# memory-engine

Embedded Rust library providing durable long-term memory for autonomous AI agents. Runs in-process (no external database servers), exposes a single facade type `MemoryEngine`, and has zero LLM/network dependencies — all intelligence is injected by the consumer via traits.

## Why

Part of a **four-layer cognitive architecture** (Knowledge → Memory → Wisdom → Intelligence). This crate materializes the **Memory** layer: internalized facts that decay via Ebbinghaus curves, consolidate into patterns, and (Phase 5) promote to Wisdom. It does not own knowledge (that's `knowledge-base`) or intelligence (that's the model).

Companion repos:

- **knowledge-base** (`~/dev/knowledge-base`): Python MCP server, Knowledge layer. Phases 0–2.5 ✅ → Phase 3 (integration: ME hooks, wisdom pipeline).
- **autonomous-agent-project** (`~/dev/autonomous-agent-project`): Research repo, no code. Holds the four-layer thesis.

## Commands

```bash
cargo build                           # debug build (facade crate only)
cargo build -p me-types               # L0 data + error vocabulary (Wave 2 #816)
cargo build -p me-traits              # L0.5 consumer/contract traits
cargo build -p me-storage             # L1 persistence port + MemoryCtx + UpcasterRegistry
cargo build -p me-index               # L2 backend-free MemoryGraph + ScopeTree projections
cargo build -p me-backend-sqlite      # L2 SqliteBackend: store + pool + search + snapshot I/O
cargo build -p me-backend-postgres    # L2 PgBackend skeleton (#633), optional behind backend-postgres
cargo build -p memory-engine-cli      # CLI inspector binary
cargo build -p memory-engine-mcp      # MCP server binary
cargo build -p memory-engine-embed    # HTTP embedding provider crate
cargo test                            # all tests (root crate only)
cargo test -p memory-engine-cli       # CLI integration tests
cargo test -p memory-engine-mcp       # MCP server tests
cargo test -p memory-engine-embed     # embed crate tests
cargo test --all-features             # with HNSW + archive + compression + test-util
cargo clippy --all-targets            # lint (pedantic + nursery)
cargo fmt --check                     # format check
cargo bench                           # Criterion benchmarks
cargo doc --no-deps --open            # API reference
uv run --locked sphinx-build -b html -W --keep-going -E docs docs/_build  # narrative docs (Python 3.12+)
just --list                           # dev task runner (install: cargo install just) — linkmap / symbols / fuzz-build
sh plugins/memory-engine/tests/run.sh # the Claude Code plugin's shell suite (its full gate: AGENTS.md, plugins/memory-engine/README.md)
```

Feature flags: `backend-sqlite` (default; the in-process SQLite backend — a #633 marker today, since `rusqlite` is still unconditional), `backend-postgres` (the #633 `PgBackend`: `deadpool-postgres` pool + fresh v14 migration chain + `SchemaManager`), `ann` (HNSW vector search), `archive` (cold storage .pak files), `compress-gzip`, `compress-zstd`, `test-util` (cross-crate test-only port hooks). At least one backend feature must be enabled (a `compile_error!` in `lib.rs` enforces it). `tokio` is a **non-optional** dependency — the engine is async-native, so there is no `async` feature to toggle (#702). The `backend-postgres` live tests are `#[ignore]`-by-default (they need a Docker/Postgres testcontainer) and also require `test-util` (they drive the `raw_exec` failure-injection seam, which is `test-util`-gated since #816): `cargo test -p me-backend-postgres --features test-util -- --ignored` (the suite is `me-backend-postgres`'s own unit tests, so `-p memory-engine` never compiles it).

**Verification gate — YOU are the runner** (#989). ⚠️ **CI is `workflow_dispatch`-only — it does NOT run on push or PR.** So this matrix is not a redundant pre-check with CI as the backstop; **it is the primary verification, and nothing runs automatically to catch you skipping it.** Run it before every commit, especially when touching `error.rs`, `types/`, `traits.rs`, `lib.rs`, or any public API. `.github/workflows/ci.yml` runs these same commands *when dispatched* — a local pass that diverges (weaker features, narrower scope, piped output) is a **false pass**, and now an *undetected* one:

```bash
cargo build --workspace --locked                                       # Build (default features) on the committed lock — first, before any command could rewrite it
cargo fmt --all --check                                                # Format
cargo clippy --workspace --all-targets --all-features -- -D warnings   # Clippy (deny warnings)
cargo clippy --workspace --all-targets -- -D warnings                  # Clippy at default features: the code built without ann is linted only here (#757)
cargo build --workspace --all-features                                 # Build (all features)
cargo test  --workspace --all-features                                 # Test — NB: --all-features, or ann/archive/eval tests never run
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

The `fetch --locked` line before it holds the fuzz build to the committed `fuzz/Cargo.lock` (#1093): cargo-fuzz has no `--locked` and `fuzz build` would rewrite a stale lock, so when the line fails, re-seed the lock as `fuzz/Cargo.toml` says. The `fuzz build` line is the **facade-API gate** (#993): the `fuzz/` crate is a *deliberately detached* workspace (empty `[workspace]`, nightly + libFuzzer), so **no `--workspace` command compiles it** — yet it consumes `memory-engine` / `-embed` / `-mcp` public API by path. A facade removal or rename can therefore break a real in-repo consumer with nothing else noticing. It needs `nightly` + `cargo-fuzz` (`rustup toolchain install nightly; cargo install cargo-fuzz --locked`), and it is *incremental* — a seconds-long no-op when the facade is unchanged, a ~2-min rebuild exactly when it changed. `just fuzz-build` is the equivalent one-word wrapper. The `fuzz run` line after it is a one-minute bounded run of the backfill upload route and its four readers from the checked-in seeds (#1120), never a fuzzing campaign; it needs the same toolchain.

The workflow also carries an **MSRV** job — `cargo +1.89 build --workspace --tests --examples` (default _and_ all-features); reproduce it locally if you change a dependency or edition-sensitive code.

**Image build**: when a change touches `Containerfile`, `.containerignore` or `Cargo.lock`, build the server image from the committed tree (commit first: `git archive` reads `HEAD`) and run both binaries from it. It is heavy: it compiles the workspace again, in release, inside the container. It is bounded to 16 CPUs and 32 GiB by a CPU quota and a memory limit (`--cpuset-cpus` fails under rootless podman, which is usually delegated only the cpu, memory and pids controllers); it keeps no intermediate layers, and it removes its image:

```bash
git archive --format=tar HEAD | podman build --pull=newer --layers=false --memory=32g \
    --cpu-period=100000 --cpu-quota=1600000 -t memory-engine:verify -
podman run --rm --network=none memory-engine:verify --version            # memory-engine-mcp, the entrypoint
podman run --rm --network=none --entrypoint memory-engine-cli memory-engine:verify --version
podman rmi memory-engine:verify
```

**Dispatching CI** (it will not run itself):

```bash
gh workflow run ci.yml --ref <branch>       # dispatch
gh run list --workflow=ci.yml --limit 1     # find the run
gh run watch <run-id>                       # follow it
```

CI went manual to conserve GitHub-hosted runner minutes; a **self-hosted runner** is the intended long-term fix, after which the trigger reverts to `push: [main]` + `pull_request` (a one-line change). Until then, treat a PR with no CI run as **unverified by machine** — the only evidence it works is the matrix above, run by you, unpiped.

The workspace contains **18 crates** — the Wave 2 (#816) decomposition is **done** (S1–S5): a strictly acyclic layered DAG where every dependency points **downward**, enforced by `cargo` itself.

```
L0    me-types            data + error vocabulary (incl. the embedding-space registry DTOs,
                          and the PrunePolicy/PruneStats pair)
L0.5  me-traits           consumer/contract traits: EmbeddingProvider, SummaryGenerator,
                          ConflictArbiter, PersistenceClassifier, Reranker, DreamCycle,
                          DreamCtx (the capability bag), CycleCtx: DreamCtx, DeltaProposer
L1    me-storage          persistence PORT: StorageBackend trait family + MemoryCtx +
                          UpcasterRegistry + spawn_join_err (the offload contract)
L2    me-index            backend-free MemoryGraph / ScopeTree projections
      me-backend-sqlite   SqliteBackend: store + pool + search + snapshot I/O
      me-backend-postgres PgBackend skeleton (#633, optional behind `backend-postgres`)
L3    me-ingest  me-query  me-consolidate  me-prune   me-resolve
      me-archive (feat `archive`)          me-cognitive (dream cycle, #981)
L4    memory-engine       the facade: MemoryEngine + builder + bootstrap + inspect +
                          reconstruct + resume + the re-export surface
```

Plus `me-test-support` (dev-only, cross-crate test doubles) and the three consumers of the facade's public API: `memory-engine-cli`, `memory-engine-mcp`, `memory-engine-embed`.

An L3 primitive depends on the **port** (`me-storage`), never on a concrete backend — the facade selects the backend. `--workspace` is mandatory: a change to error variants, type definitions, or trait signatures can break the consumers silently if only one crate is checked. Full module map: `docs/reference/crate-layout.md`; the design + its API breaks: ADR 0018.

**Verification traps** — each one cost a real super-qa rework cycle; the `qa-sweep` skill holds the full taxonomy:

1. **Never pipe a cargo gate through `head`/`tail`.** Truncation hides RED results _and_ the pipe discards cargo's exit code (PIPESTATUS) → false green. Run unpiped, or redirect to a file and read it. (The `cargo-gate-guard.sh` hook below mechanically blocks the `head`/`tail` forms.) `grep` is softer — it doesn't truncate, but it _also_ masks the exit code, so if you must filter, check `${PIPESTATUS[0]}` or redirect first.
2. **`clippy --all-features` _compiles_ tests; it does not _run_ them** — only `cargo test --all-features` does. A clippy-green diff can still have RED tests.
3. **`cargo build` green ≠ tests green** for file moves / `include_str!` / `[[test]]` registration — only `cargo test` catches a dropped or dark test target (56 eval tests were dark for weeks this way).
4. **Proptests pass "lucky" at low case counts** — raise `PROPTEST_CASES` before trusting a property holds.
5. **Triage findings against _current_ main, not the issue snapshot** — file:lines drift across reorgs; a parked issue may already be fixed elsewhere (re-`grep`/`gh issue view` first).
6. **A "magic constant" or "dead" item may be intentional** (a named sentinel, epic-foundation scaffolding) — pickaxe (`git log -S`) + check the roadmap before "fixing" or deleting it.

A repo-local **PreToolUse hook** (`utils/scripts/hooks/cargo-gate-guard.sh`) mechanically blocks trap #1; wire it via `.claude/settings.json` (gitignored, so local-only — see the script header for the one-line wiring). The committed `.md` files remain the guardrail that reaches every agent on a fresh clone.

**Supply-chain gate** — `deny.toml` at the repo root configures [`cargo-deny`](https://embarkstudios.github.io/cargo-deny/) and runs as the `cargo-deny` CI job. It fails on RustSec security advisories (minus the documented exceptions in `deny.toml`; against the full all-features graph) and on disallowed licenses or non-crates.io sources; duplicate transitive versions are surfaced as non-blocking warnings. Install locally with `cargo install cargo-deny --locked`. Note: the MSRV is **Rust 1.89**; the root `Cargo.toml` records what sets it.

## Architecture

Five primitives: **Ingest** (append-only event log) → **Query** (hybrid FTS5 + vector + graph, RRF merge) → **Consolidate** (3-pass: dedup → cluster → global) → **Prune** (Ebbinghaus decay + multi-signal importance) → **Resolve** (bi-temporal conflict arbitration).

Consumer traits — engine delegates all LLM/network ops:

| Trait                   | Purpose                                     |
| ----------------------- | ------------------------------------------- |
| `EmbeddingProvider`     | Compute text embeddings                     |
| `SummaryGenerator`      | Generate cluster summaries + embed them     |
| `ConflictArbiter`       | Decide CRUD action for contradicting facts  |
| `PersistenceClassifier` | Auto-pin facts that are never pruned        |
| `Reranker`              | Cross-encoder reranking on top-K candidates |

Read these docs when working on the relevant area:

| Area                                                                                     | Doc                                      |
| ---------------------------------------------------------------------------------------- | ---------------------------------------- |
| Module map                                                                               | `docs/reference/crate-layout.md`         |
| Architecture + threading model                                                           | `docs/design/architecture-overview.md`   |
| Design rationale + trade-offs                                                            | `docs/design/design-choices.md`          |
| Research basis (15 papers)                                                               | `docs/design/research-basis.md`          |
| ADRs                                                                                     | `docs/design/adr/`                       |
| Phase history + research→design narrative (⚠️ frozen — live status → GitHub Projects #6) | `docs/ROADMAP.md`                        |
| Bi-temporal semantics                                                                    | `docs/advanced/bi-temporal-semantics.md` |
| Consolidation pipeline                                                                   | `docs/advanced/consolidation.md`         |
| Dream cycle (Phase 5a)                                                                   | `docs/advanced/dream-cycle.md`           |
| Hybrid search tuning                                                                     | `docs/advanced/hybrid-search.md`         |
| Schema evolution policy                                                                  | `docs/design/schema-evolution-policy.md` |
| CLI inspector usage                                                                      | `docs/reference/cli-inspector.md`        |
| MCP server usage                                                                         | `docs/reference/mcp-server.md`           |
| Project management (labels/PM)                                                           | `docs/reference/project-management.md`   |

## Key Design Decisions

1. **One store, multiple projections** — `fact_type` is a tag, not a partition. All facts share one table, one FTS5 index, one vector space.
2. **Event-sourced** — append-only event log is source of truth (`erase`, #1023, removes the events it erases). Facts are consumer-derived (explicit `add_fact`), not auto-projected.
3. **Soft deletion** — facts are expired (`t_expired` set), never hard-deleted, except `memory-engine-cli erase` (#1023), the one hard delete, and archival into a `.pak`. Full audit trail for temporal reasoning.
4. **Bi-temporal** — 4 timestamps per fact: `t_created`/`t_expired` (system), `t_valid`/`t_invalid` (real-world). From Graphiti.
5. **`unsafe_code = "forbid"`** — no unsafe code anywhere.
6. **Read-only open path** — `EngineConfig::read_only` opens without write capability. Defense in depth: file existence check + `validate_schema_version()` (read-only) + SQLite `query_only` pragma + Rust-level `try_write()` guard.
7. **No `unwrap` in library code** (#725) — `clippy::unwrap_used = "deny"`. As an embedded library, a panic aborts the _consumer's_ process, so production fallibility must propagate as a typed `MemoryError` via `?` (or `expect("documented invariant")` for genuinely-uncheckable cases). Same defense-in-depth philosophy as `unsafe_code = "forbid"`. Test code, benches, and examples opt out per-crate-root with a justified `#![allow(clippy::unwrap_used)]`; the lib's own unit tests via `#![cfg_attr(test, allow(...))]` in `lib.rs`.

## Status

Phase 4a ✅ (inspection APIs, import/export, bootstrap, reranker). Phase 4b in progress: CLI inspector ✅ (`memory-engine-cli`), MCP server ✅ (`memory-engine-mcp`: `recall`, `remember`, `forget` and `set_level`, ADR-0020 §8; it also receives session events on `POST /lifecycle/events` and backfill uploads on `POST /backfill/uploads`; the crate also ships the `memory-engine-plugin-export` binary (plugin-store exports for that route)). Phase 5a cognitive pipeline ✅: DreamCycle (#49), off in the server (ADR-0020 §8) and run through the CLI's `consolidate` + caller-write deferral (#209, `run_dream_cycle_guarded`). **Pluggable consolidation backend (#554)** ✅ Track A: `CycleDelta::Synthesize` atomic merge primitive, `DeltaProposer` trait + `ConsolidationProposal`, `LlmDreamCycle` (selectable LLM backend), `HttpDeltaProposer` (Ollama `/api/generate`) in `memory-engine-embed`, and a `consolidate --backend {dream-cycle|llm}` CLI subcommand — the deterministic `dream_cycle` and an LLM are now interchangeable `&dyn DreamCycle`s. Remaining #554: the Track B efficiency×quality benchmark (memarch-bench) and the my-dotfiles#132 harness wiring. Then the rest of Phase 5 (outcome tracking, provenance). **Pluggable `StorageBackend` (epic #628)** in progress: A1 #629 ✅ (the `StorageBackend` trait family + `FactFilter`/capabilities/`StorageError`), A2 #630 ✅ (`SqliteBackend` behind the traits — a delegation seam over `block_read`/`block_write`/`for_each_streamed`, SQL reused verbatim, feature `async`; engine untouched, `Database`→`Storage(Backend)` at the seam); **#631 (wire engine to `Arc<dyn StorageBackend>`) ✅** — `MemoryEngine` is now async-native: its DB-touching methods are `async fn` that `.await` the `Arc<dyn StorageBackend>` port (there is no synchronous engine and no `AsyncMemoryEngine` wrapper anymore — both deleted; tokio is a **non-optional** dependency and there is no `async` feature to toggle — #702 ✅). The CLI uses `#[tokio::main]` and the MCP server awaits the engine directly. **A4 #632 ✅** (cross-backend conformance battery), **B1 #633 ✅** (`PgBackend` skeleton behind `backend-postgres`: `deadpool-postgres` pool + a fresh native-PG migration chain producing the live v14 logical schema + the `SchemaManager` lifecycle/identity/config core; inspection + #623-reconstruction methods are `NotImplemented` stubs; `backend-sqlite` marker feature + `compile_error!(neither)`; gated testcontainer harness incl. a schema-parity introspection proof — but **not** a full `StorageBackend`, so `PgFactory` stays `todo!()` and the conformance arm stays `#[ignore]`). Next: #634 (PG data CRUD) + #635 (PG SearchIndex/pgvector + the conformance-arm flip). See **GitHub Projects** ([Roadmap board #6](https://github.com/users/dutiona/projects/6)) for open issues and the dependency graph; `docs/ROADMAP.md` is a frozen historical reference.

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
