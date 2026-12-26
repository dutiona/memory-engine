# memory-engine — Agent Instructions

> For OpenAI Codex, Devin, and other autonomous coding agents.

## What This Is

Embedded Rust library (edition 2024, **Rust 1.89+** — the MSRV; the root `Cargo.toml` records what sets it) providing durable long-term memory for AI agents. Single facade type `MemoryEngine` (async-native; DB methods are `async fn` over an `Arc<dyn StorageBackend>` — `tokio` is non-optional) with 5 primitives: Ingest, Query, Consolidate, Prune, Resolve. Zero LLM/network dependencies — consumers implement traits (`EmbeddingProvider`, `SummaryGenerator`, `ConflictArbiter`, `PersistenceClassifier`, `Reranker`).

Part of a four-layer cognitive architecture. Companion repos: `knowledge-base` (Python MCP server, Knowledge layer), `autonomous-agent-project` (research, no code).

## Setup

```bash
cargo build --workspace
```

No external services needed — SQLite is bundled via `rusqlite`.

## Verify

⚠️ **CI is `workflow_dispatch`-only — it does NOT run on push or PR** (#989). This matrix is therefore the **primary** verification, not a pre-check with CI as a backstop: nothing runs automatically to catch you skipping it. `.github/workflows/ci.yml` runs these same commands *when dispatched* (`gh workflow run ci.yml --ref <branch>`). A local pass that diverges from them — weaker features, narrower scope, or piped output — is a **false pass**, and now an *undetected* one. Treat a PR with no CI run as **unverified by machine**:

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

Run all of them after every change. Do not skip any, and do not substitute a weaker variant — with CI on manual dispatch, there is no second chance to catch it. The `fetch --locked` line before it holds the fuzz build to the committed `fuzz/Cargo.lock` (#1093): cargo-fuzz has no `--locked` and `fuzz build` would rewrite a stale lock, so when the line fails, re-seed the lock as `fuzz/Cargo.toml` says. The `fuzz build` line is the **facade-API gate** (#993): `fuzz/` is a detached workspace that no `--workspace` command compiles, yet it consumes the facade public API by path — so a removal or rename can break it silently. It needs nightly + cargo-fuzz (`just fuzz-build` wraps it) and is incremental (a seconds-long no-op when the facade is unchanged). The `fuzz run` line after it is a one-minute bounded run of the backfill upload route and its four readers from the checked-in seeds (#1120), never a fuzzing campaign; it needs the same toolchain. The workflow also carries an **MSRV** job — `cargo +1.89 build --workspace --tests --examples` (default _and_ all-features); reproduce it locally if you change a dependency or edition-sensitive code.

**Image build**: when a change touches `Containerfile`, `.containerignore` or `Cargo.lock`, build the server image from the committed tree (commit first: `git archive` reads `HEAD`) and run both binaries from it. It is heavy: it compiles the workspace again, in release, inside the container. It is bounded to 16 CPUs and 32 GiB by a CPU quota and a memory limit (`--cpuset-cpus` fails under rootless podman, which is usually delegated only the cpu, memory and pids controllers); it keeps no intermediate layers, and it removes its image:

```bash
git archive --format=tar HEAD | podman build --pull=newer --layers=false --memory=32g \
    --cpu-period=100000 --cpu-quota=1600000 -t memory-engine:verify -
podman run --rm --network=none memory-engine:verify --version            # memory-engine-mcp, the entrypoint
podman run --rm --network=none --entrypoint memory-engine-cli memory-engine:verify --version
podman rmi memory-engine:verify
```

**The Claude Code plugin** (`plugins/memory-engine/`, listed by `.claude-plugin/marketplace.json`) is POSIX `sh`, outside the cargo matrix, with its own gate:

```bash
claude plugin validate --strict plugins/memory-engine && claude plugin validate --strict .
sh plugins/memory-engine/tests/run.sh                    # under dash, and under macOS /bin/sh (bash 3.2) on a macOS host over ssh
python3 -I plugins/memory-engine/tests/latency.py        # a capture hook's p95, budget 50 ms
ME_TEST_CLAUDE_TOKEN_FILE=<file> ME_TEST_KB_DIR=<knowledge-base checkout> sh plugins/memory-engine/tests/real-claude.sh   # real claude -p, scratch HOME
```

The real run starts the `memory-engine-mcp` and `memory-engine-cli` that `cargo build --workspace --locked` leaves in
`target/debug/` (`ME_TEST_ME_BIN` overrides the path) and a knowledge-base from a checkout whose `.venv` was synced with
`uv sync --locked`, on loopback ports. It needs a Claude token and that checkout, so it runs on a maintainer's desktop,
not in CI.

**Dispatching and monitoring CI** (it will not run itself):

```bash
gh workflow run ci.yml --ref <branch>       # dispatch
gh run list --workflow=ci.yml --limit 1     # find the run
gh run watch <run-id>                       # follow it
```

**Critical:** The workspace contains **18 crates** — the Wave 2 (#816) decomposition is done (S1–S5): a strictly acyclic layered DAG, every dependency pointing **downward**, enforced by `cargo`.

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

An L3 primitive depends on the **port**, never a concrete backend — the facade selects it. Changes to `me-types`' error/type vocabulary, `me-traits`' signatures, or the facade's public API can break the CLI, MCP, and embed crates silently if only one crate is checked. **Always use `--workspace`.** Module map: `docs/reference/crate-layout.md`.

**Verification traps** (each cost a real rework cycle):

1. **Never pipe a cargo gate through `head`/`tail`** — truncation hides RED results and the pipe drops cargo's exit code → false green. Run unpiped or redirect to a file. (`grep` doesn't truncate but also masks the exit code — check `${PIPESTATUS[0]}` if you must filter.)
2. **`clippy --all-features` compiles tests but does not run them** — only `cargo test --all-features` runs them.
3. **`cargo build` green ≠ tests green** for file moves / `include_str!` / `[[test]]` registration — only `cargo test` catches a dark test target.
4. **Triage findings against current `main`, not the issue snapshot** — file:lines drift across reorgs; a "magic constant" or "dead" item may be an intentional sentinel or epic-foundation (`git log -S` + check the roadmap before changing it).

## Project Layout

The workspace is a virtual root (no root package); the **18 crates live flat under `crates/<crate-name>/`** (dir == crate — the #997 flatten of the #814 `bin/lib` split). Paths are **`crates/memory-engine/src/…`**, not `src/…`.

```
crates/
  me-types  me-traits  me-storage                     # L0 data · L0.5 contracts · L1 persistence PORT
  me-index  me-backend-sqlite  me-backend-postgres     # L2 backend-free projections + concrete backends
  me-ingest me-query me-consolidate me-prune           # L3 primitives (depend on the PORT, never a backend)
  me-resolve me-archive me-cognitive                   #   …
  memory-engine/           # L4 facade — src/: engine/ inspect/ resume/ bootstrap/ search/ storage/ lib.rs
  memory-engine-embed/     # HTTP embedding provider + HttpDeltaProposer
  memory-engine-cli/       # inspector binary
  memory-engine-mcp/       # MCP server: `recall`, `remember`, `forget`, `set_level` (ADR-0020 §8); session events on `POST /lifecycle/events`; backfill uploads on `POST /backfill/uploads`; the `memory-engine-plugin-export` binary (plugin-store exports for that route)
  me-test-support/         # dev-only cross-crate test doubles
tests/     # workspace integration tests    benches/  # Criterion benchmarks
examples/  # runnable examples               fuzz/     # cargo-fuzz (detached, nightly-only)
utils/     # scripts (github-pm, hooks)       docs/     # Sphinx narrative documentation
vendor/    # third-party crates carried with a fix (path deps, not workspace members)
plugins/memory-engine/  # the Claude Code plugin (POSIX sh helper + hooks), listed by .claude-plugin/marketplace.json
```

Full module map + the strict L0→L4 layer DAG: `docs/reference/crate-layout.md`. Many domains that were once facade `src/` modules (`store/`, `graph/`, `consolidation/`, `forgetting/`, `types/`, `traits.rs`, …) are now their own crates per the Wave-2 (#816) decomposition.

## Rules

1. **Never commit secrets** — no API keys, tokens, or .env files
2. **TDD** — write the failing test first (`#[test]` + integration tests in `tests/`), then implement
3. **Conventional Commits** — `feat:`, `fix:`, `refactor:`, `docs:`, `test:`, `chore:`, imperative mood
4. **Atomic commits** — one logical change per commit
5. **`unsafe_code = "forbid"`** — no unsafe code. The crate forbids it via Cargo.toml lints.
6. **Soft deletion only** — facts are expired (`t_expired` set), never hard-deleted, except `memory-engine-cli erase` (#1023), the one hard delete, and archival into a `.pak`. Full audit trail. A forget's reason lives only in its tombstone and is not rebuilt from the log.
7. **Event-sourced** — the append-only event log is the source of truth, except that `erase` removes the events it erases. Facts are consumer-derived via `add_fact`.
8. **Trait boundary** — never add LLM or network dependencies to the core crate. All intelligence comes through consumer traits.
9. **Error handling** — `thiserror` for all error types, `Result<T, MemoryError>` everywhere. No `unwrap()` in library code.
10. **Document public items** — rustdoc with `# Errors` and `# Examples` sections on all public API items.

## Architecture Docs

For deeper context, read these files (only when working on the relevant area):

- `docs/reference/crate-layout.md` — module map
- `docs/design/architecture-overview.md` — threading model, data flow diagrams
- `docs/design/design-choices.md` — rationale for key decisions
- `docs/ROADMAP.md` — frozen historical reference (phase record + research→design narrative); live status, open issues, and dependency graph → [GitHub Projects #6](https://github.com/users/dutiona/projects/6)
- `docs/design/adr/` — Architecture Decision Records (index: `docs/design/adr/index.md`)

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
