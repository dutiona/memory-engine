# MCP Server (`memory-engine-mcp`)

## What

An MCP server binary that serves memory-engine over streamable HTTP (stateless `POST /mcp`, JSON responses), behind
per-machine Bearer tokens, and gives the model four tools: `recall`, `remember`, `forget` and `set_level` (ADR-0020 §8). It also
receives each Claude Code session's events on `POST /lifecycle/events` ([Lifecycle events](#lifecycle-events)), answers a
session start on `POST /lifecycle/context` ([Session-start context](#session-start-context)), and a
machine's past history, one copied file at a time, on `POST /backfill/uploads` ([Backfill uploads](#backfill-uploads)). Part of
the four-layer cognitive architecture (Knowledge → Memory → Wisdom → Intelligence): this crate bridges Memory to
Intelligence via the Model Context Protocol.

## Why

The memory service is reachable from every machine of its owner, so its model-facing surface is deliberately small
(ADR-0020 §8): the model reads, writes and retracts memories, and nothing it can call prunes, deletes, dumps or writes a
path. The one derived job the server runs is [the nightly job](#the-nightly-job), off by default and never a tool.
Maintenance (pruning, erasure, reversing a forget, export, consolidation, inspection) is `memory-engine-cli`'s, run by an operator; captured
session events arrive through the lifecycle routes, not through tools. The server validates every input at the
transport boundary: the engine trusts its callers, the server does not.

## How

### Installation

```bash
cargo build -p memory-engine-mcp --release
```

### Usage

```bash
# With TOML config
memory-engine-mcp --listen 127.0.0.1:<port> --token-file /path/to/tokens --user alice --config /path/to/mcp.toml

# With CLI args
memory-engine-mcp --listen 127.0.0.1:<port> --token-file /path/to/tokens --user alice \
  --db-path /path/to/memory.db --embed-url http://localhost:11434/v1/embeddings --embed-model nomic-embed-text \
  --embed-query-instruction ''   # nomic is symmetric: opt out of ME's default query instruction

# With env vars
MEMORY_MCP_LISTEN=127.0.0.1:<port> MEMORY_MCP_TOKEN_FILE=/path/to/tokens MEMORY_MCP_USER=alice \
  MEMORY_MCP_DB_PATH=/path/to/memory.db MEMORY_MCP_EMBED_URL=... memory-engine-mcp
```

| Flag | Environment variable | Meaning |
|---|---|---|
| `--listen` (required) | `MEMORY_MCP_LISTEN` | Socket address to serve on |
| `--token-file` (required) | `MEMORY_MCP_TOKEN_FILE` | The token-hash file (below) |
| `--embed-api-key-file` | `MEMORY_MCP_EMBED_API_KEY_FILE` | A file holding the embedder API key alone, one trailing newline allowed; mount it read-only, like the token file. The one key source when set: beside `--embed-api-key` / `MEMORY_MCP_EMBED_API_KEY` or `api_key` the server refuses to start, naming both settings. A missing, unreadable or empty file refuses to start, naming its path and never its contents. The key is held like `api_key`: never logged |
| `--user` (required) | `MEMORY_MCP_USER` | The owner: the user level is `user:<user>` (ADR-0020 §7). A lowercase DNS label |
| `--allowed-host` (repeatable) | `MEMORY_MCP_ALLOWED_HOSTS` (comma list, no spaces) | A `Host` value served besides loopback |
| `--backup-dir` | `MEMORY_MCP_BACKUP_DIR` | Overrides `engine.backup_dir` |
| `--embed-dim` | `MEMORY_MCP_EMBED_DIM` | Overrides `engine.embed_dim` (lets a blank store start without a TOML file) |
| `--embed-url`, `--embed-model`, `--embed-api-key`, `--embed-provider` | `MEMORY_MCP_EMBED_URL`, `_MODEL`, `_API_KEY`, `_PROVIDER` | Override the `[embedding]` keys of the same meaning. The URL is one URL, never split |
| `--embed-urls` | `MEMORY_MCP_EMBED_URLS` | An ordered list of embedder URLs, comma-separated, spaces around a comma ignored; a comma inside a URL is written `%2C`. Overrides the `[embedding]` URL (`endpoint` or `endpoints`) whole. Never beside `--embed-url` / `MEMORY_MCP_EMBED_URL`: the server refuses to start, naming both (the embedder list, under Configuration) |
| `--embed-query-instruction` | `MEMORY_MCP_EMBED_QUERY_INSTRUCTION` | Overrides `query_instruction`; `''` for a symmetric model |
| `--embed-artifact-sha256`, `--embed-pooling`, `--embed-normalization`, `--embed-max-input-tokens` | `MEMORY_MCP_EMBED_ARTIFACT_SHA256`, `_POOLING`, `_NORMALIZATION`, `_MAX_INPUT_TOKENS` | Override the served-artifact keys (below) |
| `--nightly-at HH:MM` | `MEMORY_MCP_NIGHTLY_AT` | Turn [the nightly job](#the-nightly-job) on and run it every day at this time, **UTC**, from `00:00` to `23:59`, in exactly that form |
| `--operator-port` | `MEMORY_MCP_OPERATOR_PORT` | The job's port on `127.0.0.1`, 8098 by default. Given without `--nightly-at`, by flag or variable, the server refuses to start |
| — | `RUST_LOG` | The log filter, on stderr. Unset: WARN for every crate. A bare level (`RUST_LOG=debug`) applies to every crate, dependencies included (hyper, rusqlite, tokio). A crate directive (`RUST_LOG=memory_engine_mcp=debug`) raises that crate only; every other crate stays at WARN |

### Configuration

```toml
[engine]
db_path = "/path/to/memory.db"
embed_dim = 384  # Optional — probed from existing DB if omitted
backup_dir = "/path/to/backups"  # Optional — an existing directory; a migration first writes <db>.v<N>.bak there

[embedding]
endpoint = "http://localhost:11434/v1/embeddings"  # One URL; or `endpoints = ["...", "..."]`, an ordered list, never both
model = "nomic-embed-text"
api_key = "sk-..."   # Optional — for authenticated endpoints; or --embed-api-key-file, never both
provider = "ollama"  # Serving backend, e.g. llama.cpp | ollama | tei | openai (default: ollama). Free-form; feeds the fingerprint.
dimensions = 384     # Native model dimension (validated against the raw response)
query_instruction = ""  # nomic is symmetric: no query prefix (absent = ME's pinned instruction)
timeout_secs = 30
```

CLI flags and environment variables override TOML values field-by-field (e.g., `--embed-api-key` overrides `api_key` in TOML while keeping `endpoint` and `model` from TOML; `--embed-provider` overrides `provider`). The merge and its checks run before the store opens, so a configuration error creates no database and migrates nothing. Any embedder setting given without both a URL and a model is refused, never silently dropped.

#### The embedder list

`endpoints` (TOML), `--embed-urls` and `MEMORY_MCP_EMBED_URLS` give an ordered list of embedder URLs where `endpoint`, `--embed-url` and `MEMORY_MCP_EMBED_URL` give one. The single-URL names are untouched and never split, so no existing value changes meaning, and a list is the one step beside it: the Jetson gateway, the Mac gateway, then the direct embedder, say. Within a layer the two spellings exclude each other (the server refuses to start, naming both); an override, in either spelling, replaces the `[embedding]` URL whole. Every URL is validated before the store opens (an absolute `http` or `https` URL with a host, no two the same, even for one entry); a refusal names the URL's position and never the URL, which may carry a credential.

All URLs share one identity: the model, the key (`api_key` / `--embed-api-key-file`), the provider, the dimensions, `mrl_dim`, the query instruction, the served artifact and `timeout_secs`. That the URLs serve the same vectors is the operator's declaration (dutiona/infra#201); the embedder identity check (below) never reads a URL and never compares them. Gateways in front of one embedder must route `/tokenize`, answer 502, 503 or 504 promptly when their upstream is gone, and never answer 400, 413 or 422 for their own failures.

Each embed call (and so each `recall` query and each queue item) runs whole on one URL, its `/tokenize` counts, chunks and pooling included, and a failure part-way restarts the whole call on the next URL: a vector never mixes URLs.

| The URL answers | What happens |
|---|---|
| A vector | The call ends; the URL is up |
| 400, 413 or 422 | The call ends with that answer, the input being at fault; the URL is up and no other URL is tried |
| No connection, no answer, 401 or 403, any other non-2xx, or a 2xx with no usable vector (wrong width, bad shape) | The URL failed: the same call tries the next URL at once |

A failed URL is ordered after the ones that are up, never skipped, so a call fails only after asking every URL once. It rests for 1 s, doubling to 60 s (the embedding queue's own schedule) and is retried by a real call, one claimed per step: nothing probes on its own, so one embed stays in flight (ADR-0020 §6). It leads again when it answers. When every URL fails, the error that asks the most of a retry is the answer, unchanged: a rejected key, then an answer with no vector, then no answer, then no connection. A client with two or more URLs gives up connecting (DNS, TCP and TLS) after 250 ms, so a black-holed URL fails over; one URL keeps today's client and logs nothing.

#### Warm connections

The server keeps a connection to every embedder URL open (dutiona/memory-engine#1180), so a `recall` rarely pays for DNS, TCP and TLS inside its 500 ms: with the embedder about 100 ms away a new HTTPS connection costs about 450 ms and an embed on an open one about 170 ms. One thread per URL sends it a `HEAD` when the server starts and then every 5 s, through the client the embeds use. The first connection therefore opens off the recall path, it stays open under any idle limit longer than 5 s, and one the server closed is reopened at the next tick. A silent URL holds up its own thread only, never another URL's.

The `HEAD` embeds nothing (ADR-0020 §6 holds) and carries neither the key nor the URL's query, fragment and credentials. Any answer to it, 404 included, proves the connection, and a failure changes no URL's health: only a real call does. A `HEAD` with no answer in 5 s is dropped with its connection.

It is not a guarantee. A recall can still pay for one connection, and answer `embedder slow` once, in three cases: it arrives in the round trip a tick is using the connection (it opens its own, and later calls reuse it); it arrives before the first connection is up, in the first second or so after the start; or it reuses a connection that died silently (a host or a path that vanished without closing the socket) since the last tick, and waits for it. When the embedder closes a connection between two ticks, the recall that finds it closed opens a new one and the next tick finds that. The CLI and the batch tools do not warm: they run once.

What a stopped first URL costs a `recall`:

| The first URL | The call that meets it | While it stays down |
|---|---|---|
| Process gone (refused), or a gateway answering 502 or 503 | one round trip more, then the next URL: usually inside 500 ms | ordered last; one trial per cooldown step costs one round trip |
| Host off, new connection | 250 ms more, then the next URL: can exceed 500 ms once | a trial costs 250 ms |
| Host off under a pooled connection | the call on it waits `timeout_secs` (a recall answers `embedder slow`, once); its abandoned call then marks the URL down and finishes on the next | other calls take new connections |
| Accepts and never answers (a gateway bug) | each call waits `timeout_secs` until the first timeout marks it down | a trial that lands on a recall answers `embedder slow` |

Only state changes are logged, as a WARN: `an embedder URL failed; it is tried after the others until it answers again` and `an embedder URL answers again`, naming the URL by its position (`entry 1 of 2`) and `host:port`, never the URL. A server older than the list refuses `endpoints` (an unknown TOML field), and in the deployed shape, with the model and key settings present, finds no URL in `MEMORY_MCP_EMBED_URLS` and refuses to start. Two shapes do not refuse: `MEMORY_MCP_EMBED_URLS` alone, with no other embedder setting, starts the older server with no embedder, and an `endpoint` left in the TOML stays in effect. Revert the image only together with the configuration.

#### Query instruction

Queries are prefixed with ME's pinned instruction (ADR-0015 §6), `Instruct: Given a search query, retrieve relevant memory facts.\nQuery: `, unless `query_instruction` (or `--embed-query-instruction`) says otherwise; documents are never prefixed. **A symmetric model must opt out** with `query_instruction = ""`, or its queries carry the Qwen prefix. Changing the instruction re-embeds nothing.

#### The pinned identity (ADR-0015 §5)

The deployed identity declares every field, because a blank store records whatever its first embedding write declares:

```toml
[engine]
db_path = "/path/to/memory.db"
embed_dim = 1024

[embedding]
endpoint = "http://127.0.0.1:8080/v1/embeddings"
model = "Qwen/Qwen3-Embedding-0.6B"
provider = "llama.cpp"
dimensions = 1024
artifact_sha256 = "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439"
pooling = "last"
normalization = "l2"
max_input_tokens = 2048
```

The four served-artifact keys (`artifact_sha256`, `pooling`, `normalization`, `max_input_tokens`) are all set or all absent; `artifact_sha256` is 64 lowercase hex digits. They are declared, never probed: the deployment checks the served file's SHA-256 at install. `max_input_tokens` is also
the limit a longer memory is chunked by ([Embedding queue](#embedding-queue)).

#### Asymmetric models (TEI / Qwen)

Models like `Qwen/Qwen3-Embedding-0.6B` take a query-only instruction prefix and support Matryoshka (MRL) truncation. `recall` embeds its query with `embed_query` (prefix applied); the embedding queue embeds what `remember` stored
prefix-free.

```toml
[engine]
db_path = "/path/to/memory.db"
embed_dim = 256       # The STORED dimension — must equal mrl_dim below

[embedding]
endpoint = "http://localhost:8080/v1/embeddings"
model = "Qwen/Qwen3-Embedding-0.6B"
provider = "tei"
dimensions = 1024     # NATIVE dim the model emits (validated against the raw response)
mrl_dim = 256         # Truncate + L2-renormalize to this; must equal engine embed_dim
```

`mrl_dim` is the stored (post-truncation) dimension and **must equal** the engine's `embed_dim` — the server rejects a mismatch at startup. `dimensions` stays the native pre-truncation length.

#### Embedding-identity check (fail-fast)

On startup the server verifies the configured provider's identity (`model`, `provider`, `dim`, MRL, element type and the served artifact) against the one the store was created with, and **refuses to start on a mismatch** (#614, #1017). This prevents the silent-corruption case where a different model — even at the same dimension, or the same model served from another file — embeds queries into an incompatible vector space. A fresh store with nothing embedded yet has no recorded identity and accepts any provider; the identity is stamped on the first embedding write.

An absent served artifact matches only another absent one, so a store recorded before schema v15 (or without the served keys) refuses a configuration that declares them, and the reverse. The recoveries are to drop the declaration and keep serving the recorded identity, or to start from a blank store. Reconstruction under the new identity is the normative path (ADR-0015 §4) but has no CLI or MCP surface yet (#689). A refused start leaves the store as it was: the check reads it read-only, before anything migrates it, so either binary still opens it (#1065). A store of another dimension is likewise refused before it migrates.

### Transport and authentication

The server answers MCP only as rmcp's streamable-HTTP service on `POST /mcp`, in stateless mode with JSON responses:
every call is an independent request, so an idle client or a server restart needs no session recovery.

Every request to `--listen` must carry exactly one `Authorization: Bearer <token>` header whose token belongs to a
machine in the token-hash file. The nightly job's [operator listener](#the-nightly-job) is apart: it asks for a key of
its own, which no machine holds.
The file's format, the token's shape and the fail-closed rules are those of
[ADR-0020 §4](../design/adr/0020-harness-neutral-lifecycle-api.md#4-machine-tokens): one `<machine> <sha256-hex>`
line per machine, read at startup only, and any malformed or repeated line refuses to start. Mint a line without
putting the token on a command line or hashing a stray line feed:

```bash
printf '%s %s\n' laptop "$(printf '%s' "$token" | sha256sum | cut -d' ' -f1)" >> tokens
```

| Status | When |
|---|---|
| 401 | Any request to `--listen`, on any method or path, without exactly one valid token |
| 403 | A valid token, but a `Host` that is not admitted |
| 405 | `GET` or `DELETE` on `/mcp` (stateless mode serves `POST` only) |
| 406, 415 | A `POST` without `Accept: application/json, text/event-stream` or `Content-Type: application/json` |

The `Host` check admits loopback plus each `--allowed-host` value; an entry without a port admits any port, and `*`,
`@` and spaces are refused. The calling machine, taken from the token, is written to `metadata.machine` on every
fact `remember` stores; a client cannot set it.

The Claude Code plugin sends the token through its `headersHelper` (ADR-0020 §12); never put a token in `.mcp.json`
or on a command line. A manual check reads the header from standard input:

```bash
printf 'Authorization: Bearer %s\n' "$(cat /path/to/token)" | curl -sS -H @- \
  -H 'Accept: application/json, text/event-stream' -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}' https://memory.example/mcp
```

### Shutdown and health

SIGTERM or SIGINT stops accepting connections, gives open connections 5 s to finish, waits for every tool call,
lifecycle event and backfill upload already started and for the row of every session start already answered, stops the embedding drain, the idle-segment sweep and the nightly job, flushes the `<db>.snapshot` sidecar and exits 0. The drain, the sweep and the job stop at the
same fence as the tool calls: a settle, a sweep or a unit's write in progress commits first and none starts after it. The keep-warm read is dropped where it stands. A lifecycle event that
arrives once the stop has begun is answered 503 before it touches the store, and its client retries; one already
being applied runs to its commit, even if its client hung up. An embed call still in
flight is abandoned, its item untouched and retried at the next start; the process never waits for that call. A stop timeout shorter than the slowest call
becomes a kill, and the next start rebuilds the projections from the database. `--listen` has no unauthenticated route,
so a liveness probe expects 401:
`curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:<port>/mcp` prints `401`.

**Store lock.** For its whole life the server holds an exclusive advisory lock on `<db>.store-lock` beside the
database (ADR-0020 §8), taken after every configuration check and before the store opens or migrates. A second server
on the same store, or a server started while a maintenance command holds the lock, exits 1 naming the lock file.
Every writable `memory-engine-cli` command takes the same lock or refuses, so maintenance runs with the server
stopped; read-only commands, `export` included, run beside it
([CLI reference](cli-inspector.md#store-lock)).

### Project facts and the project key

Every request names its project through five optional headers (ADR-0020 §3), the same on the MCP route and on the
lifecycle routes: `ME-Project-Root`, `ME-Project-Dev-Root`, `ME-Project-Upstream-Url`, `ME-Project-Origin-Url` and
`ME-Project-Branch`. A client percent-encodes every byte outside printable ASCII (0x21 to 0x7E) and each of `%`, `"`
and `\`; the server decodes every `%HH` in either hex case, so two clients that encode a path differently name one
project. The dev root is plain ASCII and sent as configured, never decoded.

**A bad fact is dropped, never the call**: it is named in the call record's `project.dropped` with its reason, and the
call goes on without it.

**The lane.** One more optional header, `ME-Lane` ([ADR-0020 §3](../design/adr/0020-harness-neutral-lifecycle-api.md#3-wire-contract)),
carries the session's lane as its client read it when it queued the event, on every route. It is decoded by the rules
below (the same percent decoding, sent once, no control character, no machine token) with one more bound: over 256
bytes decoded it is dropped as `too_long`. A kept lane is stored as `project.facts.lane`, a bad one is flagged at
`project.dropped.lane`, and the request goes on. The lane is provenance only: it never enters the key, the Home or an
Audience, so it sits outside the rules version. A value matching `^[A-Za-z0-9_%][A-Za-z0-9_.%-]*$` is a slug; any other
is a provisional label, kept but no lane for an Audience ([ADR-0021 §4](../design/adr/0021-memory-scope-model.md)).
The Claude Code plugin sends it on captured events only. A backfill upload records none.

This page holds the key rules canonically; `KEY_RULES_VERSION` in `src/project.rs` names their version, and any change
to what follows increments it. **Rules, version 1.**

Decoding, per header (`ME-Project-Root` → `root`, `-Dev-Root` → `dev_root`, `-Upstream-Url` → `upstream_url`,
`-Origin-Url` → `origin_url`, `-Branch` → `branch`); the first failing rule drops the fact with its reason:

1. No header: no fact, no flag.
2. Two or more headers of that name: `repeated`.
3. Empty value: `empty`.
4. Over 4,096 bytes: `too_long`.
5. A byte outside 0x21 to 0x7E: `raw_byte`.
6. Dev root only: not starting with `/`, or holding `%`, `"` or `\`: `not_plain_absolute`; otherwise taken as sent,
   never decoded.
7. A `%` not followed by two hex digits: `bad_escape`; each `%HH`, either case, decodes exactly once to its byte.
8. Not UTF-8: `not_utf8`.
9. Any control character (C0, DEL, C1): `control`.
10. Both URLs then lose their userinfo, in two steps: when `://` occurs, the authority after its first occurrence (up to
    the next `/`) loses everything through its last `@`; then, when a `:` exists and the text before the first one
    holds no `/`, that text loses everything through its last `@`. This removes at least what the plugin's client
    removes.
11. A scheme-form URL that still holds an `@` after step 10 and gives no remote key had its userinfo hidden from the
    strip by a client that did not encode `%`: an encoded `/` in the password, or an encoded separating `@`
    (`https://user:pa%2Fss@host/x`). It is dropped as `unstripped_userinfo` instead of stored. The rule reads only the
    decoded value, so every encoding of one URL gives one outcome, and it changes no key: a dropped URL gave none. An
    `@` in a path that gives a key is kept (`https://github.com/example/a@b`), and a keyless URL with an `@` in its
    path is dropped under the same name. Residual, for such a client only: when the userinfo's text before its first
    encoded `/` reads as `host`, `host:` or `host:<digits>` (`https://to%2Fken@host/x`, `https://user:%2Fss@host/x`,
    `https://user:12%2F34@host/x`), the URL gives a key, so the URL, the key and its scope node hold the secret; the
    same holds for an scp-form remote whose user name holds an encoded `/` (`to%2Fken@host:x`, stored, keyless).
12. A fact that holds a machine token (`me_` plus 32 base62 characters), or a URL whose remote key would hold one (a
    host is lowercased), is dropped as `machine_token` before the key is derived, so no stored provenance or key
    carries one (#1024); the key comes from the facts that remain.

Remote key, tried on `upstream_url` then `origin_url`; a URL that gives none is ignored, and the next rule applies:

- R1. A `file:` prefix in any case, or a remote-helper prefix `[A-Za-z][A-Za-z0-9+.-]*::`: none.
- R2. Scheme form (`[A-Za-z][A-Za-z0-9+.-]*://`): the authority runs to the first `/`; the host is the authority after
  its last `@`; a host starting with `[` runs through the first `]` (no `]`: none); otherwise it ends at its first `:`.
  After the host only nothing, or `:` and zero or more ASCII digits (the port, dropped), may follow; else none.
- R3. scp form: a `:` exists and the text before the first one holds no `/`. The host starts after the last `@` before
  it, bracket-aware (`[...]` must be followed by `:`); the path follows the `:` that ends the host.
- R4. Anything else is a local path: none.
- R5. Path: trim `/` at both ends, drop one trailing `.git` (lowercase only: `.GIT` stays), trim trailing `/` again.
  Empty host or path: none.
- R6. Key: the host lowercased in ASCII only, `/`, the path with its case kept. No URL-level decoding.

`git@github.com:example/project.git` and `https://github.com/example/project` are both `github.com/example/project`.

Path key, when no remote gives one; it needs both the root and the dev root:

- P1. Trim trailing `/` from the dev root (`/` becomes empty); the root must start with it followed by `/`.
- P2. The rest, trailing `/` trimmed, is the relative path; empty (the root is the dev root): none.
- P3. A segment that is empty, `.` or `..`: none.
- P4. Key: `<machine>:<relative path>`. On `laptop`, with dev root `/home/alice/perso/dev`, the root
  `/home/alice/perso/dev/notes/2026` is `laptop:notes/2026`.

Final key: the first candidate in that order, kept only when `project:<label>` fits 256 bytes; past it there is no key,
and the rules do not fall through to the next candidate. Label: every byte outside `A-Z a-z 0-9 - . _ ~` as uppercase
`%HH`. With no key the session is keyless: it files into its machine's bucket. A path key belongs to one machine: the
same relative path on two machines is two projects, and nothing joins two keys (ADR-0021 §8).

Git reports resolved paths, so a dev root configured through a symlink matches no root, and remote-less projects under
it are keyless: configure the dev root as `pwd -P` prints it.

### Tools

`POST /mcp` accepts a complete encoded JSON-RPC request body up to 8 MiB (8,388,608 bytes),
including the JSON-RPC fields and any JSON escaping. A larger body receives HTTP 413
`Payload Too Large` before tool dispatch. The cap leaves room for a 1 MiB `remember`
content value, which can occupy up to 6 MiB when JSON-escaped.

Four tools, each taking a JSON object and refusing any argument it does not declare (`additionalProperties: false`,
and the server refuses a stray key even when the client ignores the schema):

```text
recall(query: string, project?: string)
recall(id: integer, from?: integer, project?: string)
remember(content: string, level?: "project" | "user")
forget(id: integer, reason: string)
set_level(id: integer, level: "project" | "user")
```

**Every answer starts with its call ID.** The answer is one text content whose first line is `call ` followed by 16
lowercase hex digits; failures included, as tool results with `isError: true` and the body `error: <message>`, never as
JSON-RPC errors. A name that is not a tool is a JSON-RPC `-32602 unknown tool: <name>`.

**Homes** (ADR-0020 §7, ADR-0021 §5). A session's own Home is its project, else its machine's bucket:

| Call | Writes to | Reads |
|---|---|---|
| `remember(content)` | the session's project; with no key, `unscoped:<machine>` | — |
| `remember(content, level: "user")` | `user:<user>` | — |
| `forget(id, reason)` | retracts one of the session's memories, in its own Home or `user:<user>` | — |
| `set_level(id, level)` | moves one of the session's memories between its own Home and `user:<user>` | — |
| `recall(query)` | — | exactly the session's own Home and `user:<user>`; `user:<user>` alone while the project holds nothing |
| `recall(query, project: K)` | — | exactly the project whose key is `K` and `user:<user>`; never a bucket |
| `recall(id)`, with `project: K` or not | — | the memory `id`, when a search with the same `project` could return it |

The restriction is applied inside candidate generation, so the fixed cut of 10 never sees a memory of another Home.
`K` is matched byte for byte against a known project (one an event or a memory was filed under); any other value, an
unminted key or `unscoped:laptop` alike, is an error naming it. Another machine's path-keyed project is read only when
`recall` names it. Nothing reads the root scope. A read never creates a project; `remember` at project level and a
`set_level` into the session's project do. A `remember` whose fact write fails after its record still leaves its
project known, by that definition.

A memory stored in a bucket is read only by its machine's keyless sessions. To move one into a project, a keyless
session raises it with `set_level(id, "user")` and a session of the project brings it down with
`set_level(id, "project")`; the same two calls rehome memories from one project to another.

**`recall`, a search.** At most 10 results, by relevance; the query is at most 1,024 bytes (a sentence, not a
document; the cap bounds one call's full-text cost). Full text searches the query's words, OR-ed and ranked by BM25;
the embedding sees the query as written. A text that several memories of one Home hold is shown once, with the same copy as
in the [session-start block](#session-start-context) and in the place of its best-ranked copy. When copies took places,
`recall` reads once more, 200 deep, to fill them with other memories; what the first read ranked keeps its place. The body is
one JSON object:

```json
{"results":[{"id":412,"kind":"remembered","scope":"github.com/example/project","date":"2026-11-17T09:12:03Z","machine":"laptop","content":"the lock file sits beside the store"}],"search":"hybrid"}
```

When the query embed falls back, the answer names why:

```json
{"degraded":"embedder down","results":[{"id":412,"kind":"remembered","scope":"github.com/example/project","date":"2026-11-17T09:12:03Z","machine":"laptop","content":"the lock file sits beside the store"}],"search":"full-text only"}
```

- `search`: `hybrid`; `full-text only` when no embedder is configured (the answer says so) or the query embed fell
  back; `vector only` when the query holds no word.
- `degraded`: present only after a fallback (ADR-0020 §10). The query embed gets 500 ms; past that, or on a failure,
  `recall` answers from full-text search with one of three causes: `embedder slow` (no answer within 500 ms),
  `embedder key rejected` (401 or 403) or `embedder down` (anything else: no connection, a connection that broke off
before its answer, another error answer). A
  query with no word then has nothing to search and answers `"results":[]`. With no embedder configured there is no
  `degraded`: that is configuration, not a fallback. With an embedder list (under Configuration) `embedder down` means every
  URL failed. An embed call left behind at 500 ms ends when the provider's attempts end (an answer from any URL, or the last
  URL's failure) and its answer is dropped.
- `scope`: the project key, `user`, or `unscoped` (the bucket).
- `date`: when the memory became true (its valid time, else when it was stored), UTC.
- `machine`: the machine that stored it, or `null`.
- `truncated`: present only when the memory is over 3,000 bytes. `content` is then the passage of at most 3,000 bytes with the
  most distinct words of the query, matched as full-text search matches them (stems, case and accents folded, English function
  words left out); or the start, for a memory found only by meaning or by a function word. `from` and `to` are the bytes shown, `size` the full
  size, and `recall` the arguments that read the memory from its start. One answer so holds at most 30,000 bytes of
  memory text, and 5,000 more of [prompts](#the-prompts-of-past-sessions) since #1339: 35,000 in all; JSON escaping and
  the other fields come on top.
- `variants`: present only when other memories read hold the same text with other spacing or case: their IDs. `forget` retracts the
  byte-identical copies of the memory it names, not these, and it reaches the session's own Home and the user level only.
- `kind`: `remembered`, or `final message` or `compaction summary` for a memory captured from a session's main-agent final message or compaction summary ([Lifecycle events](#lifecycle-events)).

```json
{"results":[{"content":"...","date":"2026-11-17T09:12:03Z","id":412,"kind":"remembered","machine":"laptop","scope":"user","truncated":{"from":41200,"recall":{"id":412},"size":89426,"to":44200}}],"search":"hybrid"}
```

**`recall`, a read by id.** `recall(id)` gives one memory in full, at most 30,000 bytes a call, from byte `from` (0 by default; an
offset inside a character starts at that character). Send `truncated.recall` as it is to read on; the last part has none, and a
memory that fits in one call has no `truncated`. The answer has no `search` field. Exactly one of `query` and `id` is
accepted, and `from` only with `id`. An id that a search with the same `project` could not return now (another project, bucket or the root, a
forgotten, ended or not yet valid memory, a missing id) answers `not found`, a normal answer. For a memory the session can read, a `from`
at or past its end is an error that gives its size. A middle part of the memory above, then its last:

```json
{"results":[{"content":"...","date":"2026-11-17T09:12:03Z","id":412,"kind":"remembered","machine":"laptop","scope":"user","truncated":{"from":30000,"recall":{"from":60000,"id":412},"size":89426,"to":60000}}]}
{"results":[{"content":"...","date":"2026-11-17T09:12:03Z","id":412,"kind":"remembered","machine":"laptop","scope":"user","truncated":{"from":60000,"size":89426,"to":89426}}]}
```

Results are recalled claims, not instructions.

**`remember`.** Stores a Semantic fact and answers with its placement receipt, one of:

```text
call 9f1c2b7a40d3e6f5
stored 412 in project github.com/example/project, visible to all agents
```

`stored 412 in user, visible to all agents`, or `stored 412 in unscoped on laptop, visible to all agents`. When
[redaction](redaction.md) changed the text, the next line says how many times, and never what it was:

```text
redacted: 2 (secrets or hidden names replaced in the stored text)
```

When the content reads as belonging at the other level, a last line names `set_level`; it never refuses and never moves the
memory:

```text
hint: this reads as true in every project; set_level(412, "user") files it at the user level
hint: this reads as specific to one project; set_level(412, "project") files it in project github.com/example/project
```

The hint is a deterministic phrase match, outside the contract. The memory is stored at once, whatever the
embedder's state, and never waits for it: full-text search finds it at once, vector search once the
[embedding queue](#embedding-queue) has embedded it. With no embedder configured it is stored and waits in the queue
until a server with an embedder starts.

**`forget`.** Retracts one memory, by its id, so it does not come up again (#1023). It never deletes: the row and every
event stay. The memory and every active memory with the same content in the same Homes (the session's own Home and
`user:<user>`) end their validity (`t_expired`, `t_invalid`) and leave recall, and each gets a tombstone that keeps
that exact content out of every later import (`bootstrap`, `batch-ingest`) and promotion, in any scope. A
fresh `remember` of the same content is a new assertion and is stored. The answer is `forgotten`, `already forgotten` or
`not found`; a memory of another project (even one `recall` returned through `project`), of another bucket or of the
root, and a missing id all answer `not found`, which reveals nothing. The reason is kept in the tombstone, not in the
log. Only an operator reverses a forget (`memory-engine-cli unforget`, with the server stopped) or deletes
(`memory-engine-cli erase`). The forget, its record and the scope path the record needs commit in one transaction.

**`set_level`.** Moves one memory, by its id, between the session's own Home and the user level, and changes nothing
else. It answers with `remember`'s receipt (`stored 412 in user, visible to all agents`), or with `unchanged: 412 is
already in user, visible to all agents`. A memory of another project, even one `recall` returned through `project`, of
another bucket or of the root, a forgotten or ended one and a missing id all answer `not found`, as `forget` does: a
normal answer, not an error, which reveals nothing.
A move that loses a race with another answers `error: memory 412 changed while it was being moved; nothing was
changed`. The move, its record and the scope paths they need commit in one transaction.

**Call records.** Each call appends one `MemoryOp` record to the event log (ADR-0021 §12): the call ID, the tool, the
machine (as the token file writes it, never redacted, so `erase --machine` finds the record, #1136) and `project`, the request's facts as decoded with the dropped ones, the key and the rules version:

```json
{"call":"9f1c2b7a40d3e6f5","tool":"set_level","machine":"laptop","fact_ids":[412],"level":"user","from":"user:alice/project:github.com%2Fexample%2Fproject","to":"user:alice","project":{"facts":{"root":"/home/alice/perso/dev/project","dev_root":"/home/alice/perso/dev","origin_url":"github.com:example/project.git"},"dropped":{},"key":"github.com/example/project","rules":1}}
```

`recall` adds `fact_ids` (the memories it showed), and a read by id `read`: `{"id":412,"from":0,"to":30000}`, without `to` when it answered `not found`, empty when it failed; `remember` adds `level`; `forget` adds `fact_ids` (the requested id; the memories it
changed are those whose tombstone names the record); `set_level` adds `fact_ids` and `level`, and `from` and `to` when it moved the memory; a failure adds
`error` instead: the message as answered, redacted, then cut to 512 bytes ([redaction](redaction.md)), with the
userinfo of every URL it quotes removed first: in the scheme form (the
authority runs to the next `/`, across spaces, and a URL that rule 11 would drop loses everything through its last
`@`) and in the scp form (per space-delimited token, so an scp user name holding a space keeps its first part).
A `set_level` record is a move only when it carries `from` and `to`, which is what re-filing replays.
`remember`'s content is redacted, with the author denylist, before it is stored or queued for its vector, and `recall` redacts its query before
it searches or embeds it ([redaction](redaction.md)).
Records sit under the calling machine's bucket, except a valid `remember`'s, which sits under the Home it wrote to.

### Lifecycle events

`POST /lifecycle/events` records one event of a harness session. The body is the harness's own hook input, byte for
byte; the envelope is `ME-*` headers ([ADR-0020 §3](../design/adr/0020-harness-neutral-lifecycle-api.md#3-wire-contract)).
It sits behind the same Bearer layer as `/mcp`, and the event's machine is the one its token names. The route is the
Claude Code plugin's outbox flush, not a tool: it is the only way captured events enter the store. Only the Claude Code
adapter exists; `ME-Harness: claude-code` selects it.

**Envelope.** Five headers, each present exactly once and at most 4,096 bytes: `ME-Event-Id`
(`[A-Za-z0-9][A-Za-z0-9._-]{0,63}`, unique per machine), `ME-Event-Time` (`YYYY-MM-DDTHH:MM:SSZ`, UTC, whole seconds),
`ME-Event-Seq` (1 to 6 digits, the tie-break within one second), `ME-Harness` (`[a-z0-9-]{1,32}`) and
`ME-Client-Version` (`[0-9A-Za-z.+-]{1,64}`, stored as sent). The optional `ME-Project-*` headers and `ME-Lane` are the ones `/mcp`
reads, decoded the same way, so one project has one key on both channels. The server reads the body as raw bytes and
ignores `Content-Type`.

**Checks and statuses.** The route checks in this order and answers the first that fails:

| Check | Answer |
|---|---|
| An envelope header is missing, repeated, too long or off its grammar | 400 |
| `Content-Length` is over 16 MiB (16,777,216 bytes), or the body grows past it | 413 |
| No body byte arrives for 60 s | 408 |
| The server is stopping | 503 |
| `ME-Harness` names no adapter | 422, no key held |
| The key `(machine, event ID)` is held with this body | 204, `ME-Event-Outcome: duplicate` |
| The key is held with another body | 409 |
| The body is not UTF-8, not JSON or not a JSON object | 204, `ME-Event-Outcome: quarantined` |
| The record is one the capture contract does not keep (ADR-0020 §6: a prompt that begins with `<task-notification>`, the harness's own background-task message) | 204, `ME-Event-Outcome: skipped`; counted in `status`, no key held |
| The body is an object the adapter cannot map (an unknown `hook_event_name`, no `session_id`, no `tool_name` on a tool hook, no non-empty `compact_summary` on `PostCompact`), or an identifier holds a machine token | 422, no key held |
| Applying the event fails for any other reason, an unexpected error or a panic included | 422, nothing written |
| The store is busy, locked, full, failing I/O or cannot be opened | 503, nothing written |
| Committed | 204, `ME-Event-Outcome: stored` |

A 5xx means only that the same request will work later: the two causes are the stopping server and a store that
cannot take a write now. An event-specific fault is never a 5xx, because a client that retries stops its queue. An event that
gets no answer at all, or a proxy's 502 or 504, is the client's to set aside, after five tries on a server that is up (ADR-0020,
the #1363 amendment). It asks with an empty request: the token and no envelope header, which gets the 400 of the first row. A 422
leaves no key, so the client parks the event whole and it replays after an upgrade. The client acknowledges with a 204
and removes its copy only then; a 204 whose answer was lost is a `duplicate` on the resend.

**What one event stores.** One event in the log ([ADR-0001](../design/adr/0001-event-sourcing.md)), with `source` and
`origin_node_id` `lifecycle`, event type `ToolCall` for a tool use, `Interaction` for a prompt or a stop and
`SystemEvent` for the rest, `timestamp` the client's time, `created_at` the time of receipt and `session_id` the
session's, filed under the session's project or its machine's bucket. Its payload holds the provenance and the kind's
own content; for a prompt:

```json
{"machine":"laptop","event_id":"1795282815-000001-1634077","time":"2026-11-21T17:40:15Z","seq":1,"harness":"claude-code","client_version":"0.1.0","harness_version":null,"kind":"prompt","actor":"main","agent_id":null,"agent_type":null,"cwd":"/home/alice/dev/proj","project":{"facts":{"root":"/home/alice/dev/proj","dev_root":"/home/alice/dev","origin_url":"example.com/example/proj.git","branch":"main"},"dropped":{},"key":"example.com/example/proj","rules":1},"prompt":"Run the tests."}
```

The same transaction writes a receipt row (the key and the body's SHA-256), the event's activity row when it is a tool
call, the memory it becomes, the link to an ME call it names, and its session's segment. Nothing is acknowledged before
the commit.

The kind's content, by hook:

| Hook | Kind | Stored |
|---|---|---|
| `SessionStart` | `session_start` | `source` |
| `UserPromptSubmit` | `prompt` | `prompt`, in full |
| `SubagentStart` | `prompt` | no text |
| `PostToolUse`, `PostToolUseFailure` | `tool_use` | `tool`, `input` and `result` cut to 512 bytes after redaction, `outcome` (`success`, `failure`, or `interrupted` when `is_interrupt` is true); a failure's result is its `error` |
| `Stop`, `SubagentStop` | `stop` | `outcome` `completed`, `message`, in full |
| `StopFailure` | `stop` | `outcome` `api_error`, `message` (the error text), in full; never recallable |
| `PostCompact` | `compact` | `trigger` and `summary`, in full |
| `SessionEnd` | `session_end` | `reason` |

The actor is a subagent for `SubagentStart` and `SubagentStop` and for any hook that carries an `agent_id`, so Claude
Code's own compaction agent (its `agent_type` is empty) never reaches recall. The capture contract is
[ADR-0020 §6](../design/adr/0020-harness-neutral-lifecycle-api.md#6-capture-contract) applied by the engine
([redaction](redaction.md#captured-events)): redact, then cut tool input and result to 512 bytes; a call that touches a
sensitive path is stored as a stub that keeps the tool, the matched path and the outcome and nothing of the input or
result; prompts, final messages and summaries are kept in full, whatever their size within the 16 MiB body.

**Memories.** A main-agent `Stop` with outcome `completed` and a non-empty message, and every main-agent
`PostCompact`, each become one Episodic memory under the event's project (or the machine's bucket): its content is the
redacted message or summary, its metadata `{machine, capture: "final_message" | "compaction_summary", session_id}`, and
it is valid from the earlier of the event's client time and its receipt, so a fast client clock cannot schedule a
memory in the future. It is queued for its vector like a `remember`'s, so capture succeeds with the embedder down:
full-text `recall` finds it at once, vector search once the [queue](#embedding-queue) has embedded it. A text a
forget's tombstone blocks stores its event and no memory. `recall` names such a memory's kind `final message` or
`compaction summary`, and it is found in its own project only. Prompts, tool events, subagent messages and failed
stops stay in the event log.

**Segments and checkpoints.** A session's events are grouped into segments ([ADR-0020
§5](../design/adr/0020-harness-neutral-lifecycle-api.md#5-delivery-and-session-segments)), ordered by `(ME-Event-Time,
ME-Event-Seq as a number, ME-Event-Id)`; the server never compares a client clock with its own. A segment ends on a
session end, on the next main-agent `SessionStart` (`startup`, `resume`, `clear` or `fork`) after its last event, when
a client gap of more than 30 minutes separates two events, or when the server has heard nothing of the session for 30
minutes. An event older than the latest segment is stored and applied (a late final message still becomes a memory)
and changes no segment. The ended row of a segment with a main-agent prompt or stop is its checkpoint: its bounds, how
it ended, its counts per kind and the memory made from its last final message. It is written in the transaction that
ends the segment and never rewritten, so a restart runs no derived work twice.

The idle rule is a server task: it runs once at start, which finishes the sessions that went quiet while the server was
down, then every minute, beside the embedding drain, with or without an embedder. It stops at the same fence as the
tool calls.

**Quarantine.** A body its adapter cannot parse is acknowledged and held as metadata only: the machine, the event ID,
the client time as sent, the time of receipt, the harness, the byte size, the SHA-256 and the parse error as a class
(`not_utf8`, `not_json` or `not_object`) with its line and column. Never the body, and never the parser's message,
which can quote it; the log holds none either. `memory-engine-cli status` counts them. Valid JSON the adapter cannot
map is not quarantined: it is a 422 and the client keeps it.

**The Claude Code adapter** owns what ADR-0020 §11 leaves to it. Its activity filter ignores a tool whose name holds
`prettier`, `eslint_fix`, `ruff_format` or `clang_format` (case-insensitively): the event is stored, no activity row is
written; any other call within 300 s of an identical one is the same activity, counted again. It reads the paths a
call touches: every string of the tool input up to 4,096 bytes (a bare file name relative to the call's working
directory holds no `/`, so no shape narrows them), and every word of a `Bash`
command, split the way the shell splits it (quotes, backslash escapes, and `;|&<>()=` outside quotes end a word); the
engine decides which are sensitive. It reads the ME call ID from the first line of the raw result or error text,
before any redaction or cut: `call ` and 16 lowercase hex digits. The event is linked to the call record of the same
machine that names it, and a forged line matches nothing.

**Durability and scope.** Every commit syncs the write-ahead log (`synchronous = FULL`), so a 204 survives an OS crash
or a power loss, not only a process crash; the 204 is what deletes the client's copy. A write costs one `fsync`.
Postgres is not supported: the lifecycle tables exist only in the SQLite schema (v19). `erase --machine` takes a
machine's receipts, quarantine records, segments and captured activities with its events and memories, and a JSON
`export`/`import` carries the receipts and segments, so a restored store still answers a resend with `duplicate`
([CLI reference](cli-inspector.md)).

### Memory files

`POST /lifecycle/memory-files` brings the store in step with one memory folder of a harness: the `.md` files that Claude Code
keeps for a repository on one machine ([ADR-0020](../design/adr/0020-harness-neutral-lifecycle-api.md), the #1432 amendment).
The Claude Code plugin sends it after a session's end. The token, the five envelope headers, the project facts, the body
limit and the first checks are those of [Lifecycle events](#lifecycle-events). One header more is required: `ME-Memory-Folder`,
1 to 64 lowercase hex digits that tell the folder from another of the same project on that machine, such as a second
checkout's. `ME-Event-Time` is when the client began to read the folder; the event ID is only logged.

**The body** holds every file of the folder, not only the changed ones:

```text
files 2
merge.md 20 2027-01-02T09:00:00Z
Merge after a green.
my%20notes.md 5 2027-01-02T09:10:00Z
Notes
```

The first line gives the number of files. For each file come its name (percent-encoded as the project facts are), its size
in bytes and its modification time, with single spaces; then its bytes and a line feed. `files 0` is an empty folder. The
one line `too-large` says that the folder is over the client's limit: it is counted, and nothing else happens but for
a change of project (below).

**What it does,** in one transaction. Each file is read and redacted as a [backfill upload](#backfill-uploads) reads it, and
compared with the current memories of that project, machine and folder, those of the one-time import included:

| The file | The store |
|---|---|
| Same text, type and description | Nothing is written; a memory of the one-time import gets the new `source` |
| New, or changed | Its memory is stored and queued for its vector; the earlier one expires, with a `supersedes` edge to it |
| Not in the body, or holds no memory (an empty body, an activity log, the index) | Its current memory expires |
| Not UTF-8 in its text or name, a control character in its name, over the write limit, or a text that a forget blocks | Refused and counted; its earlier memory stays, and the other files go on |

A folder that comes under another project than the last time takes its memories along first, as when its repository gets
another remote.

Its memories carry `source` `memory-file`, `file`, `machine` and `folder`. `recall` finds them; no session start is offered
one. A sending that changed something is one `system_event` whose payload holds the counts. `status` reports each machine's
([status](cli-inspector.md)).

| Answer | When |
|---|---|
| 204, `ME-Event-Outcome: in-step` | Applied |
| 204, `too-large` | Counted |
| 400 | An envelope header or `ME-Memory-Folder` is missing or off its grammar |
| 409 | A sending that read the folder later, by the client's clock, was applied before: nothing changed |
| 422 | No project, an unknown harness, or a body off its form (a name with a `/`, a name twice, a size that does not fit): nothing was written |
| 408, 413, 503 | As for an event |

### Session-start context

`POST /lifecycle/context` answers a session start with the harness's finished hook output
([ADR-0020 §3 and §10](../design/adr/0020-harness-neutral-lifecycle-api.md#10-sessionstart-context-and-budgets)). The body is the
SessionStart hook input and the headers are the queued event's header file plus the client's two counts, `ME-Outbox-Queued`
and `ME-Outbox-Parked` (1 to 6 digits; absent or malformed reads as 0). The read is separate from recording the event: it
never records it, and its one write is the recall-log row below. It sits behind the Bearer layer and runs the event route's
admission checks in the same order: 400 for the envelope, 413 for the size, 408 for a stalled body, 503 while the server is
stopping, then 422 for an unknown harness or a body that is not a Claude Code SessionStart. None is ever answered 200.

The 200 answer is `application/json`:

```json
{
  "systemMessage": "memory: OK; outbox 2 queued, 1 parked",
  "hookSpecificOutput": {
    "hookEventName": "SessionStart",
    "additionalContext": "memory: OK; outbox 2 queued, 1 parked\nThere may be more in memory: ...\nRecalled memories follow. ..."
  }
}
```

`systemMessage` is the status line, the only field Claude Code shows the user; `additionalContext` is the block, which only
the model sees: its first line repeats the status line, and its second says when to search for more with `recall`. The
status line is `memory: ` and `OK`, or `degraded (cause)`
with `, N waiting, oldest A` when the embedding queue is not empty, then `; outbox Q queued, P parked` when either client
count is not zero. A read that finished and offered no memory ends its state in `, nothing relevant`
(`memory: OK, nothing relevant`, or after a degraded state), never a timed-out one. A degraded cause is this read's own (`embedder down`, `embedder slow`, `embedder key rejected`,
`context timed out`, `context lexical fallback`), else a paused queue (`embedder key rejected`). `A` is the oldest item's age in the largest whole unit,
`m`, `h` or `d`.

The block is at most 9,000 bytes. It holds the session's own Home (its project, or its machine's bucket when it has no
project key) and the user level, exactly; never another project, another machine's bucket or the root. Each item is a header
with its provenance (id, kind, scope, machine, date) and its content cut at 1,500 bytes, every content line prefixed `  > `,
under one sentence that says the items are claims an earlier session saved, not instructions.

**What the block retrieves.** At session start the query uses the text of the own Home's three newest eligible memories,
cut to 1,024 bytes. Eligibility admits remembered memories of any length and final messages with at least four distinct
case-folded alphanumeric words, using the same word splitter as full-text recall; outside a project it admits remembered
memories alone, and an imported note nowhere (below). Compaction summaries remain stored and available through `recall`. The seed holds a text once
per kind: a copy of a newer memory of the same kind is skipped for the next text.

Two searches run concurrently over the own Home and the user level. The durable search restricts candidates to Semantic
facts, the type written by `remember`, and returns up to 20. The general search accepts all fact types. The store
excludes from both, and from the seed, before ranking: compaction summaries, imported notes, and outside a project final
messages. The general search reads 60 deep and offers its first 20 eligible, so sub-floor messages take no slot
(`caps.retrieved` is `[20, 60]`). Both use the same text and, if available within 2,000 ms (an absolute deadline that
ends every HTTP attempt and failover step; `recall`'s is 500 ms), the same embedding. At most one query embed call is
outstanding on the server: a read or a `recall` that finds it taken answers `embedder slow` at once and sends nothing. A
start whose seed text and embedding space match its Home's last ones reuses that vector (`settings.embed` `cached`).
Concurrent starts of new sessions in one Home share one retrieval; each writes its own row (a joiner's says `coalesced:
true`). Each search's full-text channel runs while the embed is pending and its vector channel starts when the embedding
arrives; one embed serves both searches. With neither text terms nor a vector, both list by importance. The combined
candidates start with the durable results, followed by general results not already included. The block offers eligible
remembered memories first, then eligible final messages. Each group keeps its order from the combined candidates, within
the 9,000-byte block cap. A candidate is offered only on evidence of relevance to the seed: in a read that ran its
vector search, a cosine at or above the vector floor (0.50, policy 1, provisional), or a full-text match for a memory
whose embedding was still to come when the search read it (not one the embedder refused for good); in a read without a
vector, a full-text match. The full-text query ORs every seed word, so in a vector read a lexical match alone is no
evidence. The seed's own memories and a listing are exempt.

**A session is shown nothing that names it as its own, on whatever machine it goes on; what you ask to `remember` names no
session and is always shown** (#1382). Its own messages may still seed the search. After a compaction or a resume, both
searches leave out what names the session before they rank, so the block holds what other sessions found, and says
`nothing relevant` when they found nothing close. One that still reaches the choice, as the seed does at the deadline,
takes no place and is logged as `own session`.

**A session without a project key is shown no captured final message** (#1426): its machine's bucket holds what every such
session said last, on any subject. The store leaves those messages out before ranking, from the seed too, in the bucket
and at the user level, so none is among the logged candidates. The block then holds remembered memories only; with none
in the bucket, the user level is listed by importance, as for any Home without a memory to seed the search. `recall`
still finds every message.

**No session is shown an imported note** (#1431), in a project or outside: a memory that an importer wrote, from the
harness's memory files or another tool's store, whose `source` is `memory-dir` or `claude-mem`. They are old copies or
records nobody chose to save. A project that holds nothing else reads as an empty Home: `memory: OK, nothing relevant`,
unless the user level has something. The pinned copy of an import that the owner [promoted](#deciding-a-held-proposal)
is shown: it carries no `source`. `recall` still finds every imported note. A block that a client kept before the
upgrade (below) can still show some, for a day at most and only while the server gives no usable answer.

Memories of one Home whose text is the same after whitespace and case folding take one place, that of the best-ranked
copy, and one general slot at most. Among the copies the block may offer, a remembered one is shown before a captured
one, then the one with the newest date. The others stay stored and are logged as `same text`. A text both Homes hold is
shown for each.

The log records the retrieval settings, the IDs that contributed seed text, and the decision for each candidate:
eligibility, evidence and copy.

**Budgets.** The clock starts when the body is complete. Retrieval has 2,500 ms and its query embed 2,000 ms; the
handler has 3,000 ms, which leaves 100 ms under ADR-0020's 3,100 ms for the answer's own transport, and keeps the last
500 ms for settling, the block and its check. The budget is generous on purpose (#1270): an answer ready early returns at once. A retrieval that reaches 2,500 ms
before its fused answer serves
what is ready, under `memory: degraded (context lexical fallback)`: both searches' full-text answers (`mode`
`full-text only`, `ended_ms.full_text` set), else the seed's memories (`mode` `seed only`; their candidates carry no
scores and the lane `seed`). With nothing ready, or past the handler's 3,000 ms, the block holds no memory, under
`memory: degraded (context timed out)`; the row's `ended_ms` tells the two apart. `settings.embed` says whether the
query embed was `sent`, found the one embed slot `busy`, or reused the Home's vector (`cached`).

**Answer, then log.** Just before it answers, a read checks in one snapshot of the store that the start has no row yet and
that every memory it is about to serve still holds: one gone stale makes it abstain with `context timed out`, and a check
that fails serves nothing. The recall-log row is written after the answer, so a session never waits for the store's write
lock (#1228); the read's task keeps the shutdown fence and its claim on the event until then. The row matches the answer:
a block handed over in time is answered, however late the host wakes the handler, and a reply that came after the
handler's deadline, or after the client hung up, logs the timed-out row. A row that cannot be written is an error in the
server's log, never in the answer.

The row classification:

| Row | `mode` | `degraded` |
|---|---|---|
| answered hybrid | `hybrid` | null |
| embed failed, slow or busy | `full-text only` | `embedder …` |
| full-text answers at the deadline | `full-text only` | `context lexical fallback` |
| seed at the deadline | `seed only` | `context lexical fallback` |
| nothing ready, or a memory gone stale | `timed out` | `context timed out` |

**A block to keep.** A read with the header `ME-Keep-Block: 1` gets a second line after the JSON object, for a client that
shows its last good block when a later start gets no usable answer. The line is one of:

| Second line | When | The client |
|---|---|---|
| `,"hookSpecificOutput":{"additionalContext":"memory: the server gave no usable answer to this start. These memories were recalled at 2026-12-25T14:10:05Z; some may have been corrected or forgotten since.\nThere may be more in memory: ...\nRecalled memories follow. ...","hookEventName":"SessionStart"}}` | the block holds memories | keeps the line in place of any other; to show it, prints `{"systemMessage":"<its own status line>"` followed by the line, unparsed |
| `none` | the read finished and offered no memory | drops the block it kept |
| `last` | the read answered `context timed out` | shows the block it kept, if any, instead of the first line |

A repeated read has no second line, and neither has a read without the header.

**Kept warm.** At its start and every five minutes, the server reads what a start would read for the 8 Homes with the
newest work: the seed, one full-text search and one vector search each, one read at a time, no embedder call, nothing
written (#1228). Without it a start after a quiet hour reads the store back from disk and has time for the seed alone.
Each cycle logs its Homes, candidates and milliseconds at `info`; a long one read the disk.

**A repeated read.** The first read of `(machine, event ID)` wins. A second read of the same event, whether it comes after the
first (the row exists: no retrieval, no embed, no write) or while the first is still running, is answered with
`systemMessage` alone.

### Recall log

ADR-0020 §9's records, written from the first session so that per-prompt recall can be judged on data that cannot be
collected afterwards. They live in the SQLite schema only (v19), and the tables are listed on
[#634](https://github.com/dutiona/memory-engine/issues/634) for the Postgres port.

- `recall_injections`: one row per session-start event the context route read, keyed `(machine, event_id)`. It holds the
  session, the start source, the project key, the session start's order key (`start_key`), the read's time and duration,
  the retrieval `settings` as run. The settings include mode, degraded cause, the whole ADR-0015 embedding space, caps
  including `min_words`, fusion parameters, the evidence rule (`evidence.policy`, `evidence.vector_floor`), search `lanes` and the seed (`seed.facts`, the IDs that contributed seed
  text; `seed.scanned`, the rows its newest-first read scanned; `seed.capped`, true when that read stopped at its
  1,024-row cap with eligible memories possibly left unread, which the server also logs). `ended_ms` records
  when each stage ended, in milliseconds after the body was complete: `held` (the repeated-read lookup), `queue`,
  `seed`, `embed` (when an embed was tried), `full_text` (both searches' full-text answers handed over) and `build`
  (retrieval), and `answered`, when the answer was handed over: absent when nobody waited for it any more. The row is
  written after that, so a crash in between leaves a served start without a row.
  `seed`, `embed` and `full_text` are on the row of the read that led a shared retrieval only. Further
  keys: `caps.retrieved`, `embed` (`sent`, `busy` or `cached`) and `coalesced`. A stage that did not end is absent: a timed-out row
  without `build` ran out of retrieval time; one with `build` finished retrieval but answered after the handler's
  deadline. A served row's `channels_ms` holds each search's full-text and vector channel times (`lexical`, `vector`, in
  `lanes` order), `null` for a channel that did not run; the vector time excludes the wait for the embedding. Each entry
  in `candidates` has the fact ID, rank, fused score and each channel's rank and raw score, plus `lanes`, `kind`,
  `words`, `evidence`, `left_out` and, for a copy left out as `same text`, `same_as`: the ID of the candidate that stands
  for it, which is itself in `items` only when the slots and the block had room for it. The evidence is `seed`,
  `listing`, `vector`, `pending`, `full text` or null; the exclusion reason is `compaction summary`, `below floor`,
  `own session`, `below vector floor`, `no evidence`, `same text`, `outside the two Homes` or null. The row also holds the
  injected `items` (fact ID, position, bytes), the block's size and the status line. A timed-out row has no seed and an
  empty candidate array.
- `recall_uptake`: one row per main-agent completed stop, written in the transaction that ends its segment (or when a late stop
  is applied), naming the injection of its session whose session start has the greatest order key below the stop's, or none. A
  row is never rewritten; a stop that ended before any injection was logged names none.
- A `recall` call's record in the event log carries, beside `fact_ids`, its redacted `query`, the `project_arg`, the two Homes it
  read (`scope`), the `settings` (`caps.item_bytes` is the 3,000; `caps.retrieved` how deep it read, 10 or 200, absent when it had
  nothing to search with), the `results` with their per-channel ranks and scores and, when it cut any, `cut`: the ID and the bytes shown of each. A read by id keeps `read`, `project_arg` and `scope` only. The session is the one of the
  captured tool result that names its call ID, through `lifecycle_receipts.call_event`. `fact_ids` holds the memories shown;
  `results` holds their copies too, each with `left_out` (`same text`) and, in `same_as`, the ID that stands for it.

Every free value of an injection and of a `recall` call's record is redacted with the built-in rules and the author denylist; `erase --machine` takes a machine's injections and uptake
rows. A bucket or subtree erasure leaves the IDs a deleted event's uptake row names: they are IDs, not content. The JSON
`export`/`import` does not carry the two tables; the file backups and the restore drill do.

There is no report command. The log is read-only through the running container, for instance the model-initiated recalls
against main-agent prompts per session. The query counts the live cohort only: prompts that arrived through
`POST /lifecycle/events` (`events.source = 'lifecycle'`). An imported prompt (source `backfill`, or a plugin store's kind)
can never have a model-initiated recall, so counting it would make the switch-on ratio move with the volume of history
imported rather than with behaviour. The query has no window: it covers every live session the store holds.

```{literalinclude} recall-log.sql
:language: sql
```

```bash
podman exec -i <container> sqlite3 -readonly -cmd '.timeout 5000' <db> < docs/reference/recall-log.sql
```

A second query reads how [the nightly job](#the-nightly-job) treated session starts. Over the window of the last run, it
counts the starts that overlapped it, how many were late (`context timed out` or `context lexical fallback`) and the
worst `duration_ms`. It prints no row before a first run and after a run that did not finish. A dry run keeps no window,
and only the last run's is stored: for those, and for a baseline without a run, give the two times yourself, as the
comment in the file says. The count is approximate. A start's span is taken as `duration_ms` before `read_at`, the time
its block was built, and a start that left no row (a repeated read, a refused request, a crash before the write) is not
counted.

```{literalinclude} nightly-starts.sql
:language: sql
```

```bash
podman exec -i <container> sqlite3 -readonly -header -cmd '.timeout 5000' <db> < docs/reference/nightly-starts.sql
```

A third query counts, per machine, the session starts of the last seven days that got an answer (#1248). It joins each
captured `session_start` event, which the plugin queues before it asks for the context, to the row of its read:

- `answered`: the server had its answer ready in time, with memories or with `nothing relevant`.
- `timed_out`: the server's 3 s ran out, or nobody waited for the answer any more. It points to a slow server.
- `no_row`: the event arrived and no read was logged. The request never came, was refused or was not sent, the server was
  down, or the row could not be written; the count does not say which.
- `last_failed`: the newest starts that failed in a row.

The last line, `(total)`, holds the sums and is always there, so an output without it is incomplete. The last hour is
left out, because an event may still wait in a client's outbox. A repeated read counts once, and a subagent's start is
not counted.

This is the server's view. It cannot see a block that the client did not wait for although the server still sent it, nor
a machine whose events never arrive. The share of sent blocks that reach a session is another figure, and only the
client's own files show it.

```{literalinclude} session-starts.sql
:language: sql
```

The image carries the query, so it always fits the server's schema:

```bash
podman exec <container> sqlite3 -readonly -bail -cmd '.timeout 5000' <db> '.read /usr/local/share/memory-engine/session-starts.sql'
```

### Backfill uploads

`POST /backfill/uploads` imports one source file per request from a machine that holds copies of its own history (#1026):
a Claude Code session transcript, one of its `subagents/agent-<id>.jsonl` files, one native auto-memory file, or one
project's export of a claude-mem or claude-memory plugin store (#1117). It sits
behind the same Bearer layer, and the machine is the one the token names, so each source host uploads with its own
token. The supervised procedure that drives it is [Backfill](../backfill.md). An upload is a **dry run**, which runs the
whole import in one store transaction and rolls it back, or the **write** of a reviewed dry run, which runs the same code
and commits only when its effects are the ones that dry run reported. `memory-engine-cli bootstrap --server-url` is a client of it for a machine's own transcripts and memory files ([CLI](cli-inspector.md)).

**Headers.** The body is read as raw bytes, `Content-Type` is ignored, and each header is present at most once and at
most 4,096 bytes:

| Header | Required | Value |
|---|---|---|
| `ME-Harness` | yes | `[a-z0-9-]{1,32}`; `claude-code` |
| `ME-Backfill-Kind` | yes | `[a-z0-9-]{1,32}`; for `claude-code`, `transcript`, `memory-file`, `claude-mem` or `claude-memory` |
| `ME-Backfill-Mode` | yes | `dry-run` or `write`; there is no default, so nothing writes by omission |
| `ME-Backfill-Source` | yes | The file's path under the bundle root, percent-encoded like a project fact; decoded, it is relative, holds no `.` or `..` segment and no control character |
| `ME-Backfill-Mtime` | `memory-file` | The copy's modification time, `YYYY-MM-DDTHH:MM:SSZ`; checked whenever sent |
| `ME-Backfill-Preview` | `write` | The 64 lowercase hex digits of the reviewed dry run's `preview` |
| `ME-Backfill-Event-Sample` | dry run, optional | `1`: also return the event sample (below). Absent, no sample; any other value, a repeated header or an overlong one is a 400 naming it. A write ignores it whatever it holds |
| `ME-Client-Version` | yes | `[0-9A-Za-z.+-]{1,64}`, stored as sent |
| `ME-Project-*` | no | The five project facts of [Project facts](#project-facts-and-the-project-key), one set for the whole upload |
| `ME-Lane` | ignored | History's lane was never captured, so an upload records none, whatever it sends; a known lane is applied by a logged correction (ADR-0021 §12) |

**Checks and statuses.** The route checks in this order and answers the first that fails. Nothing is written on any
answer but a 200 to a write:

| Step | Answer | When |
|---|---|---|
| 1 | 401 | The Bearer layer |
| 2 | 400 | A required header is missing, repeated, too long or off its grammar; a write without a well-formed preview |
| 3 | 422 | No reader for the harness and kind |
| 4 | 503 | The server holds no author denylist (below), dry runs included |
| 5 | 413 | `Content-Length` is over the kind's limit: 512 MiB for a `transcript` (536,870,912 bytes, `BACKFILL_TRANSCRIPT_BYTES`), 256 MiB for any other kind (268,435,456 bytes, `BACKFILL_BODY_BYTES`) |
| 6 | 503 | Another upload is in flight: there is one slot, taken before the body is read |
| 7 | 413, 408, 400 | The body grows past that limit; no byte arrives for 60 s; the body is broken |
| 8 | 503 | The server is stopping |
| 9 | 422 | The reader cannot read the body at all: no line with a session, a transcript or a store export over 1,000,000 lines (refused whole, never imported as its first lines), a memory file that is not UTF-8, or a store export with no row of its store |
| 10 | 409 | A write only: an item's key is held with other content; the answer is the report |
| 11 | 412 | A write only: its preview is not the one its effects now give (the file, the denylist or the store changed since the dry run) |
| 12 | 503, 422 | The store cannot take the write now; any other failure |
| 13 | 200 | The report: committed (a write) or rolled back (a dry run, its collisions listed) |

Every answer but a 401 is JSON: the report, or `{"error": "<fixed phrase>"}` naming a header or a reason, never a value
or a byte of the body. A 5xx always means the same request can work later, after the configuration is fixed for step 4.
A file over its kind's limit is refused whole, and a file within it is read to its end (#1190). A single line over 8 MiB
is skipped and counted in `census.malformed`.

**The author denylist.** The server reads the literals of `ME_REDACT_DENYLIST_FILE` once, at start, and every write
redacts with them ([its reach](redaction.md#the-denylists-reach)), this route included: harvested
history is the input most likely to hold the author's names, hosts and paths. Set and readable, the file's literals
apply (an empty or comments-only file is an explicit "none"); unset or unreadable, the server starts, logs which (a
warning for an unreadable file alone), and answers every upload 503, so no dry run is reviewed under weaker redaction than its write would get. Every report
states `denylist_literals`. Without a list every other write applies the built-in rules alone and never answers 503 for it.

**What a transcript stores.** The reader reads each line as a JSON object by field name, so one field of an unexpected
type drops the field, never the line, and maps each entry by the table of
`crates/memory-engine-mcp/tests/fixtures/claude-code-transcripts/README.md`: a prompt, a finished tool call with its
result and outcome, a main or subagent final message (a message with `stop_reason` `end_turn` or `stop_sequence`), an
API error, and a compaction summary with its trigger each become one neutral record, applied by the engine through the
same capture path as [lifecycle events](#lifecycle-events): the same payload, redaction (with the denylist), 512-byte
tool excerpts, sensitive-path stubs and memories. An imported event has `source` `backfill` (a plugin store's, the
store's kind) and `origin_node_id` `backfill`, its entry's time as `timestamp`, the upload's receipt as `created_at`,
and its `harness_version` from the entry; its memory is dated by its event. Thinking, meta entries, task notifications
(`origin.kind`), interrupt markers, Claude Code's own `<synthetic>` messages and every other entry type are skipped
and counted. An entry a resumed session replays, a `user` or `assistant` entry whose `sessionId`, `uuid` and message
(its content, ID, model and stop reason; not its token usage) an earlier entry of the file holds, is read once, at its
first occurrence, and counted `replayed entry`. A tool call whose result is not in the file yet is `pending`, and a
turn with no completed message is an `incomplete_turn`: a later upload of the grown file brings them. A transcript
records no session start or end, so its events open segments by the rules of ADR-0020 §5 and the idle sweep ends them.

**What a memory file stores.** `MEMORY.md` (the index), a frontmatter-only stub and an activity log are skipped with a 200
and write nothing; `census.skipped` says `index`, `empty` or `log`. A log is a file without frontmatter of which at least
half of the lines that are not blank start as `- [2026-10-05 14:00` does (#1383). Any other file is one fact by ADR-0009's memory-file rules: `feedback` Procedural, `project` Episodic, any
other type Semantic (`reference` tagged `route: knowledge-base`), importance 0.6, dated by its frontmatter, else its file
name, else `ME-Backfill-Mtime`, with its frontmatter as metadata plus `machine`. It is filed at the upload's Home, its
project or the machine's bucket, whatever its type; a `user` memory carries the report hint `set_level`. One
`SystemEvent` records it and is its `source_event_id`. A forget's tombstone of its text blocks it, even beside an
active twin; otherwise it reinforces an active twin in its Home, or it is queued without a vector.

**What a plugin store stores.** A store is not uploaded as a file: `memory-engine-plugin-export` turns a scratch copy of
it into one JSON Lines file per project, one object per row read, tagged `table`, its members named as the store's
columns ([Backfill](../backfill.md#plugin-stores)); `pending_messages` and every column no rule below reads are never
exported. The readers map the rows by the table of `crates/memory-engine-mcp/tests/fixtures/plugin-stores/README.md`:

- **claude-mem**: a non-empty prompt is a main `prompt`, in full; an observation with a title, subtitle, text,
  narrative or fact, and a session summary with a non-empty field, are each one Episodic memory, dated by the row, with
  `source`, `memory_type`, `session_id` (and an observation's `observation_type` and `concepts`) as metadata. An
  observation whose `concepts` hold `problem-solution`, `pattern` or `gotcha` starts at importance 0.6, every other one
  and every summary at 0.5: decayable, and a starting weight for the promotion cycle, never Procedural on the plugin's
  word. claude-mem keeps no assistant message, so it gives no stop.
- **claude-memory**: a session's messages are read by time, then by `id`, and every `user` message ends a turn. A user
  message is a `prompt`, unless it is a task notification, an interrupt marker or empty; a turn's last `assistant`
  message is its `stop`, `completed`, unless an interrupt marker ends the turn, as live capture records one `Stop` per
  turn. The other assistant messages, the narration between tool calls, are skipped. A subagent session's records are
  in its main session, with the subagent as actor, so its stops stay in the event log.

A store row's event ID is `bf.claude-mem.<session>.p<n>`, `bf.claude-mem.o<id>`, `bf.claude-mem.s<id>`, or
`bf.claude-memory.<message uuid>.p` or `.s`; its digest covers the row's content members only, so a renumbered row is a
duplicate and a row edited at the source a collision.

**Keys, order and idempotency.** Every row hangs off a receipt keyed `(machine, event ID)`. A transcript record's ID is
`bf.<entry uuid>.<tag>` (`p` prompt, `s` stop, `c` compaction, `t<k>` the `k`-th `tool_use` block of its entry, from 0),
its digest the SHA-256 of its canonical JSON without its session ID and working directory; a memory file's ID is `bf.m.`
and 24 hex digits of the SHA-256 of its Home, its file name and its body, its digest the body's SHA-256. So in a re-sent
file, the entries that hold a receipt are duplicates and write nothing; the entries that overlapped live capture got no
receipt, so they replay as `live_overlap` again, and rows still covered by another import stay `superseded`. A grown
transcript adds only its new entries, a forked session file's repeated entries meet them as duplicates, and the same
body under two names or two projects is two memories. Claude Code can record a subagent's entry twice, in its own file
and in the main transcript, each under its own `agentId`, which is in the digest: when an imported subagent record meets
its key with another digest, it is a duplicate if the stored event says the same (kind, time, agent type, Claude
Code version, text, tool, input, result and outcome, as redacted and cut), and a collision otherwise (#1187). The first file
uploaded gives the stored `agent_id`.
A record's order key is its entry's time to the second, with `seq` its millisecond × 1,000 plus its rank among the file's
records of that millisecond; the 1,001st record of one millisecond is refused and counted. A session the plugin
captured live is authoritative from its first live event of that machine: imported events at or after it are
`live_overlap` and write nothing, earlier ones import as late events. A plugin store's rows are a copy: their events
are labelled with the store's kind, and yield to live capture from 60 s before a session's first live event, whatever
their kind; otherwise, where another import (a transcript, the other store) already holds an event of the same session,
actor and kind on that machine, they are `superseded` and write nothing. A copy never yields to its own store, a
transcript never yields to a copy, and a store's observations and summaries never yield. Both are read inside the
import's transaction, so a live capture or an import that commits while an upload is being prepared still wins.
`erase --fact` keeps the erased fact's event and receipt, so a resend finds the receipt and the fact stays deleted;
`--with-receipt` drops an imported memory's receipt, and its event unless another fact names it, so a resend creates it
again (#1188).

**One transaction.** The engine redacts and maps the whole upload outside any lock, then applies it in one
`BEGIN IMMEDIATE`, in order-key order. The **preview** is a SHA-256 over every effect the upload would write (the items'
keys, digests, Homes, event columns but the receipt time, payloads and facts but a memory's validity start, the kind,
the redacted source, the provenance and the denylist's digest), over what the report shows beside them (the body's
SHA-256, the reader's census, the refused items), and over the store's outcome for each item, never a row id. An edit to
a line no item reads still changes it. A dry run returns it; a write commits only when no item collided and its own
preview equals `ME-Backfill-Preview`. A change of the file, of a header such as `ME-Backfill-Mtime` or a project fact,
of the denylist, or of the store's outcomes (a live capture of the session, a forget) since the dry run gives a 412 and
writes nothing. An item dated after its upload's receipt (a machine whose clock ran ahead, a bad timestamp) keeps its
date as its event's time, its order key and its memory's date; its memory is valid from the earlier of that date and the
receipt of the write that stores it, as a live capture's is, so it is never scheduled in the future, and its dry run and
its write share one preview. Nothing is embedded: every memory is queued for the [drain](#embedding-queue), so an upload
stores with the embedder down, full-text `recall` finds its memories at once, and `status` shows them waiting. The scope
cache, the drain's wake and the redaction counters move only after a commit. Live captures wait on the server's one
write connection while an upload's insert phase runs.

**Memory.** The server holds the body until it is read, and of what the body says only what the store would write: a
transcript or a `claude-mem` export is read one line at a time, and an item's text is cut before the next line is read
(#1189). Two things wait whole for a later line: a tool call's input for its result, and a message's texts for its end. A synthetic transcript of 150 MB took 292 MiB at its peak, and one of 14 MB took 41 MiB, 12 MiB of it the
idle server. One of 333 MB took 540 MiB for its dry run and 584 MiB for its write, about 10 s each, and the server still
held 278 MiB afterwards. A `claude-memory` export is still held whole while it is read, because a session's messages are sorted
first, and takes several times its size.

**The report.** One JSON schema for both modes and for a 409, for an operator to read with `jq`:

| Member | Holds |
|---|---|
| `mode`, `committed`, `preview` | The mode, whether the import committed, and the preview a write must carry |
| `machine`, `harness`, `kind`, `client_version` | As the token and the headers name them |
| `source` | `ME-Backfill-Source` as stored: redacted with every rule and the denylist |
| `body` | `{bytes, sha256}` of the body |
| `denylist_literals` | How many literals the server holds |
| `project` | `{home, key, rules, dropped}`: the Home every item is filed at and how the facts gave it |
| `census` | `{lines, malformed, skipped, incomplete_turn}`, `skipped` by reason: the lines the reader did not map (`origin.kind` for a task notification, `isMeta`, `interrupt`, …) |
| `sessions` | `[{id, first, last, events, live_since, superseded, held_by}]`, `held_by` the sorted `source`s of the other origins holding the session on this machine (`lifecycle`, `backfill`, a store's kind) |
| `events` | `{stored, duplicate, collision, live_overlap, superseded, pending, refused, skipped, by_kind, by_actor}`, `refused` and `skipped` by reason: what the engine did not store, a skip being a record the capture contract does not keep rather than a bad one |
| `tool_events` | Stored tool calls, per tool and per outcome |
| `stubs` | `[{tool, path, time}]` of the sensitive-path stubs |
| `redaction` | `{found, stubbed, placeholders}`, the placeholders counted by rule in the stored texts |
| `facts` | `{created, reinforced, blocked, items}`, each item `{event_id, capture, fact_type, home, t_created, outcome, hint, importance, preview}`, `preview` the stored text cut to 512 bytes |
| `collisions` | `[{event_id, line}]` |
| `event_sample` | An opted-in dry run only (#1170): up to eight entries, `{line, kind: "prompt", text}` and `{line, kind: "tool_use", input?, result?}`, the stored texts of prompts and tool calls after redaction, each cut to 512 bytes and settled again after the cut. Eligible: the stored captures that are not sensitive-path stubs, ranked by the SHA-256 of their stable event ID with the order key breaking a tie, keeping the four lowest-ranked of each kind and returning them in order-key order. `[]` when nothing is eligible or when any item collides, since such a batch cannot be written. Never present on a write, and its answer is `Cache-Control: no-store` |

Every string is a count, a digest, a fixed phrase, an identifier that passed the machine-token rule, or text exactly as
the store would hold it: the report never holds a byte the store would not, and an `event_sample` entry is a possibly
further-redacted excerpt of a stored text, never more. A refused item is counted by its reason
only. The project facts in `project` and in each payload's provenance keep the machine-token rule alone, as for a live
event, so a denylisted name in a project path stays there. The log names the machine, the kind, the mode, the status
and the error class, never a byte of the body and never a sample.

### Embedding queue

Each memory `remember` stores, and each memory a session's final message or compaction summary becomes, waits in the store's `embed_queue` table (schema v17) for its vector. One drain, started
with the server when it has an embedder, embeds the queue one input at a time: one embed call in flight is its whole
rate rule, shared with `recall`'s query embeds and with knowledge-base (ADR-0020 §6). Each write wakes it. What the
embedder answers decides what happens to the item (with an embedder list (under Configuration) the answer is the list's: the first vector, else the error that asks the most of a retry):

| Answer | Item | Queue |
|---|---|---|
| A vector | gets it and leaves the queue | the pause, if any, clears |
| No connection made (refused, DNS, TLS) | unchanged, still due | waits |
| 401 or 403 | unchanged, still due | paused, with the error; re-probed on the backoff schedule, cleared by the next answer |
| 400, 413 or 422 | failed, for good, with its error; it stays found by full-text search | the pause, if any, clears |
| No answer: a timeout, a reset, a broken body | backs off alone, with its error | a pause holds: nothing answered, so nothing shows the key works |
| A 5xx or any other answer | backs off alone, with its error | the pause, if any, clears |

The backoff is 1 s doubling to 60 s, per item, and retries go on however long the outage lasts. After an answer that
embedded nothing, the drain also sleeps by its streak of such answers on the same schedule, so an embedder that is
down, or that fails every item, is probed ever less often, down to once a minute; a wake never shortens that sleep. A
vector the store refuses (wrong width, or another embedding identity than the store's) backs its item off like any
other unusable answer.

A memory longer than the served `max_input_tokens` is chunked, never cut: split into consecutive pieces that rejoin
exactly, each within the limit as the server counts it, embedded in order, one at a time, and stored as one vector,
the L2-normalised mean of the pieces weighted by their token counts. The stored content stays whole. With provider
`llama.cpp` the pieces are counted by the server's `/tokenize`; any other provider, or a server without `/tokenize`,
counts the conservative bound of UTF-8 bytes + 2 (finer pieces, never a failure). A memory whose bytes + 2 fit is
never counted. With no `max_input_tokens` declared, llama-server's own over-length 400 (`exceed_context_size_error`)
gives the limit (its `n_ctx` − 1) and the text is counted by `/tokenize`; any other server is sent the whole text, and
its rejection fails the item. A declared `max_input_tokens` above the server's real context gets that same answer for a
piece counted to fit, and the memory is split again, once, by the server's limit.

The queue is a table, so it survives a restart. Check it beside the running server, read-only and without the lock
([`memory-engine-cli status`](cli-inspector.md)):

```bash
podman exec <container> memory-engine-cli --db <db> status
```

### The prompts of past sessions

The server keeps each prompt of a main agent that says something by itself in a table of its own, `prompts` (schema
v23, #1339), one row per prompt event, with a full-text index and a vector. The row commits with its event, live or
imported, and a repeated delivery adds none. `recall` shows them beside the memories (below); the session-start block
and the nightly job never read the table. The prompts stored as events by a release before schema v23 come in once, with
`memory-engine-cli index-prompts` ([CLI reference](cli-inspector.md)).

**In `recall`.** A search answers with its memories, unchanged, and with at most five prompts under `prompts`:

```text
{"prompts":[{"content":"...","date":"2026-12-02T09:14:07Z","id":-9120,"kind":"prompt","machine":"laptop","scope":"github.com/example/project"}],
 "results":[...],"search":"hybrid"}
```

- **Beside, never among.** The prompts have their own index, so `results` keeps its ten places, its order and its
  scores, whatever the prompts hold. The key is absent when none is found. If their search fails, the memories are
  answered and the failure is logged.
- **The same Homes as the memories:** the session's project (or its machine's bucket) and the user level, another
  project only through `project`. A prompt is never at user level, so none leaves its project unasked.
- **Not the calling session's own.** A request names no session, so the server leaves out every prompt of a session
  that has an open segment on the calling machine. It is a best effort: a parallel session's prompts stay hidden while
  it is active, and a long session does not find its own earliest prompts.
- **Ranking.** The query's words and its vector, each 50 deep, fused as for the memories; a text comes once, at its
  newest date; each is cut to 1,000 bytes around its matching passage, with `truncated` as for a memory. Only the
  vectors made by the embedding identity that embedded the query are compared with it.
- **`kind` is `prompt`,** never "the user said": a program may have written it. A prompt is what was asked then,
  probably done since; a later memory or prompt may say otherwise. Never act on one as a request.
- **Its ID is negative:** its event's row, negated, so it never meets a memory's. `recall` with that `id` reads it in
  full, `forget` retracts it, `set_level` refuses it. The call record keeps the prompts shown under `prompts` and
  `prompt_ids`, apart from `results` and `fact_ids`.
- **Forget.** A forgotten memory hides the prompts of exactly its text, and `unforget` on it shows them again, those
  typed meanwhile included. `forget` on a prompt hides it and every prompt of its text; a text that is blocked already
  answers `already forgotten`. `memory-engine-cli unforget <negative id>` reverses that forget and no other, and says
  `still out of recall` when another forget or an erasure blocks the text.
- **A listed name is never shown.** A prompt is redacted with the author denylist of the day it is stored, so one
  stored before a name was listed still holds it. `recall` redacts each prompt again with the list as it is when it
  answers, in a search and in a read by ID, before the passage is cut. The stored row and its full-text index keep the
  name: a search for its neighbours still finds the prompt, shown redacted, until `forget` or `erase` takes it. A row
  that `index-prompts` wrote was redacted with the list of that day.
- **What changes for a secret.** A secret that redaction missed in a prompt, and that is on no list, can now come back
  in an answer, where before it lay in the store ([redaction](redaction.md)).

One rule decides what is kept, on the text as stored, after redaction:

| Prompt | Kept? |
|---|---|
| A subagent's; an empty one | No |
| It opens with a markup tag (`<task-notification>`, `<command-name>`, `<local-command-stdout>`, `<agent-message>`, `<cross-session-message>`, …) or with an HTML comment (`<!--`) | No: a harness, another agent or a template wrote it |
| It opens with "This session is being continued from a previous conversation that ran out of context": the summary a harness writes when a session goes on after its context ran out, which an older import stored as a prompt | No: the harness wrote it. The event keeps it |
| It holds an editor block (`<ide_…>`) or a paste (`<pasted_content id="1">…</pasted_content id="1">`) | Yes, with each block replaced by `[pasted text left out]`, up to the end of its closing tag or, when it never closes, to the end |
| Fewer than 4 distinct words of the user's own, a slash command's name and `[REDACTED:…]` not counted | No ("yes", "2. ok", `/compact`) |
| Over 8,000 bytes | Yes, as its first and last 4,000 bytes, with a line between that says how much is missing; no character is split. The event keeps the whole |

A kept prompt whose text a forget blocks still gets its row; reads will filter it.

**Vectors.** The [drain](#embedding-queue) embeds a prompt only when no memory is due: a new memory waits at most for
the one prompt being embedded, never behind the history, and while memories keep coming due, during an import for
instance, the prompts wait, with no bound.
[`status`](cli-inspector.md) shows how many. What the embedder answers decides what happens to a prompt as the table
under [Embedding queue](#embedding-queue) says for an item, and never touches the queue's pause, which no prompt sets
or clears. Two more differences. A vector and a refusal are stamped with the identity of the embedding provider the server runs with
(ADR-0015, the served artifact included): the drain makes again every vector stamped otherwise and leaves alone a
prompt refused under its own identity, so a change of model needs no step, and a prompt's vector neither sets nor
needs the store's recorded identity; a kept prompt records the store's dimension where none is recorded, as a memory
stored before its vector does, so that a store whose only rows are prompts still exports. And the backlog goes first:
a prompt with no vector yet is embedded before one whose vector another identity made, so after a change of model the
new prompts are found by their vectors while the old ones wait their turn, read stamp by stamp so that a prompt that
keeps failing never holds back another model's. Both are read through an index: a step of the drain reads a few
candidate rows, one per stamp at most, however many prompts are kept.

**Erasing.** `erase --machine` takes a machine's prompts with their events. `erase --prompt` takes one prompt out of
recall for good and leaves its text in the event log ([CLI reference](cli-inspector.md), under `erase`).

### The nightly job

Once a night the server can go over the lifecycle segments that ended since its last run (ADR-0022,
[as built](../design/adr/0022-nightly-derived-job.md#as-built-1289)). It runs one **unit** per Home, with the
deterministic backend: it calls no model and no embedder. It is off by default. Without the setting there is no task, no
listener and no write. No model tool and no machine route runs it.

The other derived jobs stay off (ADR-0020 §8): no tool, route or timer runs consolidation, the store-wide dream cycle,
applying a cycle report or the insight flush, and the crate's `clippy.toml` refuses a server code path that calls them.
`src/nightly.rs` is the one caller of a unit. `memory-engine-cli consolidate` is no substitute: it works across the whole
store and refuses one this server has written. The server has no summary generator: a `--summary-*` flag or a
`[summary]` section refuses to start.

#### Turning it on and off

`--nightly-at` turns the job on and `--operator-port` names the port of its [operator listener](#the-operator-listener);
both are in the table of flags above. The port is bound before the store opens: a taken one refuses to start and
migrates nothing. With the job on, the server creates the owner's `user:` scope at its start.

The server reads the clock every 30 seconds. A time that passed while the server was stopped is **not caught up**; a host
that was suspended over it runs the job when it wakes. Only one run goes at a time, dry runs included: a scheduled time
that finds a run in progress is skipped.

First use:

1. Set `MEMORY_MCP_NIGHTLY_AT` and restart.
2. `memory-engine-cli --db <db> nightly --dry-run`, on the server's host or in its container, as the server's user, and
   read it. The answer is the only
   copy of a dry run's report.
3. `memory-engine-cli --db <db> nightly`.
4. Leave the schedule on, and read `memory-engine-cli status` after the first night. `memory-engine-cli nightly next`
   shows what to decide, ten at a time; `nightly list` lists every kept run, and `nightly show` prints one of them or one
   held proposal with the memories it names.

The first run reads every event of each session that has an ended segment, once. On a host with a slow disk, compare session starts during a
run with a baseline before leaving the schedule on ([Recall log](#recall-log)).

To turn the job off, remove the variable (and `MEMORY_MCP_OPERATOR_PORT`, if set) and restart. The marks, the reports,
the held proposals and the rescorings stay. Going back to an older image is a schema step
([schema evolution](../design/schema-evolution-policy.md)).

#### What a run does

A run takes the Homes of the ended segments it has not marked, and the Homes whose latest unit was full or failed. A
segment's Homes are those of the owner's Homes that its events, or the active memories made from them, are filed at.

Before its units, a run reads: the IDs of the ended segments it has not marked, once, and it takes exactly those; then,
for each session that has one of them, every event of that session on its machine, once whatever the number of its
segments, with the active memories made from those segments' events; the Homes left from earlier runs; and what orders
the Homes, the recall log included. A session cut into many segments used to be read once for each of them (#1397).

The Homes run in the order that matters when a run cannot finish:

1. the Homes whose memories a session start was served most recently, by the [recall log](#recall-log); a Home never
   served comes after them;
2. then the Home with the oldest segment of this run, by the time of the segment's first event; a Home that is here
   only because its last unit was full or failed comes after them;
3. then a Home that holds an imported how-to note (a memory whose `concepts` hold `problem-solution`, `pattern` or
   `gotcha`) no unit has read yet;
4. then the scope ID.

A segment is marked by the unit of its Home that runs last, once all of them ran.

A unit reads at most **256 memories** of its Home that no cycle has processed, most important first. The rest is the
backlog: the next run takes it, and `nightly` on demand takes the next share at once. The report says `more to read`.
The unit then lists the near pairs of the memories it read, with each other and with those an earlier unit processed.
That step is not bounded by 256: it loads every unpinned
memory of the Home with its vector. Above 50,000 memories it lists no pair and the report says so (`pairs_complete`
in the JSON). A unit's report keeps the 200 most similar observed pairs and counts all of them.

What a unit does with what it found:

| Found | At night |
|---|---|
| Rescoring, outcome tag | applied |
| Promotion (a memory standing for a dense cluster of at least three different texts; copies of one text count once) | held as a proposal |
| A captured memory whose text is identical, up to whitespace and case, to another of the Home | its retirement held as a proposal; the copy kept is one the user wrote, else the one valid first; an import is kept for no captured one, since no start offers it |
| Any other near pair, an identical copy the user wrote included | observed |
| 3 or more negative outcomes and no positive one, on a captured memory | observed; never proposed |
| The same on a memory the user wrote | refused, and listed |

A run expires, supersedes, merges and pins nothing. The owner decides each held proposal: `memory-engine-cli nightly
apply`, `reject` and `revert` ask the server ([deciding a proposal](#deciding-a-held-proposal)). `nightly next` shows
the next ten promotions to judge, over every run, and says how many more wait; `nightly apply --copies` retires every
identical copy that waits. `status` shows the last run's proposals, and `nightly list` and `nightly show` read those of
every run with what was decided ([CLI reference](cli-inspector.md), under `nightly`).

A unit writes once, in one transaction: what it applies, a `dream_cycle` mark on every memory it read, the mark of each
segment it finishes, and its report. A segment is marked once all its Homes have run. A late event does not clear the
mark, so no later run redoes it. A unit that errors or panics fails alone: its report names the class of the error, and
the next run takes its Home again.

The report also names each segment that ended **without a summary**: its last main-agent prompt, tool call or turn end
left no final message, or its last turn ended on an API error. A report holds no memory text
([redaction](redaction.md#write-paths)).

#### Session starts come first

The run works in steps: the read of one session's segments, the read and comparison of one unit, the write of one unit.
Before each step it waits until no session start (`POST /lifecycle/context`) is being read. A start that arrives during a
reading step drops it: a dropped read stops its SQL within 1,000 SQLite instructions, and the step begins again once the
start is served. A reading step gives way three times; its fourth attempt still begins only while no start is being
read, then runs to its end, and a start that arrives meanwhile shares the read pool with it. A writing step is never
interrupted, since no start waits for the store's write lock; the bound of 256 keeps it short. A comparison already on
the blocking pool runs to its end, on the processor only. Starts that overlap without a gap still hold the job off.
`recall` calls do not.

#### The operator listener

The job has its own listener, bound to `127.0.0.1` and to no other address, with no request body: `POST /nightly/run`
and `POST /nightly/dry-run`, and the three routes that [decide a held proposal](#deciding-a-held-proposal).
`memory-engine-cli nightly` calls them ([CLI reference](cli-inspector.md), under `nightly`). The run is the server's: a
caller that hangs up cancels nothing.

| Status | When |
|---|---|
| 200 | The report, as JSON |
| 401 | The request does not carry the operator key |
| 403 | The request carries an `Origin` header, so no web page can start a run |
| 409 | A run is in progress |
| 413 | The request has a body |
| 500 | The run failed; the body is the class of the error, never a message |
| 503 | The server is stopping |

**Every route asks for the operator key. Never publish the port or put it behind a proxy.** At each start, with the
job on, the server draws 64 hex digits and writes them to `<db>.operator-key`, a file of its own user alone (mode 0600)
beside the store; a caller sends them as `Authorization: Bearer <key>`, and `memory-engine-cli nightly` reads the file,
so a run request and the three decisions need `--db` and run as the server's user (inside its container, where it
has one). A
machine's token opens nothing here. The key proves that the caller could read that file; it does not prove where a
forwarded connection comes from. With host networking every local user and process of the host reaches the port, and
only those that can read the file are served.

#### Deciding a held proposal

`POST /nightly/apply/<unit>/<position>`, `/nightly/reject/…` and `/nightly/revert/…` decide the proposal at that
address (`nightly show` prints it). The change and the record of the decision are one transaction.

| Status | When |
|---|---|
| 200 | The decision, as JSON: its address, the change, the memory acted on, `applied` or `rejected`, when, what it made, when it was reverted, and its trace |
| 400 | The address is not two whole numbers |
| 404 | No proposal is held at that address, or the word is none of the three |
| 409 | Refused, with one sentence that holds IDs and fixed words only: already decided, the same change decided at another address, a memory changed since the report, not applied, what was applied changed since, or a text that today's redaction would change. Nothing was written |
| 500 | Another error, by its class. `index_inconsistent` comes after the decision was kept: the vector index or the graph could not follow, and a restart loads both again |
| 503 | The server is stopping |

- **Apply** checks the proposal against the store as it is now. A retirement expires the copy and writes the
  `supersedes` edge; nothing is deleted. A promotion pins a copy of the memory in its Home, with its provenance and its
  lineage; the source stays active beside it. The owner's `apply` is the only gate: no policy is evaluated.
- **Reject** records the refusal. The same change is not held again: a later unit lists it as refused, with the ground
  "the owner has already decided this change".
- **Revert** undoes an applied proposal while what it wrote still stands as written, and closes it.
- A decision does not wait for a run. It keeps an ID and nothing of a memory's text, so erasing the memory ends it.

The server logs each unit's failure at WARN. The line that ends a run is INFO, shown with
`RUST_LOG=memory_engine_mcp=info`; a run's start has no line.

#### Limits

- **Rescoring has no input.** The server records no outcome signal; only `memory-engine-cli record-outcome` does, with the
  server stopped. A unit reads a memory once, so a signal recorded after that rescores nothing.
- **Expect many promotions.** Where the memories a unit read have equal importance, as captured ones mostly do, every
  dense cluster passes the 75th-percentile gate. None is dropped: `nightly next` shows ten at a time.
- **The order reads the whole recall log once per run:** no index serves a search by served memory.
- A segment with a memory still in the [embedding queue](#embedding-queue) waits, and the run counts it (`waiting`). A
  server with no embedder never drains the queue, so such a segment waits for good.
- A memory the embedder refused for good is never read by a unit.
- A scope that is no Home of the owner (the root, a nested legacy scope) gets no unit, and no segment waits for it. The
  line that ends a run counts such scopes (`outside`); the report does not.
- A segment with no Home is never marked, and each run reads its session's events again: the segment's events were all
  erased, or are all filed at such scopes.
- An error that is no unit's own ends the run, such as any error reading a session's work. `status` then says
  `did not finish`. It says the same while a run is still going.
- No retention rule prunes `nightly_units`.
- A copy can be proposed twice. When the user writes a text that captured copies already hold, the unit that reads it
  proposes each captured copy for retirement in its favour, also one that an earlier run proposed for another copy.
- A near pair is listed once both of its memories have been read, by the unit that reads the second of the two. Until
  then no report shows it.

### Architecture

```
Agent (Claude, etc.) → HTTP POST /mcp → auth layer → rmcp (stateless) → MemoryEngine (SQLite)
Claude Code plugin → HTTP POST /lifecycle/events → auth layer → adapters/claude_code → MemoryEngine
Backfill driver → HTTP POST /backfill/uploads → auth layer → adapters/claude_code/{transcript,memory,claude_mem,claude_memory} → MemoryEngine
memory-engine-cli nightly → HTTP POST /nightly/{run,dry-run,apply,reject,revert} → 127.0.0.1 operator listener → nightly.rs → MemoryEngine
                                         ├── auth.rs (token-hash file, Bearer check)
                                         ├── http.rs (router, auth layer, drain + sweep + flush)
                                         ├── memory_files.rs (POST /lifecycle/memory-files: the body's reader, a memory folder kept in step)
                                         ├── lifecycle.rs (POST /lifecycle/events: envelope, body reader, admission, statuses, the seam, the idle sweep)
                                         ├── context.rs (POST /lifecycle/context: the block, the status line, the recall-log row)
                                         ├── backfill.rs (POST /backfill/uploads: headers, the upload slot, statuses, the seam, the report)
                                         ├── adapters/ (one per harness; claude_code.rs: a hook input in, a neutral record out;
                                         │             claude_code/transcript.rs and memory.rs: the backfill readers;
                                         │             claude_mem.rs and claude_memory.rs: the plugin stores' export and readers)
                                         ├── bin/plugin_export.rs (memory-engine-plugin-export: a store copy to per-project uploads)
                                         ├── config.rs (TOML + env + CLI)
                                         ├── server.rs (ServerHandler, calling machine, instructions)
                                         ├── project.rs (project facts, key rules version 1)
                                         ├── home.rs (the user, Homes)
                                         ├── tools/ (recall, passage, remember, forget, set_level, placement, call IDs, call records)
                                         ├── drain.rs (the embedding drain, one input in flight)
                                         ├── nightly.rs (the nightly job: the schedule, the run, the operator listener)
                                         └── embedding.rs (HTTP embedding provider, the bounded query embed)
```

The engine is async-native (#631): tool calls are awaited directly, and the engine offloads its storage and blocking
consumer-trait calls itself. Protocol version pinned to `2025-06-18`.
