# CLI Tool (`memory-engine-cli`)

## What

`memory-engine-cli` is an operator tool for inspecting, querying, and managing memory-engine databases from the command line. It provides inspection (stats, query, explain), data portability (export/import), and bulk ingestion (batch-ingest) for agent memory.

## Why

The engine library is designed for in-process use by AI agents. But operators (humans debugging agent behavior, migrating data, or monitoring memory health) need a way to inspect the database without writing Rust code. The CLI fills this gap — it's the `sqlite3` equivalent for memory-engine databases.

The CLI also enables scriptable workflows: pipe `--format json` output into `jq`, use `--format plain` in shell scripts, or export snapshots for offline analysis.

**Research context:** The CLI implements the "operator observability" requirement identified in the context adaptation survey (ACE, DC, Reflexion). Agents that can't be inspected can't be debugged — and undebuggable agents can't be trusted in production.

## How

### Installation

```bash
cargo install --git https://github.com/dutiona/memory-engine memory-engine-cli
# or build from workspace
cargo build -p memory-engine-cli --release
```

### Usage

Every command but `bootstrap --server-url` (below) requires `--db <path>` (or set
`MEMORY_ENGINE_DB` env
var):

```bash
export MEMORY_ENGINE_DB=/path/to/agent.db
```

### Store lock

A running `memory-engine-mcp` holds an exclusive advisory lock on `<db>.store-lock`, next to the database, for its
whole life (ADR-0020 §8). Every command that opens the store writable takes the same lock first, before it reads the
store, or exits 1:

```text
error: the store is in use by another process (/data/memory.db.store-lock is locked): stop the memory-engine server first
```

- **Take the lock** (writable): `add-fact`, `batch-ingest`, `bootstrap`, `consolidate`, `erase`, `import` (its new
  target), `index-prompts` (its dry run too), `migrate` (when it applies migrations), `prune`, `record-outcome`,
  `relane`, `unforget`. Stop the server first.
- **Never take it** (read-only, safe beside a live server): `stats`, `inspect`, `explain`, `query`, `dump`,
  `outcome-counts`, `export` in every format, `schema`, `migrate --check`, `status`, `nightly list`, `nightly show`,
  `nightly next`, and what `nightly` asks of the server (a run, `apply`, `reject`, `revert`): the running server does
  its writing, and the command at most reads the store.

The lock is released when its holder exits, even when killed. The lock file is never deleted. It holds between
processes and containers on one host that share the store's volume, never across hosts or on a network filesystem.

### Subcommands

#### `stats` — Engine Statistics

```bash
memory-engine-cli stats
memory-engine-cli --format json stats
memory-engine-cli --format plain stats   # scriptable: facts.active=42
```

Shows fact counts (total, active, expired, pinned, and due: reminders whose date has come, and was still ahead when they were recorded), edge counts, event count, scope depth, and storage size. It also
reads a store that holds events and no fact (see the dimension note below).

#### `inspect <id>` — Fact Details

```bash
memory-engine-cli inspect 42
memory-engine-cli --format json inspect 42
```

Shows all 17 fields of a fact: content, type, importance scores, bi-temporal timestamps (`t_created`, `t_expired`, `t_valid`, `t_invalid`), access count, scope, metadata, content hash, source event, and surfaced_at.

#### `explain <id>` — Fact Provenance

```bash
memory-engine-cli explain 42
```

Shows why a fact is in its current state: active/expired/pinned/due (its date has come, and was still ahead when it was recorded, so a captured memory is never due), scope path, importance breakdown (base vs composite), access count, source event ID, and graph context (degree, component size, neighbor IDs). A forgotten fact shows `Expired { reason: Forgotten { at, reason, record_event_id } }`: when, why, and the forget's call record (#1023).

#### `query <text>` — Full-Text + (optional) Vector Search

```bash
# FTS-only (no embedder configured)
memory-engine-cli query "database migration"
memory-engine-cli query "auth" --scope "project/backend" --limit 5

# Hybrid FTS + vector: pass an embedder and the query text is embedded via embed_query,
# prefixed with ME's pinned query instruction (ADR-0015 §6) by default
memory-engine-cli query "how does auth work" \
  --embed-url http://localhost:8080/v1/embeddings \
  --embed-model Qwen/Qwen3-Embedding-0.6B --embed-provider llama.cpp \
  --embed-artifact-sha256 06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439 \
  --embed-pooling last --embed-normalization l2 --embed-max-input-tokens 2048

# A symmetric model opts out of the query instruction
memory-engine-cli query "how does auth work" \
  --embed-url http://localhost:11434/v1/embeddings \
  --embed-model nomic-embed-text --embed-provider ollama --query-instruction ''
```

