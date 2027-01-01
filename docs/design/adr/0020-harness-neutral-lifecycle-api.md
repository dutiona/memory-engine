# ADR-0020: Harness-Neutral Lifecycle API, Its Contracts and the Lean Tool Map

**Status:** Accepted. Merging this record is the owner's approval of its contracts and of the tool map (#1014).
**Date:** 2026-11-16
**Parent:** epic #953, umbrella dutiona/infra#37
**Amends:** ME-D6 (#953), ADR-0001
**Related:** ADR-0003 (bi-temporal model), ADR-0007 (scope tree), ADR-0009 (session bootstrap), ADR-0015 (embedding identity), ADR-0021 (scope model, #1015)

## Context

memory-engine becomes an always-on service that every machine of one owner talks to. A Claude Code plugin captures each session's lifecycle events and reads a context block at session start, and the model reaches memory through a small MCP surface. Today the engine speaks MCP over stdio only, has no authentication and no lifecycle endpoint, and exposes 26 tools.

Many tickets build against the same contracts in parallel: the plugin (#1019, #1028, #1030), the event and context routes (#1025, #1027), Bearer authentication (#1018, dutiona/knowledge-base#571), the project key (#1022), the lean surface (#1020, #1023), redaction (#1024), the degraded embedder (#1021), backfill (#1026) and the recall log (#1029). This record fixes those contracts once. A merged ADR wins over any restatement in a ticket.

The rules below that are marked "owner's decision" were taken in the umbrella dutiona/infra#37 and are recorded here as rules of this ADR. Everything else is decided here.

### The ME-D6 amendment

The ME epic (#953) locked this decision, ME-D6:

> this is research-artifact dogfooding, not productization — resist generalizing the harness wiring for hypothetical other consumers.

This ADR amends it. The lifecycle API is harness-neutral: one neutral core, with one server-side adapter per harness. Michaël's reason, given when the umbrella was defined: the "need has evolved since then". Other harnesses (Codex, agy, OpenCode, Cline, dsh) are expected to plug in later, and harness-specific logic kept on the server means they need no client-side logic.

What survives of ME-D6 is its warning against abstractions with one user. Only Claude Code is implemented, and the adapter boundary is a `match`, not a trait (§1).

### The #1171 amendment

A capture rule was missing: Claude Code fires `UserPromptSubmit` for its own background-task message
(`<task-notification>` as the prompt's first bytes), and the backfill reader mapped the same transcript rows to
`prompt`. Both were stored as if the user had typed them. The rule now lives in one place, the capture contract of
§6, applied to live deliveries and to imports alike.

The skip is not a refusal. It answers **204** with `ME-Event-Outcome: skipped`, writes no event and holds no
receipt, so a delivery whose acknowledgement was lost is skipped again and counted again: the counter in `status`
counts *skipped deliveries*, not distinct notifications. Exact per-key counting would need a column on
`lifecycle_receipts`, a table rebuild and a schema bump on the table every delivery writes; that cost is refused
for a counter's precision. The turn such a prompt starts is unchanged: its `Stop` and final-message fact are kept,
and since a skip writes no event it refreshes no segment's receipt time, so a notification-only stretch longer
than §5's idle threshold is a gap like any other silence.

### The #1182 amendment

The embedder may be an ordered list of URLs for one identity (dutiona/infra#219: the Jetson gateway, the Mac gateway, then the direct embedder). §6 holds: a call tries the URLs one after another, a failed URL is retried only by a real call, never by a probe of its own, so one embed stays in flight. §10's 500 ms covers the list, and `degraded` appears only when no URL gave a vector in time: the call that meets a failed first URL, and the one trial claimed per cooldown step, add the failing attempt to the next URL's latency and can still answer `embedder slow`; every other call costs the next URL alone. The three causes do not change. The 250 ms bound on connecting, with two or more URLs, is derived from §6's measured query p95 under drain load (120 to 321 ms) and §10's budget, and from dutiona being about 104 ms from the home gateways: whoever changes those numbers revisits it. The rule and its schedule are in [the embedder list](../../reference/mcp-server.md#configuration).

The server keeps each URL's connection open with a `HEAD` every 5 s from a thread per URL (dutiona/memory-engine#1180), so that a recall's 500 ms rarely holds the connection's DNS, TCP and TLS as well as the embed: measured from the server, a new connection to the embedder costs about 450 ms and an embed on an open one about 170 ms. §6 holds: a `HEAD` is not an embed, it carries neither the key nor the URL's query, and it changes no URL's health. It is not a guarantee: a recall that meets a tick on the only connection, or a connection that died silently since the last tick, can still pay for one connection and answer `embedder slow` once. The reference's [embedder list](../../reference/mcp-server.md#configuration) section, under Warm connections, has the rest.

### The #1209 amendment

ADR-0021 makes the lane the agent's identity, "one logical agent across harnesses and models", and promised the lane as a
wire fact (its §9). The lane is not known when a session starts: it emerges once the work is in shape, and before that
the agent carries a provisional label. So it is declared at runtime and amended at will, never fixed by an environment
variable at launch. The owner decided (2026-12-10) that the declaration is a **local per-session file** that the
owner's own tooling writes (dutiona/my-dotfiles#2840), that the client reads it, and that there is **no model tool**.

The lane joins the envelope as one optional header, `ME-Lane` (§3). The client reads the file whenever a hook queues an
event and stamps the event with what it read; the server records it as provenance and nothing else: it never enters the
project key, the Home or an Audience. The file's contract, the session ID it is keyed by and what was observed of
Claude Code are in §12. What a lane means for an Audience, and which values are no lane at all, is ADR-0021 §4.

### The #1203 amendment

Session-start blocks filled with short acknowledgments and compaction summaries. The three newest memories supplied
the search text, so repeated acknowledgments and summary boilerplate also biased retrieval toward more of the same
content. §10 applies one eligibility rule to the seed and the block, and adds a Semantic search so remembered facts can
reach the candidate pool when captures dominate the general search.

Applying the rule at selection time preserves §6's capture promise and keeps every stored memory available through
`recall`. Logging the floor and its decisions lets later evidence inform the threshold. Compaction summaries are
excluded from the block while the derived jobs in §8 are off. Retrieval weighting and dosing remain part of
[#247](https://github.com/dutiona/memory-engine/issues/247).

### The #1228 amendment

Most session starts answered `context timed out`, and their rows could not say why: a read cut at the retrieval
deadline and one whose row was decided after the handler's deadline both logged `timed out` and nothing more. Each
injection now records when each stage of its read ended and how long each search channel took. §10's budgets are
unchanged; the context build got faster instead ([#1228](https://github.com/dutiona/memory-engine/issues/1228)).

### The #1237 amendment

Session starts still timed out when the embed, a busy read pool or a burst of starts made the fused answer late, though
the seed and the full-text answers were usually ready. §10's budget values are unchanged; what a read does inside them
changes ([#1237](https://github.com/dutiona/memory-engine/issues/1237)):

- **What is ready is served.** At the build deadline (§10) a read serves the fused answer, else both searches'
  full-text answers, else the seed's memories, else nothing. The two middle steps carry the cause
  `context lexical fallback` and keep every validity, supersession and scope filter of a full read.
- **The commit is the linearization point.** Every served memory is checked again inside the transaction that records
  the row, under the lock the forget and supersede writers take: one memory gone stale makes the read abstain
  (`context timed out`). A forget committed after that check, before the hook output reaches the harness, is the
  delivery window every read already has; it is not closed.
- **One query embed is outstanding.** The 500 ms embed limit is an absolute deadline that ends every HTTP attempt and
  failover step. At most one query embed call is outstanding (§6 measured a serial embedder); a read that finds the
  slot taken answers `embedder slow` at once and sends nothing. A serial embedder may still finish a request the client
  cut; the next one then meets its own deadline.
- **Repeated work is shared.** A start reuses its Home's last query vector while the seed text and the embedding space
  are unchanged (`embed: cached`). Concurrent starts of one Home share one retrieval; each still writes its own row
  through the commit check (`coalesced: true`).
- **Ineligible memories take no slot.** Compaction summaries are excluded in the store, before ranking, from both
  searches and the seed; sub-floor final messages are dropped before the 20-candidate cut of the general search.

### The #1241 amendment

Session starts injected memories unrelated to the session: the full-text query ORs every word of a seed of up to
1,024 bytes, so a lexical match is nearly universal, and listing reads had no scores at all. Injecting an obsolete
memory is worse than missing a useful one, so the unprompted injection now abstains without evidence of relevance;
explicit `recall` is unchanged ([#1241](https://github.com/dutiona/memory-engine/issues/1241)):

- **Evidence.** In a read that ran its vector search, a cosine at or above the floor; a full-text match counts there
  only for a memory whose embedding was still to come when the search read it. In a read without a vector, a full-text
  match. The seed's own memories (the recency lane) and a listing are exempt, and logged as such.
- **The floor is provisional.** Policy 1's floor was judged on a sample of the live recall log; it belongs to one
  embedding model and query instruction, and is recalibrated once the recall gate is repaired
  ([#1238](https://github.com/dutiona/memory-engine/issues/1238)). Each row records the policy and the floor.
- **A read that offers nothing says so.** Its status line ends in `, nothing relevant`, distinct from a timed-out read.

### The #1266 amendment

Under rc.11, 8 of 10 session starts still answered `context timed out` though their seed or full-text answers were
ready: the starts came in bursts, and once the read settled at 800 ms its recall-log write queued for the store's lock
past the 900 ms handler budget ([#1266](https://github.com/dutiona/memory-engine/issues/1266)):

- **The write has a measured share.** The handler budget keeps the last 250 ms for settling, the block and the write;
  the build deadline is 650 ms. The share was measured under a burst of four starts behind a slow write lock.
- **The row records when its write took the lock** (`ended_ms.lock`). A row cannot hold its own commit; a served block
  whose commit ends past the budget is logged.
- **The clock decides when a timer is late.** A claim to serve stands only if the clock was under the budget after it
  was taken, and the handler answers a block only inside the budget. A read whose caller stopped waiting stops its SQL.

### The #1270 amendment

Under rc.12, 4 of 50 session starts got their fused answer: the 650 ms build deadline fell before the query embed and
the full-text search both ended, and under host I/O load every start timed out
([#1270](https://github.com/dutiona/memory-engine/issues/1270)). Michaël chose a generous budget over a fast fallback
(2026-12-20):

- **The budget is generous.** The server budget is 3,100 ms, the handler's 3,000 ms and the build deadline 2,500 ms: the
  #1266 share doubles to 500 ms, as a loaded host stretched four coalesced commits past 250 ms. A read whose answer is
  ready early still returns at once; only a slow read waits.
- **The context build has its own embed limit**, 2,000 ms, under the build deadline so a slow embedder leaves the
  full-text answers time to be served. `recall` keeps 500 ms.
- **The client waits for it.** The Claude Code read has `--max-time 4`, inside a SessionStart hook timeout of 8 s.
- **The outbox count names stuck events only.** The hook counts events queued for two minutes or more: the event
  captured just before a start is still being delivered.

### The #1228 amendment, second part

After a quiet hour every session start still answered `context timed out`: the read of the Home's three newest memories
scanned the whole store, whose pages, and the server's own memory, had left RAM. And a start whose memories were ready
could still lose them while its row waited for the store's write lock
([#1228](https://github.com/dutiona/memory-engine/issues/1228)):

- **The answer comes first, its row second.** A read checks, in one snapshot of the store, that its start has no row yet
  and that every memory it is about to serve still holds. It then answers, and writes the row after. That check, no longer
  the commit (the #1237 amendment), is the linearization point: a forget committed before it is never served, and one
  committed after it is the delivery window every read has. A check that fails serves nothing.
- **What the log can miss.** A served block has no row when the server dies between the two, or when the write fails,
  which is logged as an error. A row can name a memory forgotten after the check: it says what was served. An uptake
  row names no injection when its segment ended before the start's row landed.
- **The row matches the answer.** The reply is handed over once. A block handed over in time is answered even when a loaded
  host wakes the handler late, so the last bound on a late block is the client's own timeout: turning ready memories into a
  status line to keep a number is the failure this amendment ends. That relaxes the clock rule of the #1266 amendment. A
  reply nobody waited for logs the timed-out row.
- **A cold store is promised its seed.** A start that finds nothing in memory has time for its Home's newest memories,
  served as `context lexical fallback`; the searches may miss the deadline. So that this stays rare, the server reads
  the recent Homes' retrieval again every few minutes, without the embedder (§6 allows one query embed at a time).
- **A client can keep its last good block**, to show it, dated, when a later start gets no usable answer. It asks with
  `ME-Keep-Block: 1` (§3), and the answer then has a second line, which a client that never parses JSON stores or obeys as
  it is: memories to keep, `none` (forget the kept block) or `last` (show it now). The bytes are in
  [the reference](../../reference/mcp-server.md#session-start-context), and the Claude Code client's rules in §12.

### The #1246 amendment

One text can be stored under several IDs: `remember` files a new memory at each call, and a session that repeats a
final message captures it each time. The block showed every copy, up to 16 of one text, and three copies could fill the
seed, so the search started from one text
([#1246](https://github.com/dutiona/memory-engine/issues/1246)):

- **One text, one place.** Memories of one Home whose text is the same after whitespace and case folding, the one stated
  rule of [ADR-0022 §5](0022-nightly-derived-job.md#5-retiring-a-memory), take one place in the block. Never a
  similarity score, and never across two Homes. Nothing is retired or changed: this is about what is shown.
- **The copy shown** is, among those the block may offer, a remembered one before a captured one, then the one with the
  newest date. Under its oldest date, a claim repeated after its correction would read as the claim that was corrected.
  It stands in the place of the best-ranked copy.
- **Copies take no slot.** Both searches' candidates are folded together before the general search's slots are counted.
- **The log keeps every copy**, with the ID that stands for it (§9).
- **The seed holds different texts.** It skips a text it already holds of the same kind. Per kind, because the seed's
  memories need no evidence: a captured copy must not cost the remembered one its exemption.

### The #1339 amendment

§6 kept prompts in the event log only, so a decision the user stated was found later only if an agent repeated it
([#1339](https://github.com/dutiona/memory-engine/issues/1339)). The owner asked for searchable prompts (2026-12-28):

- **§6: a third rule-based projection.** A main agent's prompt that passes the keeping rule is kept, redacted, in a
  table of its own with its own full-text index and vectors. It is not a memory: no fact, no place in the ANN index
  or its snapshot sidecar, in consolidation, pruning or the nightly job. An export carries the table, and a restore
  writes it. Tool events, subagent final messages and stops with outcome
  `api_error` still stay in the event log only, and so do the prompts the rule does not keep.
- **§8: `recall` shows them beside the memories, never among them.** At most five, under `prompts`, each with its date,
  project and machine, labelled `prompt`: the store cannot tell a prompt the user typed from one a program sent, so the
  answer never says "the user said". `results` keeps its ten places, its order and its scores. A prompt's ID is its
  event's row, negated; `recall(id)`, `forget` and `unforget` take it, and `set_level` refuses it, since a prompt stays
  in its project. The prompts of a session that has an open segment on the calling machine are left out, which is as
  near as the server gets to "not the calling session's own": a request names no session.
- **§8: forget and erase.** The tombstones of #1023 hide a prompt whose text they block, at every read. A prompt's
  forget adds one tombstone that names it, and its `unforget` removes that one and no other.
- **§9: the model recall record** keeps the prompts shown (ID, rank, channel scores, bytes) under `prompts`, apart from
  `results` and `fact_ids`, so a query on the log written before means what it meant.
- **The session-start block never holds a prompt.** It abstains without evidence of relevance, and prompts are many.

### The #1297 amendment

`recall` showed every copy of a text too, so ten copies of one text could be the whole answer
([#1297](https://github.com/dutiona/memory-engine/issues/1297)):

- **The block's rule covers `recall`.** A text of one Home takes one place, shown under the same copy (the #1246 amendment)
  and in the place of its best-ranked one. The order stays by relevance: remembered memories do not come first.
- **`variants`** names the copies read whose text differs in spacing or case. `forget` retracts only the byte-identical ones
  with the memory it names, so without these IDs a retracted claim could come back.
- **A second read, only when copies took places.** It goes 200 deep and only fills those places: the largest group seen, 98
  copies, and nine other texts take 107. The first read stays at 10 and keeps its order, because a limit also sets how deep
  each channel ranks: one deeper read would re-rank every recall.
- **The log keeps the copies** of the memories shown, with the ID that stands for each (§9).

### Sources

Facts about Claude Code come from its hooks reference, <https://code.claude.com/docs/en/hooks>, read on 2026-11-16 with Claude Code 2.1.325 installed. A few facts were observed on that version in a headless session with a probe plugin, because the documentation does not settle them; each is marked "observed" where it is used (§3, §12, Alternatives considered).

### The #1363 amendment

Accepted by Michaël on 2026-12-28. §3 lets the server alone say that an event is at fault, by its answer. An event that gets no
answer was therefore sent again for good, and held every later event of its machine: one the server needs more than 60 s for, or one
it dies on. #1362 was the first case.

- **The client may now set such an event aside itself**, in `outbox/rejected/`, when a server that is up gave it no answer five
  times after a first failure. No answer is a connection error, a 408, a 502 or a 504. A 429 and every other 5xx are answers about the
  server, and hold the queue as before.
- **"Up" is shown by an empty request**: a `POST` to the event route with the token and no envelope, which the server answers with a
  400 before it reads or stores anything. Without that 400 it is an outage: nothing is sent, counted or moved, and the order stays.
- **At most one try a minute** once it has counted, because a flush starts at every tool call and a server that dies on the event
  must not be sent it each time.
- **Accepted:** a store that hangs for about ten minutes while the server is up sets a good event aside. It is kept whole, the next
  session start counts it as parked, and it can be sent again.

### The #1382 amendment

A session that compacts or resumes gets the block again, and in a session at work the Home's newest memories are mostly
its own last messages. In the starts counted, half of what they were shown was their own words, which their context
already held.

- **§10: a session is not shown what it said itself.** A memory that names the asking session as its own, a captured
  message or an imported note of it, is not offered to it, on whatever machine the session goes on. It still seeds the
  search, since it says best what the session is working on. What `remember` stores names no session and is offered
  whoever stored it, and `recall` is unchanged.
- **After a compaction or a resume its memories are not searched either.** Both searches leave them out before they rank,
  as the general one does compaction summaries: a long session has more messages than that search reads, and would hide
  every other session's. One that still reaches the choice, the seed's at the deadline for one, is logged as
  `own session`, unless another reason stands first.
- **Who shares a search (#1237):** the starts of new sessions in one Home, as before. A session that goes on searches
  for itself.

### The #1426 amendment

Accepted by the owner on 2026-12-30. A session without a project reads its machine's bucket, and the bucket's newest
memories are the last messages of every session that ran there without a project. Of 618 session starts counted on one
machine in two weeks, 469 had no project, 427 of them program runs with a single prompt. The blocks of the 469 held
6,306 items, 20 of them remembered; a program run's block had a median of 8,214 bytes. Of 20 single-prompt runs judged,
none acted on an item (#1108, preliminary).
The seed's memories are exempt from evidence of relevance (the #1241 amendment), so outside a project that exemption
served a heap with no subject.

- **§10: without a project key, a captured final message is not offered.** It takes no slot and does not seed the
  search: the store leaves it out before ranking, as it does a compaction summary, so it is never a candidate and the
  recall log names no reason for it. The bucket's and the user level's remembered memories are offered as before, and
  the seed is the bucket's newest remembered memories.
- **A bucket with no remembered memory reads as an empty Home does:** the user level is listed by importance, and a
  read that offers nothing says `nothing relevant`. That listing is not changed here; how much a user level holds
  is counted in #1426.
- **Nothing else moves.** Every start still gets its status line and the `recall` sentence (§10, Output). Capture (§6)
  and `recall` (§8) are unchanged, so every message is still stored and found. A session with a project key is
  unchanged.
- **Accepted:** a person's session outside a project no longer sees what the machine's other such sessions said last. A
  captured message that somebody moved to the user level with `set_level` is not offered there either; a session in a
  project and `recall` still show it. Whether anybody does that is counted in #1426.
- **Not decided here:** program runs inside a project, and whether a lane's working folder is a project (ADR-0021).

### The #1431 amendment

Accepted by the owner on 2026-12-31, asked: "Should sessions stop being offered the 6,323 old imported notes at their
start? They would stay findable by search." All came from one import, three months to a year before. 5,627 are records
that an older tool wrote by itself. 696 are old copies of the harness's memory files, whose current text the harness
shows on its own machine: beside it, an old copy can contradict the new one. A session applies what its block shows, an
old-dated fact too (#1108, preliminary).

- **§10: an imported note is not offered.** An importer names itself in the memory's `source`: `memory-dir` for the
  harness's memory files, `claude-mem` for the older tool's records. The store leaves these two out before ranking, in
  both searches, the listing and the seed, in a project and outside, as it does compaction summaries: never a candidate,
  so the recall log names no reason. Any other `source` is no import. The Home index holds the key (schema 25), so that the
  full-text search of a new session's start still reads no memory row to find its matches (#1243), and the seed reads
  no import and no compaction summary.
- **A Home that holds imports alone reads as an empty one:** the user level is listed by importance, and a read that
  offers nothing says `nothing relevant`.
- **An import the owner promotes is offered** (ADR-0022 §7). The pinned copy is their choice: it does not keep `source`,
  and its lineage names the note.
- **No message is retired for an identical import** (ADR-0022 §5). The nightly job kept the import, as a memory somebody
  wrote; its text would then have left every start.
- **Nothing else moves.** `recall` (§8) finds an imported note as before, and the nightly job still groups it.
- **Accepted:** an import moved to the user level with `set_level` is not offered there either. A block that a client kept
  before the change can still show imports, for a day at most and only while the server gives no usable answer (§12).
- **Not decided here:** what a start shows of the harness's memory files once the store is kept in step with them
  (#1108). Until then they carry `source`, and are not offered.

### The #1432 amendment

Accepted by the owner on 2027-01-01. Sessions save facts in the harness's memory files, and none in this store: 19 of 43
working sessions of a person on one machine wrote such a file, and the store held no memory saved with `remember`. The
harness shows those files on their own machine only. The store now follows them, and shows nothing new.

- **§3: one more authenticated route, `POST /lifecycle/memory-files`,** takes a project's memory folder whole. Each sending
  is complete, so one that is lost is put right by the next, and the client keeps one fingerprint for a folder, no list.
- **§6: a file is one current memory** of its project, machine and folder. A changed text takes its place, with a
  `supersedes` edge; the memory of a file that is gone expires. Nothing is deleted. A file that cannot be stored is refused
  and its earlier memory stays. Redaction is that of every write.
- **The folder is part of the identity,** as a hash of its path. Two checkouts of one repository on one machine have a folder
  each: counted on one machine, 2 projects of 307 folders with a known checkout. Without it, each sending set aside the
  files of the other.
- **§10: no start is offered one.** They carry a `source` of their own, `memory-file`, which a start leaves out as it does
  the imports' (the #1431 amendment). A later reader can tell the three kinds apart. Words are weighed over the whole store,
  so a stored file can change the order of a block, as any text stored in any project does.
- **§12: the client reads the folder after the session,** in the detached flush, once the events are out. The hook only
  leaves a note. A folder over 8 MB is not sent, and the server counts it.
- **A folder that changes its project takes its memories along.** A repository that gets a remote, or another one, is another
  project (ADR-0021).
- **Accepted:** the folder's place follows the harness's own rule, which can change. Then nothing is found and nothing is
  sent; `status` shows each machine's last sending. A checkout that moves gets another folder, and what the store holds of
  the earlier one stays current. Two repositories whose paths give one folder name, such as `a/b-c` and `a/b.c`, share the
  harness's folder, and its memories follow whichever ended a session last.
- **Accepted:** a file that a writer leaves cut short for longer than both readings take replaces its text, or sets it
  aside. Nothing is deleted, and the next session's end puts it right.

### The #1438 amendment

Accepted by the owner on 2027-01-01 ("ok 3 seconds is good"). The first start after a laptop woke showed `memory: unreachable`
with a healthy server. The connection, its TLS handshake included, had 1 s, and right after a wake it also waits for the VPN
tunnel. §10: it may now use 3 s of the client's 4. A server that is away costs a start up to 3 s instead of 1.

## Decision

### 1. Layers

Four layers, each with one job:

| Layer | Where | Job |
|---|---|---|
| Client | the harness's plugin, on each machine | Queue each event locally, deliver it, read the context at session start. It never interprets an event |
| Wire | HTTP | A neutral envelope (headers) around the harness's own bytes (body) |
| Adapter | server crate, one per harness | Turn one harness body into one neutral record; render the context in the harness's own output format |
| Core | engine crate | Apply neutral records: store, order, segment, project, recall |

- **Native in, native out.** The request body is the harness's hook input, byte-for-byte. The context response is the harness's own hook output, rendered by its adapter. Only the headers are neutral. A client therefore never parses JSON and never escapes a string into JSON.
- **The core knows no tool by name and no harness field by name.** A tool's name is data the core stores, never a condition in its code. That is the layering `crates/memory-engine-mcp/src/activity_policy.rs` was written for, and a review can grep for it.
- **One adapter per harness, chosen by a `match` on `ME-Harness`.** There is no adapter trait until a second adapter exists.
- **§2 to §10 are harness-neutral.** A second harness adds a sibling of §11 and §12 and edits nothing above them. If it would need to, the boundary is wrong and this ADR is amended first. Where §3 and §10 show a Claude Code value, they say so and point to §11 or §12.

### 2. Neutral core

A neutral record has:

- **A kind**, one of six: `session_start`, `prompt`, `tool_use`, `stop`, `compact`, `session_end`.
- **An actor**: `main`, or `subagent` with its ID and type. Segment boundaries and recallable memories belong to the main agent.
- **An outcome**, where the kind has one: `success`, `failure` or `interrupted` for a `tool_use`; `completed` or `api_error` for a `stop`.
- **The kind's own content**: the session's start source; the prompt; the tool name with excerpts of its input and result; the final message; the compaction summary; the reason a session ended.
- **Provenance**: the machine (from the token), the harness, the client version, the session ID, the agent, the branch, the working directory the harness reported, the lane the client declared (§3), the project facts as decoded, userinfo removed (§3), the project key resolved from them and the version of the rules that resolved it. Provenance is what lets ADR-0021 re-file history later without capturing it again.

### 3. Wire contract

#### Routes

| Route | Use |
|---|---|
| `POST /lifecycle/events` | Record one event |
| `POST /lifecycle/context` | Read the context for the lifecycle event in the body. Today it serves a session start only |
| `POST /lifecycle/memory-files` | Bring the store in step with a project's memory folder on one machine (the #1432 amendment) |

- The read is a POST because it carries the hook input as its body.
- **Requesting the context is a read, separate from recording the event** (owner's decision). The context route never records the event; the event arrives through the client's queue. The only thing the read writes is its recall-log entry (§9), keyed by the machine and the event ID; the first read wins, and its entry is never replaced. The entry is written after the answer (the second #1228 amendment). A client reads once per session-start event and never retries. A second read for the same event is answered with the status line alone and no block, unless the first one's entry was lost with the server.
- All three sit behind the same Bearer layer as the MCP route (#1018). No route is unauthenticated.
- There is no version in the path and no version header. A later incompatible envelope adds an `ME-Envelope-Version` header, and its absence means this ADR's envelope. A version in the path would be wrong: queued events outlive a plugin upgrade, so a version has to travel with the event.
- The backfill upload is one more authenticated route. Its path, limits and statuses belong to #1026; this ADR only requires the same Bearer layer and the same redaction.

#### Envelope

| Header | Required | Value |
|---|---|---|
| `ME-Event-Id` | yes | `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. Opaque to the server, unique per machine for ever, unless the machine's clock steps back by more than an hour and a pid recurs in the same second with the same seq (§12) |
| `ME-Event-Time` | yes | `YYYY-MM-DDTHH:MM:SSZ`, UTC, second resolution |
| `ME-Event-Seq` | yes | 1 to 6 decimal digits, leading zeros allowed: the tie-break within one second (§5) |
| `ME-Harness` | yes | `[a-z0-9-]{1,32}`. `claude-code` today. It selects the adapter |
| `ME-Client-Version` | yes | The plugin's version, `[0-9A-Za-z.+-]{1,64}` |
| `ME-Project-Root` | no | The main working tree's root for a git checkout, so that linked worktrees share it; otherwise the session's project directory. Where git cannot name the main working tree from a linked worktree (a bare or `--separate-git-dir` repository whose git dir is not named `.git`, or a submodule), the linked worktree sends its own top level. A linked worktree of a repository whose git dir is named `.git` sends that git dir's parent, which git itself reports as the main tree: for a bare repository cloned as `proj/.git` that is `proj/`, shared by its worktrees; for a separate git dir named `.git` it is that dir's parent, not a working tree, while the main tree sends its own top level |
| `ME-Project-Dev-Root` | no | The machine's dev root, from the plugin's configuration |
| `ME-Project-Upstream-Url` | no | The `upstream` remote's URL as `git remote get-url` prints it, with the user part removed |
| `ME-Project-Origin-Url` | no | The `origin` remote's URL, read the same way |
| `ME-Project-Branch` | no | The checked-out branch of the project directory; absent when detached. Provenance only |
| `ME-Lane` | no | The session's lane as the client read it when it queued the event (ADR-0021 §4): a slug or a provisional label, percent-encoded as the project facts are, at most 256 bytes once decoded. Provenance only: never part of the key |
| `ME-Outbox-Queued` | no, context read only | 1 to 6 decimal digits: the events waiting in the client's queue, the read's own event excluded |
| `ME-Outbox-Parked` | no, context read only | 1 to 6 decimal digits: the events in the client's `outbox/rejected/` |
| `ME-Keep-Block` | no, context read only | `1`: the client keeps its last good block, and wants the answer's second line (the second #1228 amendment) |
| `ME-Event-Outcome` | response, on every 204 | `stored`, `duplicate`, `quarantined` or `skipped` |

- **The time format** is what `date -u +%Y-%m-%dT%H:%M:%SZ` prints on both GNU and BSD. BSD `date` has no `%N`, so a client timestamp has second resolution and `ME-Event-Seq` breaks ties.
- **The version is recorded as what it is.** No hook input field and no documented environment variable carries Claude Code's own version, and the client never parses JSON. The client therefore sends its own version, under a header named for it. The server stores `client_version` as sent, and leaves `harness_version` empty until an adapter can read one from a body.
- **No header names the machine.** Identity comes from the token (§4).
- **A fact that does not exist has no header**: no such remote, not a git tree, a detached head, no lane declared.
- **A header the server does not know is ignored, on every route.** A client that adds an optional header therefore ships after the server that stores it: a server that ignores it still answers 204, and the client then deletes its only copy of the event.
- **`ME-Event-Outcome`** makes "stored once", "quarantined" and "skipped" observable at the HTTP seam the tests drive. A client ignores it.
- **The two outbox counts are optional.** An absent or malformed count is read as zero; it never fails the read.
- **`git remote get-url`** is the one way to read a remote: it applies the user's URL rewrites, so every channel sends the same URL for one checkout.
- **Limits.** Each header value is at most 4,096 bytes. The server reads the body as raw bytes and ignores `Content-Type`.

#### Encoding of the project facts

The five `ME-Project-*` values are percent-encoded on both channels, the hooks (through `curl`) and MCP (through Claude Code's `fetch`), so a non-ASCII path gives one key on both. `ME-Lane` is encoded, decoded and judged by the same steps, with one more bound: over 256 bytes once decoded, it is dropped as `too_long`. A bad lane is dropped and flagged under `dropped.lane`, never the event, and a lane that holds a machine token is dropped as `machine_token`.

- A client must encode every byte outside printable ASCII (0x21 to 0x7E), and each of `%`, `"` and `\`, as `%HH`. It may encode any other byte.
- The server decodes every `%HH`, in either hex case. Decoding is canonical, so two clients that encode differently still give one key. Encoded values need no JSON escaping, and a line break cannot inject a header.
- Encoding needs only the shell: one character at a time by parameter expansion under `LC_ALL=C`, then the `printf` builtin. This was measured on dash, bash and busybox sh.
- **A bad fact is dropped, not the event.** Facts are optional. A fact is ignored, and flagged in the event's provenance, when it holds a raw byte outside 0x21 to 0x7E, holds a `%` that two hex digits do not follow, does not decode to valid UTF-8, decodes to a control character, exceeds its limit, or holds, or would key to, a machine token (§4); the event is stored and filed without it. Rejecting the event instead would park every event of a project whose path is legal but odd, and a replay would fail the same way.
- **A project directory whose path holds a line break yields no project fact, on either channel.** The one exception is the forged delimiter of the Claude Code MCP helper (§12).
- **Userinfo never leaves the machine.** Before it queues an event, the client removes everything up to and including the last `@` in front of the host, in both forms a remote takes: `scheme://user:secret@host/path` (a bare token before the `@` included) and `user@host:path`. The server strips again before it stores or logs anything. Stored facts never hold userinfo.
- **The dev root is plain ASCII.** It is sent as configured, and it must be an absolute path of printable ASCII without space, `"`, `%` or `\`, so that its encoded form is itself. The server ignores any other value, on both channels alike. The reason is Claude Code's MCP channel (§12): a plugin's helper cannot read the plugin's configuration, so there the dev root travels in a static header, which nothing can encode. A static header was observed to send a non-ASCII character as one Latin-1 byte, not as UTF-8. It is also configured as its physical path, as `pwd -P` prints it, and the client sends every project root physical: git reports a top level resolved, and the client resolves a project directory outside git the same way. The client never resolves the dev root: the static header of §12 cannot, and resolving it on the hook channel alone would give one project two keys. A dev root configured through a symlink therefore gives no path key, on either channel.

#### The MCP channel

A harness can also give the model its tools over MCP. Requests to memory-engine carry the same project facts, under the same header names and with the same encoding, so that one project has one key on both channels. Requests to knowledge-base carry only the token, until knowledge-base adopts ADR-0021 §13. How the Claude Code plugin does it is in §12. The plugin sends no lane there; the server would still record one a client sent, on every route alike.

#### Statuses

| Status | The server sends it when | The client |
|---|---|---|
| 204 | The event is committed, or deliberately not kept: stored, a duplicate (same key, same body), quarantined, or skipped (§6) | removes the event |
| 200 | Context route only: the hook-output JSON of §10 | prints the body |
| 400 | A required header is missing or off its grammar | parks the event |
| 401 | No token, a malformed one, or one whose hash is not in the file | holds everything and reports it |
| 403 | Never sent by the server; an intermediary may send it | holds everything and reports it |
| 408 | The body stalls: no byte for 60 s | retries |
| 409 | The key exists with another body | parks the event |
| 413 | The body exceeds 16 MiB (16,777,216 bytes) | parks the event |
| 422 | The server cannot apply this event: an unknown `ME-Harness`, an event its adapter cannot map (for Claude Code: an unknown `hook_event_name`, no `session_id`), any failure while applying it, an unexpected error included; or a context read whose body is not a session start | parks the event |
| 429 | Never sent today | retries |
| 5xx | A fault that does not depend on the event: storage unavailable or busy, shutting down | retries |
| anything else | Never sent by these routes: a wrong URL, an older server, an intermediary. That covers 404, 405, any other 4xx, any 3xx and any other 2xx | holds everything and reports it |

- **The table is total.** 204 removes; 400, 409, 413 and 422 park; 408, 429, 5xx and a connection error retry; everything else holds. To park is to move the event to `outbox/rejected/`, where it is kept, never deleted. An event that a server which is up leaves without an answer five times is parked too (the #1363 amendment).
- **Why a wrong endpoint holds.** A 404 means the request never reached the lifecycle API, so nothing was judged about the event. Parking on it would empty the queue into `outbox/rejected/` one event at a time and need a manual replay; holding delivers by itself once the cause is fixed. A 422 is the API's judgement on one event, so that event parks and the queue goes on.
- **Why only a 204 removes.** A 200 from something that is not this server must not delete an event.
- **16 MiB** is well above the largest hook input expected (a tool call that writes a large file) and bounds what one request holds in memory.
- **No event-specific fault ever gets a 5xx.** A retry stops the queue (§12), so an event that fails every time must not hold every later one. An error the server cannot classify while it applies one event is answered 422, never left to become a 500. A 5xx from the server always means "the same request will work later". A crash, a request that takes too long and an intermediary's 502 or 504 are outside this rule: the #1363 amendment covers them.
- **409** turns an event-ID collision into a parked event. Without it, a reused ID would be acknowledged as a duplicate and deleted.
- **Order of the checks, on the event route.** The server checks the envelope (400), then the size (413), then that it knows the harness (422), then the key (a duplicate, or 409), then parses the body (quarantine), then maps it (422) and applies it, answering `skipped` when §6 does not keep it. A second upload of a quarantined body is therefore a `duplicate`, and a reused ID with a body that does not parse is a 409, never a quarantine. The context route runs the envelope, size and harness checks, then answers 200 or 422; it never answers `duplicate` and never quarantines.
- **To hold** is to stop the flush and leave every event queued. The user learns of it at the next session start, from the status line (§10); a capture hook itself prints nothing.
- **On the context route no answer moves or removes a queued event.** The "client" column above is the event route's. On the context route the client prints the body of a 200 whose media type is `application/json`, with or without parameters, and otherwise prints its fallback line (§10): `token rejected` for a 401 or a 403, `unreachable` when there is no answer, `error` and the status for anything else. A session-start hook's plain output goes into the model's context, so nothing else is ever printed.
- **The client never follows a redirect.**

#### Quarantine

A well-formed envelope from a known harness whose body its adapter cannot parse (for Claude Code: not UTF-8, not JSON, or not a JSON object) is quarantined and answered 204, so it never loops in a queue. A quarantine record is metadata only: the machine, the event ID, the client time as sent, the time of receipt, the harness, the byte size, the SHA-256 of the body, and the parse error as a class with its line and column. It never holds the raw body, and never the parser's message, which can quote the body: parsing failed before redaction or stubbing could run.

Valid JSON that the adapter cannot map is not quarantined. It gets a 422 and parks, so the event stays whole on the client and can be replayed after a server upgrade. For the same reason the server is deployed before the plugin.

### 4. Machine tokens

- **One token per machine**, and the machine's identity is taken from the token. The same token serves memory-engine and knowledge-base.
- **Shape.** `me_` followed by 32 random base62 characters (`[0-9A-Za-z]`, from a CSPRNG, about 190 bits). Redaction matches exactly that shape: those 35 characters with no `[0-9A-Za-z_]` on either side. The bare prefix would also match code such as `me_types`.
- **Client file.** `~/.config/memory-engine/secrets/token`, mode 0600, holding the token and at most one trailing line feed. The request header is exactly `Authorization: Bearer` followed by one space and the token.
- **Check.** A presented value off the token shape gets a 401 without being hashed. Otherwise its hash is compared in constant time.

#### The server-side token-hash file

Both servers implement this format; infra D12 only references it.

- One `<machine> <sha256-hex>` line per machine, each ended by a line feed, the last one included.
- `<machine>` is a DNS label: `[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?`.
- `<sha256-hex>` is 64 lowercase hex digits: the SHA-256 of the token's 35 ASCII bytes, with no line feed.
- Exactly one space between the two. No comment, no blank line, no carriage return, no other whitespace.
- **Fail closed.** A missing or unreadable file, a malformed line, a repeated machine or a repeated hash makes the service refuse to start and name the line number. An empty file is valid and admits no one.
- The file is read at startup only; a change needs a restart.

**Test vector.** The token made of `me_` followed by 32 `0` characters hashes to:

```text
f7ca4ebc8eb419b37dea09411716d9aa5506b9e5572f1a5e8b3170e815ee13aa
```

Every implementation must reject a line with uppercase hex, an uppercase machine name, two spaces, a carriage return before the line feed, a last line without a line feed, and a second line for the same machine.

### 5. Delivery and session segments

#### Delivery (owner's decision)

> Delivery is at-least-once, and the server applies each event idempotently. The event's ID and its effects commit in one transaction, and the server acknowledges only after the commit.

- **Idempotency key.** `(machine, event ID)`. It commits with the SHA-256 of the body, in the transaction that commits the event's effects. The server answers 204 only after that commit.
- **Restore.** Restoring a backup can lose up to 6 h of events the server had already acknowledged, because their copies in the client queues are gone.

#### Order

- The server orders a session's events by the order key `(ME-Event-Time, ME-Event-Seq as a number, ME-Event-Id)`.
- It never compares a client clock with its own, and never rejects a time for skew.
- **Seq** is unique among one machine's events that share an `ME-Event-Time`, and increases in the order the events reserved it. Events produced one after another keep their order, which is every case where order matters. Events produced at the same time (parallel tool calls, subagents) get an arbitrary order among themselves. Seqs need not be contiguous.
- A precedence of kinds would not work as a tie-break. A non-interactive run emits its last stop and its session end in the same second, and an exit followed by a resume in the same second has no correct kind order.

#### Delivery order is best effort

Correctness never depends on the order of arrival. A duplicate upload is answered `duplicate`, the server orders by key whatever the arrival order, and the rules below define an event that arrives after its segment ended. The client rules of §12 keep order in the normal case; a rare failure of one costs a late event, never a lost one.

#### Session segments

A session's events are grouped into segments, because a session can stop and start again under the same ID (a resume keeps the ID), and because a killed harness sends no session end.

All comparisons below use the order key, so two events in one second compare by seq. `L` is the session's latest segment, the last one appended. The idle threshold is 30 minutes.

1. **Lateness is decided first.** An event is late when its key is before `L`'s start, or at or before `L`'s end once `L` has ended. A late event is stored and has its own effects: a late final message still becomes a memory. It changes no segment and re-runs no derived work. Segments are only appended: an event older than `L` never creates one, and a late session start with `source: resume` opens nothing.
2. **An event that is not late**:
   - with no segment yet, opens the first one;
   - if `L` has ended, opens a new one;
   - if `L` is open, the event comes after `L`'s last event, and it is a main-agent session start whose source is `startup`, `resume`, `clear` or `fork`: ends `L` at its last event and opens a new one;
   - if `L` is open and the event's client time is more than 30 minutes after `L`'s last event: ends `L` there and opens a new one;
   - otherwise joins `L`. That includes an event that arrives out of order inside `L`'s range.
3. **A session end ends the segment it is in**, whatever its reason, whether it joined that segment or opened it. The end is the segment's last key.
4. **Idle sweep.** When the server has received no event of a session for 30 minutes, it ends `L` at its last event. This is the only rule that reads the server's clock, and it compares it with the server's own times of receipt.
5. **Derived work runs once per ended segment.** In this epic that is one checkpoint (the segment's bounds, how it ended, counts per kind, and the fact made from its last main-agent final message) and the uptake rows of §9. A segment with no main-agent prompt and no main-agent stop gets neither. Consolidation is off (§8).

One segment's life. A later event never reopens it; it opens the next segment.

```{mermaid}
stateDiagram-v2
    [*] --> Open: an event opens the segment
    Open --> Open: an event joins
    Open --> Ended: session end
    Open --> Ended: idle sweep
    Open --> Ended: an event opens the next segment
    Ended --> Ended: a late event is stored
    Ended --> [*]
```

- A session start with source `compact`, and every subagent event, are not boundaries by their kind. They follow rules 1 and 2 like any other event.
- Lateness is rare by construction: delivery follows key order, except for a replayed parked event or a failure of the client's flush lock.
- The checkpoint of an ended segment describes it as it stood when it ended. A late event does not rewrite it. A late completed stop still gets its own uptake row.
- **Accepted.** A machine that goes offline for more than 30 minutes in the middle of a session has that session split at the gap, and so does a long silence such as a 40-minute build. A split costs one more checkpoint and loses no captured content. With 30 minutes, a killed session is finalized within the half hour.

### 6. Capture contract

#### The promise (owner's decision)

> Kept in full, after redaction: prompts, the agent's final messages, compaction summaries. Truncated to 512 characters, after redaction: tool inputs and tool results. The promise: known secret formats are redacted, and events that touch sensitive files become stubs. Arbitrary secrets such as unprefixed passwords are not guaranteed to be caught.

Some activity is not captured at all, and the promise says nothing about it: a tool call rejected or cancelled before it runs, a tool call whose capture hook the user cancels, a turn the user interrupts (§11), and a harness's own background-task notification, recognised by its start (§11 pins Claude Code's spelling). A prompt that begins with that marker is dropped, and the backfill reader checks the harness's own marker on the row (`origin.kind`) as well, since the live hook sends no such field.

#### Rules

- **Order of steps.** Read the call ID (§8), redact, then truncate. Truncating first could cut a secret below its pattern.
- **The cap is 512 bytes.** Tool input, tool result and tool error are each cut to 512 bytes of UTF-8, back to a character boundary. That is at most 512 characters, and it is what `redact::cut` in `crates/memory-engine/src/redact/mod.rs` does.
- **A sensitive-path stub** keeps the tool, the path, the outcome and the time, plus the event's provenance. The path is the matched path only; for a shell command, the matched token and never the command. Nothing of the input, the result or the error is kept.
- **What becomes recallable.** A main-agent `stop` with outcome `completed` and a non-empty final message, and a main-agent `compact`, each become one Episodic fact under the event's project (or the machine's bucket, §7). Full-text search finds it at once; vector search finds it once it is embedded (#1021). A stop that a hook then continues still counts: it was a final message. The fact is valid from the event's client time, or from its receipt if that is earlier, so that a fast client clock cannot schedule a memory in the future (ADR-0003). §10 applies a separate eligibility rule to the session-start block. Compaction summaries and short final messages remain recallable.
- **What stays in the event log only.** Tool events, subagent final messages, stops with outcome `api_error`, and the prompts the keeping rule drops; a kept prompt also has a row of its own (the #1339 amendment). Facts the model remembers itself are stored as before.
- **The embedding drain is rate-limited and yields to interactive queries.** The rate is one embedding input in flight, shared by ME and KB, and no other limit (owner's decision, from dutiona/infra#77's measurements): three in flight drained no faster (2.77 vs 2.80 chunks/s of 541 tokens under load) and tripled a query's p95, while during a one-input drain under load a query's p95 was 175.0 ms (130-token items), 120.4 ms (256-token) and 320.9 ms (541-token), inside §10's 500 ms.

#### Relation to ADR-0001

ADR-0001 says: "Facts are consumer-derived via explicit `add_fact()` calls, not auto-projected from events." The two projections above, and the kept prompts of the #1339 amendment, are a narrow exception. They are rule-based, they are the only ones, and delivery forces them: the event and its effects commit in one transaction. ADR-0001 carries an "Amended by" line that points here.

### 7. Project key and minimal scope contract

ADR-0021 (#1015) defines the full scope model and replaces this section. This is the minimum the first release needs.

#### Project key (owner's decision, refined)

The server derives the key from the facts the client sends and, for a path key, from the machine its token names (§4).

- **The key is the normalized `upstream` remote, else the normalized `origin`, else a path key, else nothing.** Preferring `upstream` keeps a fork and its upstream on one key.
- **Normalizing** drops the scheme, the userinfo, the port, a trailing `/` and `.git`, lowercases the host, and reads `host:path` as `host/path`. The ssh and https forms of a remote give the same key, for example `github.com/example/project`.
- A local-path or `file:` remote is ignored: it names a place on one machine, not a shared repository.
- **Path key.** `<machine>:<path>`, where `<machine>` is the machine's name (§4) and `<path>` is the project root's path relative to the machine's dev root: for example `laptop:notes/2026`. The root must sit strictly below the dev root, at a `/` boundary, with no `.` or `..` segment. A root equal to the dev root gives no key. Paths are POSIX only.
- **A path key never equals a remote key.** A path key starts with a machine name, whose first character is a letter or a digit, then a `:`, and no `/` comes before that `:`. A remote key holds a `:` in two places only, because normalizing drops the port and turns the `:` of `host:path` into `/`: in the repository path, which follows the first `/`, and inside a bracketed IPv6 host, and a key with such a host starts with `[`.
- **A path key belongs to one machine, and nothing joins two keys (owner's decision).** The same relative path on two machines gives two keys, hence two projects. The server cannot tell one project kept on two machines from two unrelated directories of the same name, so it fails closed: a missed join keeps memories apart, and a wrong one would mix the memories of two projects. Joining two keys is an alias that a human confirms. An agent may propose one; no rule of this ADR applies one. The alias model is ADR-0021's. A remote key names the remote repository and holds no machine name and no local path, so every machine derives the same one.

#### Scopes

ADR-0007 splits a scope path on `/`. A key used as is would therefore nest: project `notes` would read project `notes/2026`. A project is one scope node.

| Level | Scope path |
|---|---|
| Project | `user:<user>/project:<label>` |
| User | `user:<user>` |
| No project | `unscoped:<machine>`, a top-level node |

- `<label>` is the key with every byte outside `A-Z a-z 0-9 - . _ ~` percent-encoded in uppercase hex. The key above becomes `project:github.com%2Fexample%2Fproject`, and the path key `laptop:notes/2026` becomes `project:laptop%3Anotes%2F2026`: one node per machine.
- `<user>` is a server setting.
- When the segment `project:<label>` exceeds 256 bytes, the scope tree's limit, there is no key.
- No query rooted at the user can reach an `unscoped` bucket.

#### Writes and reads (owner's decision)

- **"The session's project" is always the project of the request at hand.** The key is derived from the facts that event or that MCP request carries, and from the machine of its token. It is never looked up from what an earlier event of the session said, so nothing depends on the session start having arrived.
- **Writes** go to the session's project. They go to user level only when the agent asks for it explicitly (§8).
- **No key derived:** the memory goes to that machine's `unscoped` bucket, which is never injected into a project.
- **Reads.** `recall` and the context block read the session's project and the user level, exactly. A session with no key reads its machine's bucket and the user level. Another project is reachable only through `recall`'s `project` argument. It swaps the project: the read is then the named project and the user level, not the session's own project, and it never reaches a bucket. Another machine's path-keyed project is another project: no session reads it unless a `recall` names its key. Nothing reads the root scope.

Every event and every model-tool call record keeps its decoded facts, userinfo removed, with the resolved key and the version of the derivation rules, so ADR-0021 can re-file history without capturing it again. That version is an integer owned by the key derivation: the rules of this section are version 1, and any change to them increments it.

### 8. Lean tool map

#### The fate of today's 26 tools

In the order of `crates/memory-engine-mcp/src/tools/definitions.rs`. Every one leaves the MCP surface.

| # | Tool | Fate | Where it goes |
|---|---|---|---|
| 1 | `memory_ingest` | event endpoint | `POST /lifecycle/events`. Raw event appends leave the network |
| 2 | `memory_add_fact` | model tool | `remember`. The model sets no vector, scope path, pin or validity |
| 3 | `memory_query` | model tool | `recall` |
| 4 | `memory_resume_context` | event endpoint | `POST /lifecycle/context` builds the block |
| 5 | `memory_list_due` | removal | No lean tool schedules a fact |
| 6 | `memory_next_due_time` | removal | Nothing polls a timer over HTTP |
| 7 | `memory_explain_fact` | maintenance CLI | `explain`, which exists |
| 8 | `memory_get_fact` | maintenance CLI | `inspect`, which exists |
| 9 | `memory_statistics` | maintenance CLI | `stats`, which exists. Live health is `status` (#1021) |
| 10 | `memory_flush_insights` | in-server job, off | The follow-up decides whether it returns |
| 11 | `memory_consolidate` | in-server job, off | The follow-up. The `consolidate` command stays |
| 12 | `memory_forget` | maintenance CLI | `prune` (#1020). The word "forget" passes to the retraction |
| 13 | `memory_dump_state` | maintenance CLI | `export`, which exists. No tool writes a path over the network |
| 14 | `memory_pin_fact` | removal | No successor in this epic; pinning returns with the admin dashboard |
| 15 | `memory_unpin_fact` | removal | Same as 14 |
| 16 | `memory_replay_events` | maintenance CLI | `dump events`, which exists |
| 17 | `memory_fact_history` | maintenance CLI | `inspect` prints the four timestamps |
| 18 | `memory_bootstrap_session` | upload route | The authenticated backfill upload (#1026) |
| 19 | `memory_record_outcome` | maintenance CLI | `record-outcome`, which exists |
| 20 | `memory_outcome_counts` | maintenance CLI | `outcome-counts`, which exists |
| 21 | `memory_record_activity` | event endpoint | `tool_use` events |
| 22 | `memory_checkpoint_session` | in-server job, on | One checkpoint per ended segment (§5) |
| 23 | `memory_load_context` | event endpoint | `POST /lifecycle/context` |
| 24 | `memory_dream_cycle` | in-server job, off | The follow-up |
| 25 | `memory_apply_cycle_report` | in-server job, off | The follow-up applies the report in the server |
| 26 | `memory_get_recent_insights` | removal | Its source (row 10) is off; `recall` covers retrieval |

Tally: 2 model tools, 4 to the event endpoint, 1 to the upload route, 9 to the maintenance CLI, 5 in-server jobs (1 on), 5 removals. "Event endpoint" means the two `/lifecycle/` routes. "Upload route" is a sixth fate: backfill goes through the running server, so neither the stopped-unit CLI nor the event endpoint can be its home. Where a tool is removed, the engine method stays.

#### The model's tools

Four tools: `recall`, `remember`, `forget` and `set_level`. The last two are new, not among the 26. Each takes a JSON object and refuses unknown arguments. `recall` has two forms and takes exactly one of `query` and `id`.

```text
recall(query: string, project?: string)
recall(id: integer, from?: integer, project?: string)
remember(content: string, level?: "project" | "user")
forget(id: integer, reason: string)
set_level(id: integer, level: "project" | "user")
```

- **`recall`** returns up to 10 results, a text of one Home once (the #1297 amendment). Each carries the fact ID, its kind (remembered, final message or compaction summary), its scope (a project key, `user` or `unscoped`), its date and its machine. An answer built from full-text search alone says so. `project` names another project by its key and is read in place of the session's own (§7). The value is a project key as `recall` shows it in a result's scope, and it is matched exactly, with no normalization, so a key the server returned always names its project. A project is known once an event or a memory was filed under it. A value that is not the key of a known project is answered with an error that names the value; it never falls back to the session's project or to the root scope. For a known project the read is that project and the user level (§7), and the list is empty only when neither yields a result; an empty list is not an error. There is no limit argument and no mode: a fixed size keeps the recall log comparable.
- **A search is bounded** (owner's decision, #1245): it shows at most 3,000 bytes of each memory, so at most 30,000 bytes of memory text. A longer memory is cut to the passage that holds the most of the query's words, found with the full-text index's own tokenizer, or to its start when it holds none (it was found by meaning, or by a function word alone). Its result then carries `truncated`: which bytes are shown, the full size, and the arguments of the `recall` that reads it.
- **`recall(id)` reads one memory in full** (owner's decision, #1245), from byte `from` (0 by default), at most 30,000 bytes a call. A part carries `truncated`, whose `recall` holds the arguments that read the next part and is absent from the last one. Every cut falls on a character. It reads what a search with the same `project` could return at that moment, and nothing else: a memory found through `project` is read with the same `project`, and a memory of any other scope, a forgotten, ended or not yet valid one and a missing id all answer `not found`, before `from` is looked at. Its call record holds `read` (the ID and the bytes, or nothing when the call failed) and, in `fact_ids`, the memory it showed, none when it answered `not found`. It is not a model-initiated recall for the recall log (§9), which counts searches. A search's record holds, in `cut`, the bytes shown of each memory it cut.
- **`remember`** stores a Semantic fact, at `project` level by default. It answers with the fact ID, where the memory went and who sees it, for example: `stored 412 in project github.com/example/project, visible to all agents`. When a server-side heuristic finds the placement doubtful (content that reads user-wide filed under a project, or the reverse), it adds one hint line that names `set_level`. It never refuses and never moves the memory itself. The heuristic's rules are not part of this contract.
- **`forget`** retracts a fact (owner's decision): "this fact won't come up again". It ends the fact's validity in the bi-temporal model. The fact leaves recall. A tombstone stops it from coming back through promotion or re-import. The fact row and the raw events stay, and an admin can reverse it. It answers `forgotten`, `already forgotten` or `not found`.
- **`set_level`** changes only a memory's level. `project` means the calling session's project, or its machine's bucket. It never moves a fact between two projects in one call. It answers with the same receipt as `remember`, and reports a fact already at that level as unchanged. The move is an event that records the scope the fact left, so it is auditable, and the opposite call from the same project undoes it. User level is shared: a fact raised to it from one project can be brought down into another by a session of that other project. That two-call move is allowed (owner's decision): it is rare, and it is how an agent rehomes memories after a project is reworked, renamed or rehomed. The two events of the fact give its whole path, the project it started in included.
- **Write authority.** `forget` and `set_level` act only on a fact in the session's own project (or bucket) or at user level. A fact of another project, even one `recall` returned through its `project` argument, answers `not found`, which does not reveal that it exists.
- **Pruning and deletion are never the agent's.**

#### The call ID

Every model-tool response starts with a call ID, so that the link to its session survives the 512-byte cut of captured tool results.

- A response is a tool result whose first text content starts with the line `call ` followed by 16 lowercase hex digits.
- That includes failures. The four tools return a failure as a tool result, never as a JSON-RPC error, which has no first line.
- The server records each call: its ID, the machine, the tool, the time, and the IDs of the facts returned or changed. The record also keeps the five project facts the request carried (the root, the dev root, the two remote URLs with userinfo removed, the branch), the key resolved from them and the version of the rules that resolved it, exactly as an event does. Without them a remembered fact could not be re-filed later from the log. The record's lane is the request's own `ME-Lane` when it carried one; otherwise it is the lane observed on the captured tool event linked to the call (the first by order key), and a call no event links has none. That lane is a post-call observation, not a call-time fact: a lane amended while the call ran shows its new value. It is provenance, never an authority for narrowing.
- The adapter links a captured tool event to a call when the first line of its result or error text is a call line, and the server holds that call for the same machine. A forged line matches nothing.
- A link the server verified is stored with the event: the captured tool event's payload keeps the positive row ID of the call record as `linked_call_event`, and the receipt names the same row. A line that matches no same-machine call links nothing and stores no member. The link is read from the event log, so replaying the events alone keeps it. Events captured before this member existed have their link in the receipt only; a lane correction that touches such a call copies that link into its maintenance record (ADR-0021 §12), and a link lost before then, for example in an event-only export, cannot be recovered. The member adds nothing to the wire format and does not change §3.
- 16 hex digits stay under every redaction rule (the hex rule needs 32, the entropy rule needs 20 characters), and a random ID cannot repeat after a restore.

#### Maintenance

- Pruning, erasure, reversing a forget and correcting a captured lane are maintenance CLI operations, run with the unit stopped: `prune` (#1020), `erase` and `unforget` (#1023), `relane` (#1215, ADR-0021 §12).
- "Refuses while the server holds the store" is one mechanism for both sides. The server holds an exclusive advisory lock on a lock file next to the database for its whole life. Every `memory-engine-cli` command that opens the engine writable takes the same lock or refuses.
- A read-only command (`explain`, `inspect`, `stats`, `query`, `dump`, `outcome-counts`, `status`) takes no lock and may run against the live store: the read-only open never migrates.

#### Derived jobs

The derived jobs (`memory_consolidate`, `memory_dream_cycle`, `memory_flush_insights`, `memory_apply_cycle_report`) are off in this epic: no tool, route or timer runs them. They need a summary-LLM endpoint that this epic does not provision. Until then, automatic capture becomes recallable only through final messages and compaction summaries, and nothing is distilled or deduplicated across sessions.

A follow-up turns them on in the server, never as tools: after a segment ends, for work local to that segment; or on an in-server schedule, for work that spans segments. That follow-up is [ADR-0022](0022-nightly-derived-job.md), which amends this section.

### 9. Recall log

Per-prompt recall stays off. Whether to switch it on is decided later, on data that cannot be collected after the fact. The server therefore logs these records from the first session. Each is redacted like every other write: the injection row takes the built-in rules and the author denylist, over its free texts and every leaf of its JSON columns; the model-recall row takes both too, its query included (amended by #1356: the built-in rules only before), but the denylist never changes the members it is found by ([redaction](../../reference/redaction.md#the-denylists-reach)); an uptake row holds IDs and takes neither. Embedding inputs are exempt from the author denylist — the retrieval seed and `recall`'s query reach the embedder without it — since the denylist governs what is stored, answered and injected.

- **Injection**, one per session-start event that was read. The first read writes it, and a repeated read writes nothing (§3). The row holds the start's machine and event ID, the session ID, the start source, the project key, the server time and the duration. Its retrieval settings record the mode, degraded cause, ADR-0015 embedding space, caps including the word floor, fusion parameters, the evidence policy and its vector floor, the searches used, the IDs that contributed seed text, when each stage of the read ended and how long each search channel took. Each candidate records its fact ID, rank, per-signal and fused scores, search membership, kind, distinct word count, its `evidence` of relevance (`seed`, `listing`, `vector`, `pending` or `full text`) and any exclusion (an eligibility one, else `below vector floor` or `no evidence`, else `same text` for a copy of another candidate's text, with `same_as` naming the candidate that stands for it, shown or not); a candidate served from the seed at the deadline has no score and the search membership `seed`. Each injected item records its fact ID, position and size. The row also records the block's size and the status line.
- **Model recall**, one per `recall` call. The call record of §8, the redacted query, the `project` argument, the scope read, the retrieval settings, the results, copies of a text shown once included (the #1297 amendment), with their ranks, per-signal scores and fused scores, `cut` (the ID and the bytes shown of each memory the answer cut, #1280) and whether the answer was degraded. A read of one memory by its ID is not a search and is not counted: its call record holds `read`, the ID and the bytes shown (§8). The session ID is filled in when the call is linked.
- **Uptake**, written when a segment ends. One row per main-agent completed stop of the segment, naming the session's injection whose session start has the greatest order key below the stop's, among the injections the server holds then. A late completed stop gets its row when it is applied. A row is never rewritten, and it names no injection when none is held.

An uptake row is a link, with no score. Final messages and injected items are kept in full, so the follow-up can score uptake with the method it validates.

An injection records what the server served, not what the session saw: a link can still drop a block that was answered. It is written after the answer, while the context read's task holds the server's shutdown fence, so it normally exists before any later event of its session, and a stop of the server waits for it. A read whose handler or client had stopped waiting logs the timed-out row, since nobody received its block.

### 10. SessionStart context and budgets

#### Budgets

| Budget | Value | Past it |
|---|---|---|
| Recall embed time limit | 500 ms for `recall`, 2,000 ms for the context build (the #1270 amendment): an absolute deadline that ends every HTTP attempt and failover step | Full-text search, flagged as degraded |
| SessionStart server budget | 3,100 ms from request to response (the #1270 amendment) | A block without memories, under `degraded (context timed out)`, so the model is told too |
| Client timeout on the context read | 4 s in all, 3 s of them to connect (the #1438 amendment). For the Claude Code client: `curl --connect-timeout 3 --max-time 4`, inside the hook's 8 s | The client's fallback line, with the project's kept block when there is one (§12) |

500 ms is about four times the embedder's measured 95th percentile under load. The session start waits longer on purpose (the #1270 amendment): its fused answer is worth a few seconds at the start of a session. 4 s adds connection setup over a slow link to the server's 3,100 ms, and a machine that cannot reach the server gives up after three seconds: one was too short for the first connection after a laptop wakes, which also waits for its VPN tunnel (#1438; the owner, 2027-01-01). Inside the server budget the retrieval has 2,500 ms, and the last 500 ms of the handler's 3,000 are for choosing the block and checking it against the store; the row is written after the answer (the second #1228 amendment). At the build deadline the read serves what is ready (the #1237 amendment), and only a read with nothing ready, or with a memory gone stale at its check, answers `context timed out`.

#### Output

The context route returns the harness's finished hook output, rendered by its adapter, which the client prints as it is. For Claude Code it is this JSON object:

```json
{
  "systemMessage": "memory: OK",
  "hookSpecificOutput": {
    "hookEventName": "SessionStart",
    "additionalContext": "memory: OK\n..."
  }
}
```

- `systemMessage` carries the status line. It is the only field Claude Code shows the user.
- `additionalContext` carries the context block, which only the model sees. Its first line repeats the status line, so the model also knows when recall is degraded.
- Its second line is one fixed sentence of the server's own, with or without memories below it: `recall` can search for more, and when to (#1344). The MCP `instructions` say the same. A harness that loads tools on demand shows a session their names only, and in 659 counted sessions one loaded them. The sentence stands above the memories and their frame, never among them.
- The block is at most 9,000 bytes of UTF-8. That is at most 9,000 characters however they are counted, under Claude Code's cap of 10,000.
- Every start source gets a block. A repeated read for the same event is the one exception (§3): its answer is the same object without `hookSpecificOutput`, so `systemMessage` alone.
- The context read carries the same body and the same header file as the queued session-start event (so the session ID, the start source, the event ID and the project facts), plus the two outbox counts.

#### What the block holds

The own Home's newest eligible memories supply the seed. Remembered memories are eligible at any length. Final
messages need at least four distinct case-folded alphanumeric words. Compaction summaries remain available through
`recall`. Two searches use the same seed over the own Home and user level. The Semantic search gives remembered
memories their own candidate pool, and the unrestricted search also retrieves eligible final messages. Compaction
summaries are excluded in the store, before ranking, from both searches and the seed. The word floor is not a store
predicate: the unrestricted search reads three times its 20 slots and offers its first 20 eligible, so sub-floor
messages take no slot, and every retrieved candidate stays in the log with its verdict. The block offers remembered
memories first, then final messages, preserving the combined candidate order within each kind. Memories of one Home with
the same text after whitespace and case folding take one place, and the seed holds a text once per kind (the #1246
amendment).

A retrieved memory is offered only on evidence of relevance to the seed (the #1241 amendment). In a read that ran its
vector search, the evidence is a cosine at or above the vector floor, or a full-text match for a memory whose embedding
was still to come when the search read it; one the embedder refused for good has no such exception. In a read without a
vector, a full-text match is the evidence. The seed's own memories and a listing are exempt.

What the asking session said itself is never offered to it, though it may seed the search. After a compaction or a
resume both searches leave it out before they rank (the #1382 amendment).

A session without a project key is offered no captured final message, and none seeds its search: its block holds
remembered memories only, its bucket's and the user level's (the #1426 amendment).

No session is offered an imported note, and none seeds its search (the #1431 amendment).

The word floor, seed limits and per-search candidate cap are server choices recorded on each read. The block's byte
budget bounds how much is shown. Retrieval weighting and dosing are left to #247.

#### Status line

One grammar, for the lines the server writes and the lines the client writes:

```text
line  = "memory: " state [ ", nothing relevant" / ", showing memories of " time ] [ "; outbox " N " queued, " N " parked" ]
state = "OK" / "degraded (" cause [ ", " N " waiting, oldest " age ] ")"
      / "unreachable" / "token rejected" / "no token file" / "error " status
cause = "embedder down" / "embedder slow" / "embedder key rejected" / "context timed out"
      / "context lexical fallback"
age   = N ( "m" / "h" / "d" )
```

- The outbox part appears when either count is not zero. The server folds in the counts the client sent.
- The waiting part appears when the embedding queue is not empty. `OK` never takes it.
- Degraded means that this read fell back to full-text search, that the embedding queue is paused, or that a context read served what was ready at its build deadline. It never means merely that items wait.
- `context lexical fallback`: a context read that reached its build deadline before its fused answer and served what was ready: both searches' full-text answers, else the seed's memories. Either keeps every validity, supersession and scope filter of a full read, and every served memory is checked again just before the answer. With nothing ready, or a memory gone stale, the block holds no memory, under `context timed out`.
- `nothing relevant`: a context read that finished and offered no memory, because none had evidence of relevance (§9's `evidence`) or each was left out for another reason (`left_out`); never on a timed-out read.
- `age` uses the largest whole unit.
- `showing memories of`: the client had no usable answer and shows its kept block (§12). `time` is the UTC time of the start that got the block, `YYYY-MM-DDTHH:MM:SSZ`.
- **The last four states are made by the client**, when it has no answer to print (§3). The Claude Code client then prints a JSON object with `systemMessage` only, or `systemMessage` and the kept block. It picks a fixed template and substitutes only the status, the counts and a time it wrote itself, so it never has to escape a string.

### 11. Claude Code adapter

#### Hook mapping

The actor is `subagent` when the hook is `SubagentStart` or `SubagentStop`, or when the hook input carries `agent_id`; otherwise `main`. Claude Code's internal agents fire `SubagentStop` too, and this rule keeps their messages out of recall.

| Hook | Kind | Outcome and content |
|---|---|---|
| `SessionStart` | `session_start` | The start source |
| `UserPromptSubmit` | `prompt` | The prompt, in full |
| `SubagentStart` | `prompt` | A subagent turn starts; no text |
| `PostToolUse` | `tool_use` | `success`; excerpts of the input and the result |
| `PostToolUseFailure` | `tool_use` | `failure`, or `interrupted` when its `is_interrupt` field is true; an excerpt of its `error` |
| `Stop` | `stop` | `completed`; the final message, in full; recallable when the actor is main |
| `StopFailure` | `stop` | `api_error`; never recallable, because its message is the error text |
| `SubagentStop` | `stop` | `completed`; the final message, in the event log only |
| `PostCompact` | `compact` | The trigger; the summary, in full; recallable when the actor is main |
| `SessionEnd` | `session_end` | The reason |

`PostToolUseFailure` is captured so that a failed tool call keeps its outcome.

The two tool hooks have a second registration, matched on the plugin's own `forget` tool, which captures nothing: it deletes the blocks the client kept (§12).

A `UserPromptSubmit` whose prompt begins with `<task-notification>` is the harness's own message for a finished
background task, and §6 does not keep it. The spelling is undocumented and the hook input carries no marker, so the
first bytes are the whole rule; `a_task_notification_is_not_a_capture` pins it (`crates/memory-engine/src/engine/lifecycle.rs`),
and a transcript row the harness marked with `origin.kind: "task-notification"` is skipped by its reader under the
same reason.

The outcome records which hook fired. When the user interrupts a running tool, the reference describes two cases: the tool finishes and `PostToolUse` runs with ten seconds to complete, or the hooks are cancelled at once. `PostToolUseFailure` does not fire for a cancelled tool. A call whose capture hook was cancelled is not captured.

#### Hooks that are not captured

- **Never registered, because registering one changes Claude Code's behaviour:** `PreCompact` (its output steers the summary), `PreModelSwitch` (a timeout blocks the switch), `WorktreeCreate` and `WorktreeRemove` (they replace git's behaviour), `MessageDisplay` (its output replaces the displayed text).
- **Redundant:** `PreToolUse` and `PostToolBatch` (the two tool hooks carry the call and its outcome), `PermissionRequest` and `PermissionDenied` (a call that runs is captured by the tool hooks), `UserPromptExpansion` (the prompt as typed is captured).
- **No memory content:** `Setup`, `InstructionsLoaded`, `Notification`, `TaskCreated`, `TaskCompleted`, `TeammateIdle`, `ConfigChange`, `CwdChanged`, `DirectoryAdded`, `FileChanged`, `PostModelSwitch`, `Elicitation`, `ElicitationResult`.

#### Other duties of the adapter

- **The activity filter.** The adapter takes it over, with its ignore list and its 300 s duplicate window. It classifies a `tool_use` as ignored, duplicate or recorded, for the activity stream only. Every event is stored whatever its class. Nothing is promoted to a fact: promotion would make tool events recallable, which the capture contract rules out.
- **Path extraction for stubs.** The adapter finds the paths a tool call touches; the core decides whether a path is sensitive (#1024).
- **The call link** of §8 and **the context response** of §10.

### 12. Claude Code client

Only what both sides rely on. The rest belongs to #1019.

- **Utilities.** POSIX `sh`, `mkdir`, `mv`, `rm`, `cat`, `date`, `wc`, `git` and `curl`, plus the shell's own builtins. The client never parses JSON.
- **Outbox.** `~/.local/state/memory-engine/outbox/`, with directories at mode 0700 and files at 0600: queued bodies are not redacted, and `outbox/rejected/` is kept. An event is the hook input as its body and a header file, published by rename. It leaves the outbox only after a 204. `outbox/rejected/` holds what the server refused and what it never answered; `outbox/head` holds the count of the latter (the #1363 amendment).
- **The token** is read from its file at send time. It is never in a queued or parked file, so a rotated token needs no requeue. It never reaches a command line either: `curl` reads the `Authorization` header from its standard input. It is never in the plugin's configuration.
- **Seq and event ID.** With the body already on disk, the client takes the time, then reserves `<outbox>/seq/<epoch>.<n>` by an exclusive create from n = 0 upward: the first success is the seq. The loop is bounded. Not `mkdir`: uutils `mkdir`, the default on Ubuntu 26.04, reported success to two concurrent callers 9 times in 180 reservations, against 0 for the shell's noclobber create. Reservations are pruned after an hour, which is where the exception to an event ID's uniqueness (§3) comes from: a re-minted ID is parked on a 409 when its body differs, and acknowledged as a `duplicate` when it does not. The event ID is `<epoch>-<seq as 6 digits>-<pid>`, so file names sort in order-key order under a plain glob. One `date` call gives the epoch and the header time, so the two cannot straddle a second.
- **A capture hook never blocks the session.** Every captured hook is synchronous and only writes to the outbox, then starts a detached flush. An asynchronous hook would be killed when a non-interactive run ends, before its write lands. A capture hook prints nothing and, on any failure, exits 0. The session-start hook is the one exception: after it has queued its event it also makes the context read below and prints its result. Every capture hook's registration carries a 5 s timeout; SessionEnd keeps Claude Code's 1.5 s budget, which the timeout of a plugin-provided hook does not raise.
- **One flusher.** A flush runs under the outbox's lock, a directory published whole with its record by one rename, and a second flush that finds it held exits. The lock records the flusher's PID and a time stamp the flusher renews before each request. It is broken only when that process is gone, when the stamp is older than one hour, or when neither can be read. With these utilities that test is best effort, which §5 makes safe.
- **Flush order.** Oldest first by order key, one request at a time, with the reactions of §3. A park moves the event to `outbox/rejected/` and the flush goes on. A retry or a hold ends the flush at once; the next flush, started by the next hook or by the watcher, begins again from that event. Once an event got no answer, a flush sends the empty request before it, and sends the event only after a 400 (the #1363 amendment).
- **No lost wakeup.** A hook publishes its event before it tries the lock. A flush that ends because the queue is empty releases the lock, then looks once more, and starts again if an event is there. A flush that ended on a retry or a hold does not look again.
- **Transfer limits.** A flush bounds stalls, not total time (`--connect-timeout`, `--speed-limit`, `--speed-time`), so a 16 MiB event on a slow link still gets through; the speed limit is set so that it does within the lock's hour. The detached flush redirects its input and output; otherwise Claude Code waits up to 10 s for the hook.
- **The memory files** (plugin 0.6.0, the #1432 amendment). At a session's end in a repository the hook leaves a note under `~/.local/state/memory-engine/files/`. No note is left without a remote that gives a key or a place under the dev root, since the server would have no project for it. The flush that finds the queue of events empty reads each noted folder twice, because a file in the middle of a write must not take the place of its text, and sends it, unless its fingerprint is the last one the server confirmed. The fingerprint covers the server, the project facts without the branch, the week and the files: so a folder goes again to another server or project, and once a week in any case, which puts right a restored store or a file refused for a passing reason. A 400, 404, 405, 409, 413 or 422 drops the note, and the next session's end asks again; any other outcome keeps it, and it is tried again after ten minutes at the earliest, five times in all. One request may take 120 s: events wait that long at most, and an event that is queued goes before the next folder. An empty folder is sent only after one that was not: the harness makes a folder for every repository it is opened in.
- **The watcher** is a per-machine timer that runs the flush with no session open (dutiona/my-dotfiles#1911), so an offline machine's events arrive later without another session.
- **The context read.** The session-start hook counts the queue, enqueues its own event, starts the flush, then posts the same body and header file plus the counts, once and with no retry, and prints as §3 and §10 say.
- **The kept block** (plugin 0.5.0, the second #1228 amendment). The read sends `ME-Keep-Block: 1`, and the client keeps the memories line of the answer, one 0600 file per project root under `~/.local/state/memory-engine/blocks/`, published by rename. With it goes what must be the same at use: the server's URL and the project facts, without the branch, because a Home spans branches. A start with no project directory, or a machine without git, keeps nothing.
  - **It is shown** when the server gives no usable answer: none in time, a status other than 200, 401 and 403, a 200 that is not JSON, or `last`. The status line says so and dates it (§10), and the block's own first line, which the server wrote, tells the model.
  - **It is never shown** when it is over 24 hours old or dated in the future, for another project, server or dev root, without a token, or on a 401 or 403.
  - **It is deleted** by `none` (that project's), by a 401 or 403 (every project's), by a flush once it can no longer be shown, and by a forget (every project's, because the client never parses which memory was forgotten). The hook that does it (§11) also records its time, and a block whose start is not later is neither kept nor shown, which covers a start in flight.
  - **What a forget cannot reach** (accepted by the owner with the plan, #1274): a forget made on another machine, or by `memory-engine-cli erase`, and one whose hook never ran because Claude Code died first. Such a memory can still show for up to 24 hours, only when the server gives no answer, under a line that dates it and says that it may have been forgotten since.
- **The lane** (plugin 0.4.0). Each hook that queues an event reads the first line of `~/.local/state/agent-lane/claude-code/<session ID>` and stamps it as `ME-Lane`, percent-encoded as the project facts are, with the value it read at that moment: an event delivered later keeps the lane it was captured with, and an amendment applies from the next event. The session ID is the `CLAUDE_CODE_SESSION_ID` environment variable, which the client uses because it never parses the hook input. It must match `[A-Za-z0-9][A-Za-z0-9_-]{0,127}`, or no file is read: the grammar keeps the path inside the directory. No file, an empty first line, a line over 256 bytes or an unreadable file sends no header, and none of these fails the hook. The path ignores `XDG_STATE_HOME` on purpose: the client derives it from `$HOME` alone, as the outbox is, because it also runs under `env -i` in the watcher's stable copy. The client never follows a symlink and reads only a regular file owned by the user (`[ ! -L ]`, `[ -f ]`, `[ -O ]`; a shell cannot open with `O_NOFOLLOW`), so a stray link at that path cannot send another file's first line as the lane. The file belongs to dutiona/my-dotfiles#2840, whose contract is the issue comment dutiona/memory-engine#1209 v2: the client never writes it and reads nothing else. The file's value is a slug (`[A-Za-z0-9_%][A-Za-z0-9_.%-]*`) or a provisional label that starts with `~`; the server alone judges which (ADR-0021 §4). Observed on Claude Code 2.1.337, in a headless session with logging hooks: the variable equals the hook input's `session_id` in every captured hook; `--resume`, `--continue` and `/compact` keep the session ID, and `--fork-session` mints a new one; a subagent's hooks and shell carry the parent's session ID, so on Claude Code a subagent is in its parent's lane (ADR-0021 §2; other harnesses give a subagent its own session ID, or none); a fresh conversation or `/clear` has a new ID and so no lane until its tooling declares one.

#### The MCP channel

The plugin's `headersHelper` prints `Authorization`, `ME-Harness`, `ME-Client-Version` and the four encoded facts it derives from the project directory (the root, the two remotes, the branch), under the same names as on the event route. The dev root is the fifth fact and travels in a static header (§3). Both channels derive the project facts from `CLAUDE_PROJECT_DIR`, never from the helper's working directory. The hook input's `cwd` is kept only as provenance. `CLAUDE_PROJECT_DIR` does not move when the model runs `cd` or enters a worktree, so both channels keep one project for the whole session.

The helper sends no lane. On 2.1.337 it gets no session ID: `CLAUDE_CODE_SESSION_ID` is not in its environment, `${CLAUDE_SESSION_ID}` is not substituted into its command, and Claude Code runs it when a connection opens or reconnects, not for each request. A lane it read would be stale after an amendment, or another session's: the project directory is shared by concurrent sessions. A wrong lane narrows the wrong agent, which is worse than none.

The project directory reaches the helper as data, on its standard input. The helper command has the form `exec <helper> <<'DELIMITER'`, and the body of that here-document is the `${CLAUDE_PROJECT_DIR}` substitution. Observed on Claude Code 2.1.325:

- `CLAUDE_PROJECT_DIR` is not in a plugin helper's environment;
- the substitution is textual, so a path that holds a `'` breaks a quoted argument, and the helper never runs;
- the here-document delivers a path with a space, a non-ASCII character and a `'` intact.

The helper accepts exactly one line holding an absolute path that names an existing directory; otherwise it sends no project fact. The knowledge-base server's helper prints `Authorization` alone.

**One accepted residual.** A directory whose name holds a line break followed by the delimiter line ends the here-document early. It cannot run code: with `exec`, the shell is replaced before it reads another line (checked on dash, bash, busybox sh and zsh). It can cut the path short, so that session's MCP calls are filed under the shortened path, which can be another project's. Putting such a directory beside a project needs write access to the dev root, which already allows far more. The owner accepted this residual. The alternative that was not taken is under "Alternatives considered".

## Consequences

### Positive

- Every ticket listed in Context builds against one record, in parallel.
- A second harness adds an adapter and a client; the core, the wire and the tools do not change.
- No event is lost to a session exit, an offline machine or a server restart: the client keeps it until a 204.
- The model's surface shrinks from 26 tools to 4, and none of them prunes or deletes.
- A misconfigured client heals by itself once fixed: a wrong URL or a rejected token holds the queue; it does not empty it.

### Negative

- A session start can wait up to 4 s when the server is slow or unreachable.
- A session is split by a silence or an outage longer than 30 minutes.
- A server fault that hits one machine's oldest event holds that machine's queue. It shows as a queued count that stays above zero at session start.
- A quarantined body cannot be recovered from the server. The transcript on the machine still has it.
- Restoring a backup loses up to 6 h of acknowledged events. Fact IDs issued since the backup are issued again to other facts, so an ID a model still holds from that window can name another fact.
- Nothing is distilled or deduplicated across sessions while the derived jobs are off.
- A final message under four distinct words or a compaction summary stays available through `recall` and is omitted from the session-start block.
- A retrieved memory is injected at session start only on evidence of relevance: a cosine at or above the floor, or a full-text match where no vector ran or where the memory's embedding was still to come. A useful memory below the floor is missed; the seed's memories and a listing are exempt.
- Untrusted text can reach a final message, become a memory and come back in every later block. That is why the context block frames its items as recalled claims with their provenance, not as instructions (#1027).
- A project with no remote is one project per machine. A session on a second machine starts without the first machine's project memories, until ADR-0021's alias joins the two.
- The stores start empty. Nothing filed at the root scope, or under a scope path that does not follow §7, is read.
- The MCP channel carries the accepted residual of §12.

### Revisit when

- a second harness joins;
- Claude Code's hook input starts to carry its version, or its helper starts to receive the project directory in its environment;
- ADR-0021 merges and replaces §7;
- a plugin's `headersHelper` receives its session's ID, or Claude Code runs it for each request (the lane could then travel on the MCP channel).

## Alternatives considered

- **Claude Code's `http` hook type**, which posts the hook input by itself. It is not supported on SessionStart and has no offline queue: an unreachable server would lose events.
- **Asynchronous capture hooks.** They are killed when a non-interactive run ends, before their write lands.
- **Mapping kinds or parsing JSON on the client.** Every harness would then carry its own logic, and a shell client cannot parse JSON.
- **A version in the route path.** Queued events outlive a plugin upgrade.
- **A tie-break by kind, or by arrival.** Neither orders an exit and a resume in the same second.
- **Nested scope labels**, the project key used as a scope path. Projects whose keys share a prefix would read each other.
- **A path key without the machine**, the dev-root-relative path alone. Two unrelated directories at the same relative path on two machines would share their memories without anyone having decided it.
- **Storing an unparseable body raw.** Redaction never ran on it.
- **202 Accepted.** It invites acknowledging before the commit.
- **The dev root read from a file the hooks write.** It would lift the ASCII restriction, but it races the first connection after an install, and, after `dev_root` changes, a file written before the change would override the static header for a whole session.
- **The dev root resolved with `pwd -P` by the client** (#1028): the static header cannot run it, and resolving it on one channel alone splits a symlinked dev root's projects between two keys.
- **The project directory as a quoted argument of the helper.** It breaks on a path that holds a quote.
- **A session-ID header on the MCP channel**, with a server check of each call's project against its session. It would close the residual of §12 on today's Claude Code, provided the server also refuses a call for which it holds no session-start root. The session ID was observed in a plugin helper's environment on 2.1.325; that it equals the hook input's session ID was not checked. It rests on a variable that is not documented for a helper, and it costs a header and a server check. On 2.1.337 the variable is not in a helper's environment (#1209), which confirms this rejection.
- **The lane on the MCP channel from a connection-time lookup**, keyed by the project directory or by a process ID the hooks recorded. The helper runs once per connection, so the lane would be stale after any amendment, and concurrent sessions of one project cannot be told apart; a process-ID index rests on Claude Code's undocumented process layout.
- **A lane field on `Delivery` and the upload**, or a member of its own in the event payload. It would break every construction site and still miss call records; the lane is a member of the provenance block's `facts`, where the other capture facts are.

## References

- Claude Code hooks reference: <https://code.claude.com/docs/en/hooks>, read 2026-11-16.
- Claude Code MCP documentation, for `headersHelper`: <https://code.claude.com/docs/en/mcp>, read 2026-11-16.
- Ticket #1014; epic #953; umbrella dutiona/infra#37.
- ADR-0001, ADR-0003, ADR-0007, ADR-0009, ADR-0015.