FTS5 text search by default. **When `--embed-url` + `--embed-model` are supplied (#619), the query text is embedded via `embed_query`** (prefixed with ME's pinned instruction unless `--query-instruction` replaces it; `''` means no prefix) for hybrid FTS + vector retrieval; with no embedder it stays FTS-only. The embedder flags are shared with `batch-ingest` / `bootstrap` / `consolidate` (`--embed-provider`, `--embed-api-key` or `--embed-api-key-file` (a file holding the key alone, one trailing newline allowed; never both, and a bad key setting is refused even on an FTS-only `query`), `--query-instruction`, `--mrl-dim`, `--native-dim`, `--embed-timeout`, and the served-artifact flags `--embed-artifact-sha256`, `--embed-pooling`, `--embed-normalization`, `--embed-max-input-tokens`, all four or none, with `MEMORY_ENGINE_EMBED_*` variables). Before embedding, `query` checks the declared identity against the store's recorded one and fails with `embedding identity check failed` on a mismatch (#614, #1017). The text it embeds is redacted first, so no embedder receives a known token format; its FTS5 expression stays as typed, since it is neither stored nor sent (#1024, [redaction](redaction.md)). Filters: `--scope`, `--limit`, `--fact-type` (episodic/semantic/procedural), `--min-importance`, `--pinned-only`.

#### `status` — Embedding Queue and Redaction

```bash
memory-engine-cli status
memory-engine-cli --format json status
podman exec <container> memory-engine-cli --db <db> status   # beside the running server
```

Reports the deferred-embedding queue (#1021): the facts waiting for their vector, those the MCP `remember` tool stored
([MCP server](mcp-server.md#embedding-queue)) and any restored from a dump without one.

```text
embedding queue: 3 waiting, oldest 2h; 1 failed
paused: no
last embed success: 2026-11-17T09:12:03+00:00
last embed error: 2026-11-17T09:10:41+00:00: embedder: embedding endpoint returned 503 Service Unavailable: …
prompts: 2559 kept; 40 waiting for a vector; 0 failed
redaction: 12 redacted, 3 stubbed
hidden names: 4 (server start 2026-12-28T18:00:00+00:00)
lifecycle: 0 quarantined
nightly job: never ran
```

- `waiting`: items not failed, due now or backing off; `oldest`: the age of the oldest of them, in its largest whole
  unit (`m`, `h`, `d`).
- `failed`: items the embedder refused for good (400, 413 or 422); each stays found by full-text search.
- `paused`: `no`, or `since <time>: <error>` while the embedder rejects the key (401 or 403): the alarm.
- `last embed success`, `last embed error`: their times (RFC 3339, UTC) and the last error, or `never`.
- `prompts`: the [prompts kept](mcp-server.md#the-prompts-of-past-sessions) for `recall` (#1339), apart from the queue
  above: how many are kept, how many the drain still has to embed, and how many the embedder refused. The drain embeds
  a prompt only when no memory is due, so `waiting` can stay high while memories arrive. The counts are those of the
  embedding identity the store records, the one a server starts with: after a change of model, the vectors the model
  before made count as waiting. A store that records no identity yet counts a prompt as waiting while it has no vector.
  Plain: `prompts.kept=`, `prompts.waiting=`, `prompts.failed=`.
- `redaction`: the store-wide totals of secrets redacted on write and of activities stored as sensitive-path stubs
  (#1024, [what they count](redaction.md#counters)).
- `hidden names`: what became of the [author denylist](redaction.md#the-denylists-reach) at the last start of a server that
  could record it (#1356), and when: how many names are in effect, with `, 1 ignored (shorter than 4 bytes)` after it when
  some are too short; `none` for an empty list or no list; `the list could not be read, built-in rules only`. Never a
  name. No line before the first such start. JSON: `hidden_names`, `{"state","in_effect","ignored","started_at"}` with the
  state `names`, `empty`, `not_set` or `unreadable` and the two counts for `names` only, or `null`; plain:
  `hidden_names.state=`, `.in_effect=`, `.ignored=` and `.started_at=`.
- `lifecycle`: the lifecycle events whose body did not parse, held as metadata only (ADR-0020 §3, #1025).
- `skipped`: appended to the `lifecycle:` line, one `; skipped: <reason> <n>` per reason of a delivery the capture
  contract did not keep (ADR-0020 §6, #1171), and nothing when nothing was skipped; store-wide, it survives `erase --machine` as the redaction totals do, and it counts skipped
  deliveries (a delivery whose 204 was lost counts again).
- `memory files, <machine>`: one line for each machine that sent [memory files](mcp-server.md#memory-files) or ended a
  session without a project (#1432), which sends none. `in step` and `refused` count files as of each folder's last sending;
  `last sent` is the latest of these. `replaced` (an earlier text gave way to a new one), `set aside` (its file was gone),
  `folders too large` and `session ends without a project` count since the beginning. `erase --machine` drops the line.
  JSON: `memory_files`, an object of machine to
  `{"last_sent_at","in_step","refused","replaced","set_aside","too_large","ends_without_project"}`; plain: one
  `memory_files.<machine>.<key>=` line each.
- `nightly job`: the last run of [the nightly job](mcp-server.md#the-nightly-job), with the units it kept, printed as
  `nightly` (below) prints a report, or `never ran`. A run with no end reads
  `did not finish`: it was stopped or failed, or is still going. `status` shows the last run only.

`--format json` prints `{"waiting","oldest_age_secs","failed","paused_since","pause_error","last_success_at","last_error_at","last_error","prompts","redacted","stubbed","quarantined","skipped","memory_files","hidden_names","nightly","nightly_decided","nightly_held"}`,
`skipped` an object of reason to count (plain: one `skipped.<reason>=<n>` line each), `nightly` the last run's report or
`null` (plain: the `nightly.*` lines listed under `nightly` below, `nightly.run=` alone before a first
run), `nightly_decided` the owner's decisions on that run by address, `{}` when there is none (plain: under each
unit's lines), `nightly_held` how many of its proposals still wait (a unit's `held` inside `nightly` is its report
as the run wrote it, the decided ones included; plain: each unit's `nightly.unit.<n>.held`, no line of its own), each other absent value `null`; `--format plain` prints the other keys as `key=value` lines, an absent value empty. Error
texts come from the embedder, so their control characters are escaped in the table and plain formats. `status` exits 0
in every queue state; the alarm is in the output.

It builds no engine: each of its reads opens a SQLite connection with `SQLITE_OPEN_READ_ONLY` and a 5 s busy timeout,
so beside a live server two parts of the report may come from two moments; it checks that
the connection is read-only, and checks the schema version without migrating. It takes no lock, so it runs beside a
live server and a writer and changes nothing. A store at an older schema than the binary's is refused: `status` exits 1
with an error naming the migration it needs (a store newer than the binary is refused too), and the store stays as it
was.

A store whose facts all wait has no embedding identity yet; its first fact, or the `import` that restored it,
recorded the store's dimension, so the commands that open the engine open it at that dimension.

A store the engine created that has captured events but never had a fact, not even one waiting for its vector, records no
dimension at all (a store restored by `import` always records its snapshot's). Four commands need no vector and open it
anyway, at a runtime dimension of 1 that is never recorded: `stats`, `dump`, `erase` (both targets, `--dry-run`
included) and `relane`. None of them writes a snapshot sidecar there, and `erase` and `relane` refuse a store at an older schema with `run
migrate first`; the `migrate` command needs a dimension too, so it cannot migrate such a store, while a command that
supplies one (`add-fact`, `batch-ingest --embed-dim`, `bootstrap --embed-dim`) migrates it as it opens it, `bootstrap --dry-run` never. Every other command that opens the engine (`query`, `inspect`,
`explain`, `outcome-counts`, `export`, …) refuses such a store and says why (`database records no embedding dimension:
it holds no fact, not even one waiting for its vector …`): `export`, for one, would stamp the runtime dimension in its
snapshot, and an `import` of that snapshot would record it. The first fact gives the store its dimension.

#### `nightly` — Ask the Server for a Run, Read the Kept Runs

```bash
memory-engine-cli --db <db> nightly --dry-run
memory-engine-cli --db <db> nightly
podman exec <container> memory-engine-cli --db <db> nightly   # in the server's container
```

Asks the running server for one run of [the nightly job](mcp-server.md#the-nightly-job), on demand, and prints its
report. It opens no store and takes no lock; `--db` names the store, whose operator key it reads and sends (the
file beside it, readable by the server's user alone). It calls `127.0.0.1` only, through no proxy and
following no redirect, so it runs on the server's host or in its container, and the job must be on
(`--nightly-at` on the server).

- `--dry-run`: report what a run would do and write nothing. The answer is the only copy of that report. No unit is kept,
  so a held proposal reads `dry/<position>` instead of `<unit>/<position>`.
- `--operator-port <port>`: the server's [operator port](mcp-server.md#the-nightly-job), 8098 by default, or
  `MEMORY_MCP_OPERATOR_PORT`.

The command waits as long as the run takes; a first run is long. It exits 0 with a report, and 1 with one line when a run
is already in progress, when no server answers, or when the server answers anything else (`the server answered <status>`,
followed by the class of the error when the run failed).

```text
nightly job: last run 2026-12-26T01:15:00Z (schedule), ended 01:16:40Z; 14 segments marked, 1 waiting; 2 units, 1 failed
  user:alice/project:p: 41 read, 0 applied, 2 held, 0 refused, 5 observed; more to read
    held 17/0: promote memory 812: the most important of 4 similar memories
    held 17/1: retire memory 77 for memory 45: identical text
    no summary: session 0b6c1f on laptop, segment 3: ended on an error
  unscoped:laptop: failed: storage
```

- The first line: when the run started, what started it (`schedule` or `request`), when it ended, the segments its units
  marked (in a dry run, those a run would mark), the segments left waiting on the embedding queue, and its units.
- One line per unit, by the Home's scope path (`home <id>` if the scope is gone): the memories it read, what it applies,
  holds, refuses and observes; `more to read` when it took its 256 and others may remain. A failed unit shows the class
  of its error.
- `held <unit>/<position>`: a proposal, its address and its ground. `nightly apply`, `reject` and `revert` decide it.
  Look a memory up with `inspect <id>`.
- `no summary`: a session segment that ended with no final message, or on an error.

`--format json` prints the report itself (`status` puts it under `nightly`):

| Member | Holds |
|---|---|
| `run` | `{run, trigger, ended_at, waiting}`; `ended_at` is `null` for a run that has not ended |
| `units` | `[{id, record}]`; `id` is `null` in a dry run. `record` holds `run`, `home`, `backend`, `started_at`, `ended_at`, `failed`, `read` (memory IDs), `more`, `segments`, `no_summary`, `applied`, `held`, `refused`, `observed`, `observed_total` and `pairs_complete` |
| `names` | `{homes, segments}`: each Home's scope path by scope ID, and `{machine, session_id, number}` of each segment without a summary by row ID |

`--format plain` prints the run's values as `nightly.<key>=` lines, then each unit's as `nightly.unit.<n>.<key>=`:
the unit's ID, its Home and the Home's path, the counts of the table format, `more`, `pairs_complete` and `failed`, one
`.held.<position>` per proposal and one `.no_summary.<segment row id>` per segment without a summary.

##### `nightly list` and `nightly show` — Read the Kept Runs

```bash
memory-engine-cli --db <db> nightly list
memory-engine-cli --db <db> nightly show 2026-12-25T01:15:00.000000Z
memory-engine-cli --db <db> nightly show 17/0
```

`status` shows the last run only; the store keeps the units of every run. These two read them from the store's file, as
`status` does: they need `--db`, take no lock, never migrate, and ask the server nothing, so they also work when it is
stopped. A store at another schema is refused. `--dry-run` goes with a run request only: a dry run keeps nothing to
read. `--operator-port` is ignored: the server's container sets it in the environment.

`list` prints one line per kept run, newest first, or `nightly job: no run kept`:

```text
2026-12-26T01:15:00.000000Z: 1 units, 1 failed, 0 held, 0 observed
2026-12-25T01:15:00.000000Z: 1 units, 0 failed, 1 held, 0 observed
```

The first value is the run's key: its start, to the microsecond. `--format plain` prints
`run=<key> units=<n> failed=<n> held=<n> observed=<n>` per run, `--format json` a list of
`{run, units, failed, held, observed, decided}`.

`show <key>` prints one run with its units, in the formats of a run request above. The store keeps a run's trigger, its
end and its waiting count for the last run only. So an older run starts with
`nightly job: run <key>; <n> units, <n> failed`, and its plain format has no `nightly.trigger`, `nightly.ended_at`,
`nightly.segments` or `nightly.waiting` line. In plain, `nightly.run` is the key for any run, the last
included. The JSON is `{run, last, units, names, decided}`: `last` is the `run` member of a
report for the last run, and `null` for an older one.

`show <unit>/<position>` prints one held proposal, then each memory it names as the store holds it now: a promotion's
one memory; a retirement's copy, then the memory kept.

```text
held 17/1: retire memory 77 for memory 45: identical text
  #77 [final message, user:alice/project:p, active] the port is 8080
  #45 [remembered, user:alice/project:p, active] the port is 8080
```

- Between brackets: the memory's kind as `recall` labels it, its Home's scope path, and `active` or `gone` (expired:
  retired or forgotten since). An erased memory reads `#77 [erased]`. A proposal stays listed whatever became of its
  memories.
- `--format plain`: `proposal=`, `change=`, then `memory.<n>.id`, `.state` (`active`, `gone` or `erased`), `.kind`,
  `.home` and `.content`. `--format json`: `{unit, position, held, decision, memories: [{id, found}]}`, `found` being
  `{content, kind, home, active}` or `null` once erased.
- Control characters of a text are escaped in the table and plain formats; JSON holds the text as stored.

Both exit 1 with one line for a key that no kept run has (`no kept run <key>`), an address that holds no proposal
(`no proposal at <unit>/<position>`), or an address that is not two whole numbers.

Once the owner has decided a proposal, `list` prints one indented line for it under its run, and `show`, of a run or
of a proposal, says it in the proposal's first words in place of `held`: `applied 17/1 (<when>)`, `rejected 17/1 (<when>)`
or `reverted 17/1 (<when>, applied <when>)`. In the plain format `list` and `show <unit>/<position>` print a `decision=`
line, and `show <run>` prints the proposal under its state (`nightly.unit.0.applied.1=…`) with its time
(`nightly.unit.0.applied.1.at=`). As JSON, a run has `decided` and a proposal has `decision`. `held` counts what still
waits, in `list` and in a unit's line. `status` shows the last run the same way, and its JSON holds the decisions
under `nightly_decided`, by address.

##### `nightly next` — What to Decide, Ten at a Time

```bash
memory-engine-cli --db <db> nightly next
```

Shows the next ten promotions to judge, of every kept run, each as `nightly show` prints it, and how many wait. It reads
the store as `list` and `show` do. First come those whose memory a session start was served last, then the most
important; decide one, and the next moves up:

```text
held 17/0: promote memory 812: the most important of 4 similar memories
  #812 [final message, user:alice/project:p, active] squash the merge
  last shown to a session: 2026-12-25T09:12:44Z
1 of 1 waiting promotions; 208 identical copies wait: `nightly apply --copies` retires them
```

- A proposal waits while it is undecided and the store still holds what its `apply` needs. One whose memory was retired,
  moved, pinned or forgotten since is neither shown nor counted; `nightly show <unit>/<position>` still prints it.
- One check of `apply` needs the server's denylist, which this command does not read: a promotion whose text today's
  redaction would change is shown, and `apply` refuses it with that reason. `reject` closes it, and with it any other
  promotion of the same text in that Home, also one whose metadata is clean: `nightly show <run>` lists them.
- A text that two runs propose for one Home is shown once: a decision on either closes both.
- A copy that a waiting promotion would pin is not counted until that promotion is decided: retired first, it would take
  the promotion with it.
- `--format plain`: the lines of `nightly show` and `shown_at=` for each, then `promotions=` and `copies=`.
  `--format json`: `{next, promotions, copies}`, `next` holding what `nightly show` prints with `shown_at`, and `copies`
  the address of each copy as `[unit, position]`.

##### `nightly apply`, `nightly reject` and `nightly revert` — Decide a Held Proposal

```bash
memory-engine-cli --db <db> nightly apply 17/1
memory-engine-cli --db <db> nightly reject 17/0
memory-engine-cli --db <db> nightly revert 17/1
memory-engine-cli --db <db> nightly apply --copies
```

Each asks the running server; only `apply --copies` also reads the store's file, for what waits, as `next` does.
`apply` makes the change the proposal names, after the server has checked it against the store as it is now; `reject`
records the refusal, and the same change is not held again; `revert` undoes an applied proposal while what it wrote
still stands as written. Given an address, each prints the decision (`applied 17/1 (<when>)`; the whole record with
`--format json`). A refusal exits 1 with the server's sentence, such as `memory 77 changed since the report` or `the
proposal is already applied`.

`apply --copies` asks the server to apply every retirement that `nightly next` counts, one after the other, as `apply`
does for one: the server compares the two texts again each time, lets a session start go first, and keeps one decision
each. `revert` undoes any of them alone, also when the memory it was retired for was itself retired since for another
copy. It prints the ones refused, then `207 applied, 1 refused`; `nightly list`
names each one applied. `--format plain` prints `refused.<unit>/<position>=<sentence>`, `applied=` and `refused=`,
`--format json` `{applied, refused}` with the decisions and the sentences by address. A refusal does not end it. When
the server goes away in the middle, it prints what was done, then says how many were not confirmed and exits 1: what was done
stays, and the same command does the rest.

Every `nightly` command needs `--db`. `list`, `show` and `next` read the store and ask the server nothing. A run request and
the three decisions read the operator key that the server publishes beside its store, a file of the server's user
alone: where the server runs in a container, run them inside it.

#### `export -o <path>` — Export State

```bash
memory-engine-cli export -o backup.json
memory-engine-cli export -o backup.db --export-format sqlite
memory-engine-cli export -o backup.json.gz --export-format json-gz
memory-engine-cli export -o backup.json.zst --export-format json-zst
```

Exports the full engine state. JSON is human-readable; SQLite is a WAL-safe binary copy; compressed formats save space. Every format opens the store read-only, so an export runs against a live store, beside a running server. A JSON export reads every
collection inside one read transaction, which in WAL mode is one snapshot of the store: an event the running server
commits while the export runs is in none of them, so a receipt never names an event the export lacks.

A JSON export does not carry the recall log, the [nightly job](mcp-server.md#the-nightly-job)'s reports (`nightly_units`)
or its marks on the segments, and an `import` leaves the job's last-run value out. It does carry the `dream_cycle` mark of
each memory a unit read. So after an `import` the ended segments are due again while their memories stay marked: the
undecided proposals are gone, and `status` says the job never ran. The SQLite export and the file backups keep them all.

#### `import <snapshot>` — Restore from Snapshot

```bash
memory-engine-cli --db new-agent.db import backup.json
memory-engine-cli --db new-agent.db import backup.json.gz --embed-dim 384
```

Restores a JSON snapshot into a **new** database (refuses to overwrite existing). Auto-detects `embed_dim` from plain JSON; use `--embed-dim` for compressed snapshots. A snapshot is refused when its `schema_version` is newer than this build's `SNAPSHOT_SCHEMA_VERSION`, the backend-independent version of the snapshot's DTO shape: an export stamps it whichever backend wrote it, so it is not the store's migration counter (#977). A snapshot with id marks (`sequences`) keeps its dedup watermark, so the first `consolidate` afterwards compares only the facts added since the export; with an older snapshot that run compares every fact.

A JSON snapshot carries the lifecycle route's two tables, `lifecycle_receipts` and `lifecycle_segments` (#1025), so a
restored store keeps its idempotency keys (a client's resend of an event the old store had stored is still a
`duplicate`), its quarantine count and its segment checkpoints. `import` refuses a snapshot whose receipt names an event
or a call record the snapshot lacks, holds both an event and a quarantine record or neither, or whose segment names a
fact it lacks, and a target holding only receipts or segments counts as not empty. A snapshot from before schema v18 has
no such sections and loads as it did. The `activities` table is outside the snapshot, as before.

A JSON export also keeps the store's id high-water marks (`sequences`, #1131), and `import` starts each restored table's
ids above them, so a memory erased or archived before the export never has its id given to a new one, and a call
record never ends up naming another memory than its own. That holds for an export taken by this version or later,
imported by this version or later. An older export has no marks, and an older binary ignores them: either restores the
marks from the surviving rows, as before, and can give again an id erased before the export.

#### `add-fact` — Store One Fact with a Pre-computed Vector

```bash
memory-engine-cli --db memory.db add-fact --content "The sky is blue" --fact-type semantic \
  --embedding "[0.1, 0.2, 0.3, 0.4]" \
  --embed-model Qwen/Qwen3-Embedding-0.6B --embed-provider llama.cpp
```

The vector was computed outside the engine, so it declares the identity of the model that made it, with the
identity flags the embedder commands use (#1060): `--embed-model` (required), `--embed-provider` (default `ollama`),
and the served-artifact flags `--embed-artifact-sha256`, `--embed-pooling`, `--embed-normalization`,
`--embed-max-input-tokens` (all four or none), each with its `MEMORY_ENGINE_EMBED_*` variable. The store must record
exactly that identity (ADR-0015 §3): a mismatch fails with `embedding model mismatch`, checked read-only before anything is
written or migrated, so nothing is stored. A blank store records the declared identity with its first fact. There is
no `--mrl-dim`: a store recorded under Matryoshka truncation refuses vectors from `add-fact`. Other flags:
`--t-valid`, `--t-invalid`, `--base-importance`, `--scope`, `--metadata` (a JSON object), `--pinned`,
`--source-event-id`. A content that redaction would change is refused, since the vector was computed from it (#1024).

#### `batch-ingest` — Bulk Fact Loading from JSONL

```bash
# Ingest from file into existing database
memory-engine-cli batch-ingest --file facts.jsonl \
  --embed-url http://localhost:11434/v1/embeddings \
  --embed-model all-minilm-l6-v2

# Ingest from stdin, create new database
cat facts.jsonl | memory-engine-cli --db new.db batch-ingest --file - \
  --embed-url http://localhost:11434/v1/embeddings \
  --embed-model nomic-embed-text \
  --create --embed-dim 384

# With custom batch size and scope
memory-engine-cli batch-ingest --file facts.jsonl \
  --embed-url https://api.openai.com/v1/embeddings \
  --embed-model text-embedding-3-small \
  --embed-api-key "$OPENAI_API_KEY" \
  --batch-size 50 --scope "project/beam"
```

Bulk-ingests facts from a JSONL file (or stdin with `--file -`). Each line is a JSON object:

```json
{"content": "User moved to Istanbul in March", "fact_type": "episodic", "t_valid": "2026-03-01T00:00:00Z", "t_invalid": "2026-06-01T00:00:00Z", "base_importance": 0.7, "metadata": {"source": "beam-conv-3"}}
{"content": "The capital of France is Paris", "fact_type": "semantic", "base_importance": 0.9}
```

**Required fields:** `content` (string), `fact_type` (`episodic`, `semantic`, or `procedural`).

**Optional fields:** `base_importance` (float 0-1), `t_valid`/`t_invalid` (ISO 8601), `metadata` (JSON object), `scope` (string), `pinned` (bool), `source_event_id` (int), `t_created`, `last_accessed`.

**Flags:**

| Flag              | Default                                    | Description                          |
| ----------------- | ------------------------------------------ | ------------------------------------ |
| `--file`          | required                                   | JSONL input path (`-` for stdin)     |
| `--embed-url`     | required / env `MEMORY_ENGINE_EMBED_URL`   | OpenAI-compatible embedding endpoint |
| `--embed-model`   | required / env `MEMORY_ENGINE_EMBED_MODEL` | Embedding model name                 |
| `--embed-api-key` | env `MEMORY_ENGINE_EMBED_API_KEY`          | Bearer API key                       |
| `--embed-api-key-file` | env `MEMORY_ENGINE_EMBED_API_KEY_FILE` | A file holding the bearer API key; never beside `--embed-api-key` |
| `--batch-size`    | 100                                        | Facts per transaction batch          |
| `--embed-timeout` | 30                                         | HTTP timeout (seconds)               |
| `--create`        | false                                      | Create new database                  |
| `--embed-dim`     | —                                          | Required with `--create`             |
| `--scope`         | —                                          | Default scope for all facts          |

**Hidden names:** `add-fact`, `batch-ingest`, `bootstrap`, `consolidate`, `index-prompts` and `relane` redact what they store with the names of `ME_REDACT_DENYLIST_FILE` ([redaction](redaction.md#the-denylists-reach)), and say on stderr how many are in effect. Name the server's own file, or a name it hides is stored by these. Without the variable there is no list; a file that cannot be read refuses the run. No other command reads it.

**Input first:** the input (`--file`, or `bootstrap`'s directories; the denylist for each command above) is checked before the store lock, so a run refused for its input leaves an older store unmigrated and creates no store; a bad input against a held store reports the input, not the lock.

**Embedding identity:** on an existing store the embedder is built under the store lock and its identity checked read-only before the store opens: one that differs from the identity the store records exits 1 with `embedding identity check failed`, and an older store stays unmigrated (#1132). `bootstrap` does the same.

**Error handling:** Malformed lines are skipped with a warning on stderr. Failed batches (embedding/DB errors) are skipped. Progress is reported on stderr. Exit code is non-zero only if zero facts were ingested.

**Output formats:**

- `--format json`: `{"total_ingested": N, "total_skipped": N, "failed_batches": N, "elapsed_secs": X}`
- `--format table`: Human-readable summary
- `--format plain`: `ingested=N skipped=N failed_batches=N elapsed_secs=X`

#### `bootstrap` — Import Your Claude Code Logs

Imports session transcripts and native memory files into a store no server uses, or sends them to a running server.
[Importing your session logs](../usage/bootstrapping-sessions.md) is the guide.

```bash
memory-engine-cli --db memory.db bootstrap --jsonl-dir ~/.claude/projects --dry-run
```

| Argument | Default | Description |
| -------- | ------- | ----------- |
| `--jsonl-dir` | — | Directory of session logs, walked at any depth but for `subagents/`. This or `--memory-dir`, or both |
| `--memory-dir` | — | Directory of memory files (`.md`), but for each `MEMORY.md` index and each activity log |
| `--dry-run` | false | Report what would be stored, and store nothing. Needs no embedder; without a store at `--db`, previews a new one. An existing one must be at this binary's schema |
| `--scope` | the root | Scope path of every memory |
| `--reprocess` | false | Also import the logs an older release bootstrapped by keywords |
| `--create`, `--embed-dim` | false, — | Create the store, of this dimension |
| `--embed-url`, `--embed-model`, … | required but on a dry run | The embedder, as for `batch-ingest` |
| `--server-url` | — | Send the files to this memory-engine server instead. Opens no store, takes no lock and no embedder; refuses `--create`, `--embed-dim`, `--scope` and `--reprocess` |
| `--token-file` | the plugin's | With `--server-url`: the file whose first line is the machine's token |
| `--dev-root`, `--no-dev-root` | — | With `--server-url`: the plugin's `dev_root`, or that it has none; asked for when a folder has no usable remote |
| `--project` | each log's own | With `--server-url`: the folder of the project every file of the run is of |

A store the memory service has written is refused, by the sign `consolidate` uses (below). The report is one line per
file that adds something or was left out, then the sums; `--format json` gives `{"dry_run", "totals", "files"}`, with the
memories and, on a dry run, a sample of the events. Exit code 1 when memories still wait for their vectors: they are
stored, and the command to run again is printed.

With `--server-url` the files go one at a time to [`POST /backfill/uploads`](mcp-server.md#backfill-uploads), a dry run and
then the write of what it showed; no proxy and no redirect is followed. [Into a
server](../usage/bootstrapping-sessions.md#into-a-server) says which project a log goes to. A busy server is asked again
for a minute, and a store that changed between the two gets a new dry run, three times at most. The JSON holds, for each
file, `outcome`: `answered` with the server's `report`, `left_out` with `why` and `cwd`, or `refused` with `why`. Exit code
1 when the run stopped before its last file; what was written is kept.

#### `prune` — Expire Decayed Facts

```bash
memory-engine-cli prune
memory-engine-cli --format json prune --min-importance 0.2 --half-life-override episodic=30
```

Expires (never deletes) every fact whose decayed importance falls below `--min-importance`, scored with the Ebbinghaus
policy of the decay prune. Flags, each defaulting to `PrunePolicy::default()`: `--half-life-days`,
`--min-importance` (in [0, 1]), `--recency-weight`, `--frequency-weight`, `--graph-degree-weight`,
`--base-importance-weight`, and the repeatable `--half-life-override TYPE=DAYS`. An invalid policy is refused before
the store is opened. Pinned facts and the decay-exempt types (Semantic and Procedural by default, so every memory the
MCP `remember` tool stores) are never pruned. Output: `expired N of M facts evaluated`, `{"facts_expired":N,"facts_evaluated":M}`
or `facts_expired=N` / `facts_evaluated=M`. It writes the store, so it takes the store lock: stop the server first.
Pruning is never the model's (ADR-0020 §8).

#### `index-prompts [--dry-run]` — Keep the Prompts Already Stored

```bash
memory-engine-cli index-prompts --dry-run
memory-engine-cli index-prompts
```

The server keeps a prompt for `recall` when it stores the prompt's event ([the prompts of past sessions](mcp-server.md#the-prompts-of-past-sessions)). A store
written by a release before that holds its prompts as events only. `index-prompts` walks those events once, with the
server stopped, and keeps the ones a live prompt's rule keeps: a main agent's prompt, of a project, that says something
by itself.

**The dry run takes the store lock too:** beside a running server it is refused like the write, so that its counts are
those of the write that follows. It writes nothing, so it does not migrate a store from an older schema either: it
refuses it and names `migrate`, which the write would do by itself.

```text
redaction: built-in rules and 3 hidden names
2559 prompt events without a row: would keep 1884, skipped 675
  skipped: comment 107, markup 518, too_short 50
  opens: command 50, comment 107, plain 1884, tag agent-message 518
  size: under 20 130, under 200 1502, under 2000 880, under 8000 27, 8000 or more 20
  source: lifecycle 2559
  blocks that name no memory: 2, of which 0 match no stored prompt
  about 1100 kB of text to store and index, and 1884 vectors for the server to make
```

- **No text.** Every format prints counts: the events walked, the prompts kept, the others by reason (`blocked`: a
  forget or an erasure blocks the text; `no_text`; `malformed`: the payload is no JSON; `root_scope`; `incomplete`: no
  machine or no session; `empty`, `comment`, `markup`, `continuation`, `too_short`: the keeping rule), by how they open, by size and by
  source. `--format plain` prints `events=`, `kept=`, `bytes=`, then `skipped.<reason>=`, `opens.<kind>=`,
  `size.<bucket>=` and `source.<name>=`; `--format json` prints the same counts as one object.
- **Redacted again.** Each text is redacted with today's rules and the [author denylist](redaction.md), loaded as
  `bootstrap` loads it. No list, or an empty one, is normal. A list that is named and cannot be read stops the run
  before the store is opened.
- **Nothing comes back.** A text that a forget or an erasure blocks is skipped, so a prompt forgotten or erased before
  the run stays out. The block is looked up for the text as it is kept today and as the event's stored text gave it,
  so a name listed since does not lift it. A block made under redaction rules older than the stored event's is not
  found, and its prompt would come back. **The report counts what could be such a case:** `blocks that name no memory:
  N, of which M match no stored prompt` (`blocks=` and `unmatched_blocks=`), in a dry run too. A block that names no
  memory is a prompt's, or a forgotten memory's once that memory was erased; the store cannot tell which. One that
  matches no prompt is harmless when it was a memory's. **If M is not 0, find out why before the run that writes.**
  **M at 0 is no proof:** a block is matched by any prompt of its text, not only by the one it was made for.
- **Once.** A run that is stopped continues when it is run again, and a second run keeps nothing new. Each run walks
  the events that have no row: those it skipped before are counted again, and a prompt whose block was lifted by
  `unforget` is kept by the next run.
- **Counts of the redacted text.** How a text opens and its size are counted after redaction, and a tag is named only
  when it is one a harness writes (`agent-message`, `system-reminder`, `pasted_content`, ...); an editor's block is
  `tag ide` and any other is `tag other`. So no word a person typed is in a count's label.
- **Vectors come afterwards.** The command stores the texts and their full-text index, so words find them at once. The
  running server then makes their vectors in the background, memories first
  ([embedding queue](mcp-server.md#embedding-queue)).
- A store that records no embedding dimension (it holds no memory) is refused.

#### `unforget <id>` — Reverse a Forget

```bash
memory-engine-cli unforget 412
memory-engine-cli unforget -9120   # a prompt
```

The model's `forget` retracts a memory behind a tombstone and never deletes it (#1023); only this command reverses it.
It restores every fact that forget retracted (the named one and the identical copies it took with it) to the
`t_expired`/`t_invalid` it had before, drops their tombstones and appends an `unforget` maintenance record. A copy
erased since then keeps its block. Output, one line per restored fact: `unforgot fact 412: back in recall`, or
`…: still out of recall (it was expired or invalid before the forget)`; `{"restored":[{"fact_id":412,"active":true}]}`;
`fact_id=412 active=true`. A fact that is not forgotten, or does not exist, exits 1. The restored facts are compared
for duplicates again at the next `consolidate`. It writes the store, so it takes the store lock: stop the server first.

To find what to unforget: `dump events` lists the forget call records (`"tool":"forget"`), `explain <id>` shows a
fact's forget and its reason, then `unforget <id>`.

**A prompt's forget** (#1339) is reversed by the prompt's negative ID, as `recall` showed it and as the forget's call
record keeps it under `prompt_ids`: `memory-engine-cli unforget -9120`. It removes the tombstone that names that prompt,
and no other: the prompts of its text show again, unless a memory's forget or an erasure still blocks the text, which
it says. Output: `unforgot prompt -9120: back in recall`, or `…: still out of recall (another forget or an erasure
blocks its text)`; `{"restored":[{"prompt_id":-9120,"active":true}]}`; `prompt_id=-9120 active=true`. A prompt that no
forget names (another prompt of the same text may have been the one forgotten), or a number that names no prompt,
exits 1. Forgetting a memory hides the prompts of exactly its text; `unforget` on that memory shows them again.

#### `erase --fact <id>… [--with-receipt] | --machine <name> | --prompt <id> [--dry-run]` — Delete for Good

```bash
memory-engine-cli erase --fact 412
memory-engine-cli erase --dry-run --fact 412 --fact 413 --fact 420
memory-engine-cli erase --fact 412 --with-receipt
memory-engine-cli --format json erase --machine smoke
memory-engine-cli erase --prompt -9120
```

The one operation that deletes (ADR-0020 §8, #1023). Exactly one kind of target:

- `--fact <id>`, repeatable (#1204): the facts, in one transaction with one purge, however many (the purge rewrites
  the whole store, so it is the cost of a run on a large store: put every fact in the same run). Their events stay, so a `remember`'s call record still links to it: the `erase` maintenance
  record lists each erased fact with its surviving source event (`linked`). A table report adds an
  `erased facts: [...]` line (the facts asked for and what was derived from them); `copies left` covers all of them.
  An id that names no fact is not an error before the write: the others are erased, the store is purged, and the run
  exits 1 with `facts 98, 99 not found; purged` (it does not refuse the whole run first, so the retry that a failed purge
  prints, the same arguments, still purges).
  With `--with-receipt` (#1188) each fact's import receipt goes too, and the event it names unless a fact that is kept
  names it, so sending the file again creates the memory again (`docs/backfill.md`, *Undo*). The run is refused whole,
  with nothing erased or purged and the ids named, when one of the facts has no such receipt (a `remember`, an
  `add-fact`, a session's memory, live or imported) or when a forget blocks its text.
- `--machine <name>` (a lowercase DNS label): the facts whose `metadata.machine` is the name or that sit in the
  `unscoped:<name>` bucket or below it, user-level facts it stamped included; the events whose top-level
  `payload.machine` is the name or that sit there; the facts built on those events; the bucket's activities, and the
  session checkpoints whose `scope_path` is the bucket or below it (a checkpoint with no `scope_path`, or an activity
  of its sessions filed elsewhere, is not taken: neither carries a machine). It also takes what the lifecycle route
  captured for the machine (#1025): its receipts, counted apart as `receipts` (events it stored) and `quarantined`
  (bodies it could not parse), its `segments`, its recall log (#1029: `injections`, the session starts it was read for, and `uptake`, the links from its completed stops to them), and the activities of its captured tool calls, which sit in a project
  scope the bucket rule does not reach. The captured events and memories go with it through `payload.machine`,
  `metadata.machine` and their source events. The same holds for what the machine's backfill uploads imported (#1026):
  their events, memories, activities, receipts and segments name the machine where these rules look, so they go too,
  even when the machine's name is in the author denylist, which never redacts an identifier. The MCP server's call
  records and `remember` memories keep the machine's name as its token file writes it, however random it looks
  (#1136), so a record or memory filed outside the bucket (a user-level `remember`) goes too.

Both also take every wisdom fact derived from a taken fact, the summaries naming one, the activities that promoted
one, every incident edge, and the embedding queue's last error and pause error when a taken fact's attempt left them
(an embedder may echo its input; their times stay, and so does a pause), in one transaction. A forgotten fact's
tombstone keeps its hash and loses its reason, so the content stays blocked from re-import; an erased fact that was
never forgotten can come back from a source that still holds it. Expired facts a taken fact had replaced are listed as `orphaned` and stay expired; facts left with the
same content are listed as `copies`. `--dry-run` reports what the same arguments would delete (for either target, `would erase: …`) and keeps it: the
transaction rolls back, no purge runs and the store file is left byte for byte as it was (a store that needs `migrate` is refused, not migrated, and the
snapshot sidecar is not rewritten; the open itself is any writable command's, so a store missing its pre-epoch
`storage_epoch` row, or not in WAL mode, gets that one fix). It still takes the store lock and writes
through the store's write connection, so the server must be stopped; what it saves is the purge. An id that names
no fact makes it exit 1 (`fact 99 not found; dry run, nothing written`), so run it before the real one. Output: `erased: activities=0 checkpoints=0 edges=2 events=0 facts=1 injections=0 prompts=0 quarantined=0 receipts=0 segments=0 summaries=0 uptake=0`
(every kind, so a new table needs no CLI change) and the copies and orphans when there are any; the JSON report; or one
`kind=N` per line (`dry_run=true` first under `--dry-run`), followed for `--fact` by `erased_facts=1,2` and `copies=4`.

After the commit, `VACUUM` and a truncating WAL checkpoint remove the deleted rows' earlier copies from the store's
files (a forget or any later update leaves them in free pages), and the store's snapshot sidecar (`<db>.snapshot`: the
graph, and the vector index when it is built) is removed before an erasure that takes a fact commits, and rebuilt
from the store at the next close or open. `VACUUM` takes time and up to about twice the store's size in free disk. When the
purge does not complete (a full disk, a reader holding the WAL), the rows are gone, the command exits 1 with
`erased, not purged: <cause>` and the exact command to run again: an erasure whose target is already gone deletes
nothing, records nothing and still purges. An `erase --fact` that finds nothing exits 1 with `fact N not found; purged`.
An erasure whose record would exceed the event limit is refused whole; erase fewer facts, or by fact, then.

`--prompt <id>` takes one [kept prompt](mcp-server.md#the-prompts-of-past-sessions) out of recall for good (#1339), by
its ID, which is negative: its event's row, negated. It deletes the prompt's row, with its full-text index entry, its
vector and any error kept on it, and leaves a tombstone that names nothing, so no `unforget` brings the text back and a
later `index-prompts` skips it. **It does not delete the text.** The event keeps the prompt as it was captured, as a
memory's source event stays under `erase --fact`: `dump events` still shows it. Only `erase --machine` removes the text
from the log. Output: `erased: prompts=1`, then a line that says the text stays in its event (plain:
`text_kept_in_event=true`; the JSON report holds the counts alone); a prompt that is not kept exits 1 with
`prompt -9120 not found; purged`.
`erase --machine` counts the prompts it takes with their events as `prompts=N`.

On a store that holds events and no fact `erase --machine` deletes the machine's events and its `relane` records, and
`erase --fact` answers `fact N not found`; the store stays without a recorded dimension.

It does not reach backups (restic keeps older copies until its retention rotates them out), the `<db>.vN.bak`
migration backups, `.pak` archives, or a `-wal` file left by a crash between the commit and the checkpoint. It writes
the store, so it takes the store lock: stop the server first.

#### `relane --machine <name> --event-id <id>… (--lane <value> | --no-lane) --reason <text> --actor <label>` — Correct a Captured Lane

```bash
# A slug
memory-engine-cli relane --machine laptop --event-id 01J9ZQ --event-id 01J9ZR \
  --lane me-1215 --reason "lane file was stale" --actor michael
# A provisional label, quoted
memory-engine-cli relane --machine laptop --event-id 01J9ZS --lane '~ avatar stage' \
  --reason "agent had not named its lane yet" --actor michael
# The events had no lane
memory-engine-cli relane --machine laptop --event-id 01J9ZT --no-lane \
  --reason "a sibling session's lane leaked in" --actor michael
```

A captured event keeps the lane its client declared, and a wrong one is corrected by an appended `maintenance` record,
never by a model tool and never by rewriting the event (ADR-0021 §12, ADR-0001). The record names the machine, the
events (by row ID), the new lane or none, the reason and the actor. One run appends one record for the whole batch.

- **IDs.** `--event-id` is the delivery ID the machine gave the event, scoped to `--machine` (a lowercase DNS label):
  two machines may use the same ID. A repeated ID counts once. Every ID must name exactly one surviving capture of the
  machine, live or backfilled; otherwise the whole command is refused and writes nothing. After an erasure a missing
  target and an erased one cannot be told apart, and the error gives the position of the ID, never its value.
- **Lane.** `--lane` takes the decoded text: a slug (`[A-Za-z0-9_%][A-Za-z0-9_.%-]*`) or, for any other text, a provisional
  label (written with a leading `~` by convention, and never an Audience lane), at most 256 bytes, no control character. A lane
  that holds a machine token is refused. `--no-lane` gives the events no lane. Exactly one of the two is given.
- **Audit.** `--actor` is the operator's own label (an OS user may be a shared service identity, so none is guessed):
  it must be non-blank and unchanged by redaction, so it cannot hold a secret. `--reason` is redacted like any stored
  text, and the secrets it lost are counted in `status`.
- **Repeats.** When every named event already has the lane asked for, nothing is appended (`unchanged`), whatever
  reason or actor you give. Another correction in between makes the same command a change again.
- **Lock.** It takes the store lock before it reads, and keeps it from the check to the commit, so a running server
  or another maintenance command cannot interleave: stop the server first. A store from an older schema is refused with
  the instruction to run `migrate`; `relane` never migrates.

Output: `relaned 2 event(s): record 1412` or `unchanged: 2 event(s) already have that lane`;
`{"appended":true,"record":1412,"events":2}` (`"record":null` when unchanged); `appended=true`, `record=1412`,
`events=2`. The record is committed even if closing the store then fails, and the error says so.

What a reader sees (`MemoryEngine::effective_lane`) folds the records in log order over the captured lane: a later
record wins, an explicit clear wins over the capture, and a record that names a row stored after it, or another
machine's row, never applies. A tool call recorded by the MCP server has the lane its request carried, otherwise the
effective lane of the first tool event linked to it by order key (a cleared lane included), so correcting that tool
event corrects the call. `dump`, event replay and fact provenance still show the lane as captured: the correction is a
separate record. Since the capture of a tool event now stores its link to the call (`linked_call_event`, ADR-0020 §8),
a correction of an earlier event copies the receipt-only links of the calls it affects into its record, so replaying
the event rows alone, or restoring a snapshot that holds the record, gives the same answers. A link lost before a
correction (an old event-only export) cannot be recovered. A snapshot taken before the correction does not hold it,
and a reader older than this release reports the captured lane. `erase --machine` deletes the machine's records with
its events.

#### `dump [facts|events|all]` — Debug Listing

```bash
memory-engine-cli dump facts --limit 20
memory-engine-cli dump events --limit 50
memory-engine-cli --format json dump all    # single JSON object: {"facts": [...], "events": [...]}
```

Lists active facts and/or events to stdout. Useful for quick debugging; on a store that holds events and no fact the fact
list is empty and the event list is what the store holds. `--format json dump all` emits a single valid JSON document.

#### `consolidate --backend {dream-cycle|llm}` — Run a Dream Cycle

```bash
# Deterministic, zero-LLM backend (default)
memory-engine-cli --format json consolidate --backend dream-cycle

# LLM backend (Ollama): the proposer decides merges, the embedder embeds summaries
memory-engine-cli --format json consolidate \
  --backend llm \
  --llm-url http://localhost:11434/api/generate --llm-model gemma4:26b \
  --embed-url http://localhost:11434/v1/embeddings --embed-model nomic-embed-text
```

**For embedded stores only.** The command reads the whole store and applies its report at once,
retirements included. On the memory service's store that would mix the memories of different
projects, so a store the service has written is refused, before a migration or a model call (#1277).
The sign is an event of source `mcp` or a row in `lifecycle_receipts`, not the scope labels; a program
that writes through the library's capture API (`record_lifecycle_event`, `import_backfill`) counts as
the service. A store that `bootstrap` filled does not: each event it stores names it as its client.

Opens the database **writable**, runs the chosen consolidation backend through the
#209 caller-write guard (`run_dream_cycle_guarded`), applies the resulting report, and
prints a machine-readable JSON result:

```json
{
  "backend": "llm",
  "outcome": "ran", // or "skipped" (the guard deferred this run)
  "skip_reason": null,
  "applied": {
    "synthesized": 1,
    "promoted": 0,
    "...": "the ApplyResult deltas"
  },
  "elapsed_ms": 812,
  "llm": { "llm_calls": 1, "eval_count": 40, "prompt_eval_count": 15 } // null for dream-cycle
}
```

The `--backend llm` path requires all four `--llm-*` / `--embed-*` flags (the LLM backend
embeds its own summaries). The embedder flags (`--embed-model`, `--embed-provider`, the MRL
and served-artifact flags) must name the identity the store records: it is checked read-only
before the store opens, so a refused run neither migrates the store nor calls the LLM, and a
mismatch exits 1 with `embedding identity check failed` and no JSON (#1062, #1132). A store that records no identity yet (for example, every fact still waits for its vector) passes
that check; the apply then refuses the summaries (#613), after the LLM calls, and the JSON says
`failed`. The #209 guard defers a cycle that follows a caller write; the command retries a
deferred cycle up to 8 times in one invocation, so one call runs, and it reports
`"outcome": "skipped"` only when a concurrent writer keeps it deferred. This is the
subprocess seam the efficiency×quality benchmark drives — see
[Dream Cycle: pluggable backends](../advanced/dream-cycle.md#pluggable-backends-llmdreamcycle-554).

### Output Formats

| Format  | Flag             | Use Case                              |
| ------- | ---------------- | ------------------------------------- |
| `table` | `--format table` | Default. Human-readable aligned table |
| `json`  | `--format json`  | Machine-readable, pipe to `jq`        |
| `plain` | `--format plain` | One value per line, scriptable        |

### Architecture

The CLI is a workspace member crate (`memory-engine-cli/`). Its inspection commands have no LLM dependencies; only the optional `consolidate --backend llm` path pulls in `memory-engine-embed` for the HTTP proposer + embedder. Each subcommand is a thin module in `src/commands/` that:

1. Opens the engine (probing `embed_dim` from the store): `db::open_engine()` for a read-only command, which
   never takes the store lock and never migrates; `db::open_engine_writable()` for a command that writes, which takes
   the store lock first and sets `backup_dir` next to the database so a schema migration backs it up
2. Calls the library's API
3. Formats output according to `--format`

`schema`, `migrate --check` and `status` build no engine: they read the store through one read-only connection. `nightly`
opens no store at all: it is an HTTP call to the server.

### Known Limitations

- **`query` is FTS-only without an embedder**: with no `--embed-url`/`--embed-model` the `query` subcommand does FTS5 text matching only. Supplying the embedder flags (#619) enables hybrid FTS + vector search via `embed_query`.
- **`dump --limit` pushes SQL LIMIT**: `list_active_facts(Some(n))` adds a `LIMIT` clause to avoid materializing the full corpus.
