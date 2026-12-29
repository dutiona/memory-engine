# Backfill

How a machine's past history enters the memory service: machine by machine, from copies, under a curated allowlist per
machine, each file seen as a dry run and reviewed before its write. The route is `POST /backfill/uploads`
([MCP server](reference/mcp-server.md#backfill-uploads)); this page is the procedure around it.

## What goes where

The allowlist of a host splits its copy in two:

- **Narrative, to memory-engine, through the route**: Claude Code session transcripts
  (`projects/<project-dir>/<session>.jsonl`), their subagent files (`projects/<project-dir>/<session>/subagents/agent-<id>.jsonl`)
  and the native auto-memory files of each project (`projects/<project-dir>/memory/*.md`).
- **Durable text artifacts, to knowledge-base ingest**: documents, specifications, notes kept as files. They never go
  through this route.

The claude-mem and claude-memory plugin stores go through the route too, exported first: see
[Plugin stores](#plugin-stores).

**For the logs a machine holds itself,** `memory-engine-cli bootstrap --server-url` is the short way: it sends each one to
the project it came from ([Into a server](usage/bootstrapping-sessions.md#into-a-server)). This page is for what it does
not do: a review of each file by somebody, copies of another machine's history, subagent files and plugin stores.

`bootstrap --db` refuses the service's store: it reads the same files through the same import, but for an embedded store.
It knows neither the machine nor the project of a log, so a session would never find what it files.

## Before a host

1. **A verified backup of the store**: a backup taken now, opened read-only (`memory-engine-cli --db <backup> status`)
   to check it reads.
2. **The host's token line.** The machine an upload is filed under is the one its token names, so each source host
   uploads with its own token: a host that still runs keeps its own, and a retired host gets a line for its run, removed
   after it. Mint the line as [Transport and authentication](reference/mcp-server.md#transport-and-authentication)
   shows, and restart the server, which reads the token file at start only. When a computer is renamed, keep its token: the
   machine's name belongs to the token and not to the computer. A new name starts a new machine, without the old one's history.
3. **The author denylist.** Set `ME_REDACT_DENYLIST_FILE` in the server's unit to a mounted file of literals, one per
   line (the names, hosts and paths the history may hold), and restart. Without it every upload answers 503. Check the
   first dry run's `denylist_literals`: it is the number of literals the server loaded, those too short to
   apply included. From that restart on, every write redacts the same literals from what it stores.
4. **The allowlist**, from the copy, never from the host's live directory.

## Per file

### The dry run

Send the file with `ME-Backfill-Mode: dry-run`. The token is read from its file into a header on standard input, never
put on a command line; every `ME-Project-*` value but the dev root, and `ME-Backfill-Source`, is percent-encoded as
ADR-0020 §3 says (each byte outside 0x21 to 0x7E, and `%`, `"` and `\`, as `%HH`). The dev root is sent as configured,
never encoded: it must be an absolute path of bytes 0x21 to 0x7E with no `%`, `"` or `\`, or the server drops it
([Project facts](reference/mcp-server.md#project-facts-and-the-project-key)), and an upload with no remote then files
under the machine's bucket. An upload records no lane: an `ME-Lane` header is ignored, because history's lane was never
captured (ADR-0021 §12).

```sh
printf 'Authorization: Bearer %s\n' "$(cat <token-file>)" | curl -q -sS --noproxy '*' -H @- \
  -H 'ME-Harness: claude-code' \
  -H 'ME-Backfill-Kind: transcript' \
  -H 'ME-Backfill-Mode: dry-run' \
  -H 'ME-Backfill-Event-Sample: 1' \
  -H 'ME-Backfill-Source: projects/<project-dir>/<session>.jsonl' \
  -H 'ME-Client-Version: <driver-version>' \
  -H 'ME-Project-Root: <project-root>' \
  -H 'ME-Project-Dev-Root: <dev-root>' \
  -H 'ME-Project-Origin-Url: <origin-url>' \
  --data-binary @<copy>/projects/<project-dir>/<session>.jsonl \
  https://<memory-host>/backfill/uploads > <report-dir>/<session>.dry.json
```

`ME-Backfill-Event-Sample: 1` asks the dry run for the event sample the review reads below; without it the report
carries counts only, as before.

`-q` keeps a `~/.curlrc` (a `verbose` line would print the `Authorization` header) out of the upload, and `--noproxy`
sends it straight to the memory host, never through a proxy, as the plugin's hook does: a host whose only route out is a
proxy cannot upload.

A memory file is `ME-Backfill-Kind: memory-file` and carries the copy's modification time, which dates a memory with
no frontmatter date and no date in its name: `-H "ME-Backfill-Mtime: $(date -u -r <file> +%Y-%m-%dT%H:%M:%SZ)"` with
GNU `date`. The index, an empty stub and an activity log bring nothing: the dry run's `census.skipped` says `index`, `empty`
or `log`.

**The project facts.** One set per upload, from the harvest's `projects.manifest.tsv`: the row whose `project_root` is
the longest prefix, at a `/` boundary, of the transcript's first `cwd` (for a memory file, of its project's), sends
that row's facts. No row sends none, and the upload is filed under the machine's bucket, which the dry run's
`project.home` shows. A `cwd` that moves during the session keeps the upload's project.

### The review

Read the dry run's report (`jq . <session>.dry.json`) before any write:

- **`project`**: the Home and key you expect for this file; any `dropped` fact explained.
- **`denylist_literals`**: the count you loaded.
- **`census`**: the lines, the malformed ones, what the reader did not map, by reason (`replayed entry`: a resumed
  session's copies of its earlier entries, read once), and the `incomplete_turn` count.
- **`sessions`**: each session's first and last time and its stored events; a `live_since` means the plugin captured
  that session live from then, and only what came before imports.
- **`events`**: stored, duplicates (a re-upload, or a forked session's repeated entries), `live_overlap`, `pending`
  calls, refusals by reason, **skips by reason** (a record the capture contract does not keep, such as a task
  notification; never summed with the refusals), and the counts by kind and actor.
- **`tool_events` and `stubs`**: the tools called, and every call that touched a sensitive path, kept as a stub.
- **`redaction`**: what was found, the stubs, the placeholders by rule; read the `facts.items[].preview` texts and the
  `event_sample` entries for anything redaction missed.
- **`event_sample`**: present only when the dry run sent `ME-Backfill-Event-Sample: 1`. Up to four prompts and four tool
  calls, each with the line it was read from and its stored text, after redaction, cut to 512 bytes and settled again
  after the cut: at most 6,144 bytes of text for one file before JSON escaping. The selection is fixed by the file (the
  SHA-256 of each stable event ID, the order key breaking a tie) and returned in order-key order, so two dry runs of one
  file compare directly at the same line. It shows the prompts and the tool input/result the write would store, and
  nothing else: no final message, compaction summary, sensitive-path stub, tool name, fact or identifier. It is not
  exhaustive, so a miss elsewhere in the file remains possible. An empty sample means either no eligible event or a
  collision anywhere in the batch (which stops the write); `events.collision` tells them apart. A missed secret can be
  visible here, so keep saved reports private: never send them to logs or public artifacts. Asking for the sample changes
  nothing else, `preview` included.
- **`facts`**: what the write would create, reinforce or find blocked, each with its Home, type and date. An item with
  `hint: set_level` is a `user` memory filed at its project: after the write, a session raises it with `set_level`.
  A date after the harvest means the host's clock ran ahead or the entry's timestamp is bad: the memory keeps that
  date and is valid from the write at the latest.
- **`collisions`**: empty. A collision is a key held with other content; it stops the file.

### The write

Send the same request with `ME-Backfill-Mode: write` and `ME-Backfill-Preview` set to the dry run's `preview`
(`jq -r .preview <session>.dry.json`). A write lands only the effects the dry run showed: its report is the dry run's
but for `mode` and `committed`, and for the dry-run-only `event_sample`, which no write returns. Compare the two after
removing that field and keep both.

| Answer | Then |
|---|---|
| 200 | A dry run: review it. A write: done |
| 400 | Fix the header the error names |
| 401 | The token: its line, or the wrong host's token |
| 408, 503 | Retry. A 503 naming `ME_REDACT_DENYLIST_FILE` needs the configuration fixed and a restart first |
| 409 | Stop the file and look at its `collisions` |
| 412 | The file, the denylist or the store changed since the dry run, or the server was upgraded: run a new dry run and review it again |
| 413 | Stop the file: it is over its kind's limit, 512 MiB for a transcript and 256 MiB for any other kind, and is refused whole |
| 422 | Stop the file and look: the reader could not read it, or its import failed |

A write whose answer never arrives may have committed: once the body is read, the import runs to its
end, and it commits whole or not at all. Never send it again blind. Wait for the slot, then take a dry run. If it
stores nothing and its duplicates grew by what the earlier dry run stored, the write most likely committed: confirm it
from the surviving receipts and their provenance, since another file sharing its sessions may have stored the same
entries meanwhile. If its preview is the earlier one's, nothing was written. Otherwise stop and look: the store
changed meanwhile.

After earlier writes of the machine, a dry run counts facts, redaction and tools only over the items it still stores.

Uploads go one at a time; a second one meanwhile answers 503. Memories are queued for the embedding drain, never
embedded by the upload, so an upload works with the embedder down: full-text `recall` finds the memories at once and
`status` shows them waiting. While a large backlog drains, live memories wait behind it for their vectors; pace the
writes by the dry runs' fact counts.

## Plugin stores

A claude-mem store (`.claude-mem/claude-mem.db`) and a claude-memory store (`.claude-memory/conversations.db`) are not
uploaded as files: a store can exceed 256 MiB, its `-wal` may hold committed rows, and it spans many projects where an
upload files under one Home. `memory-engine-plugin-export`, a binary of the server crate built from the release tag,
turns one store into one JSON Lines file per project, each one upload.

1. **Copy** the store with its `-wal`, when it has one, into a private scratch directory. Never export the plugin's
   live directory.
2. **Export** the copy into a directory that does not exist yet:

   ```sh
   memory-engine-plugin-export claude-mem <scratch>/claude-mem.db <scratch>/export-claude-mem
   ```

   It writes `<kind>-<12 hex digits>.jsonl` per project (`<kind>-none.jsonl` for rows of no project) and `index.tsv`,
   whose columns are `file`, `project`, `sessions`, `rows` and `bytes`. The directory is created 0700 and each file
   0600: they hold the store's text unredacted. A store whose header says WAL with no `-wal` beside it is refused, since
   its main file alone may be older than the store it copies. A store the plugin closed cleanly has no `-wal` either:
   once the copy is known whole, an empty `<store>-wal` in the scratch copy lets it export. `pending_messages`, the
   plugin's raw tool I/O, is never read.
3. **Per file**, a dry run as above with `ME-Backfill-Kind` the store's kind (`claude-mem` or `claude-memory`) and
   `ME-Backfill-Source: plugin-stores/<kind>/<file>`. The project facts come from `index.tsv` and the manifest: a
   claude-memory file sends the row whose `project_root` is the longest prefix, at a `/` boundary, of its `project`; a
   claude-mem file, whose `project` is a bare name, sends the row whose `project_root` ends in a segment equal to it,
   when exactly one does; otherwise none, and `project.home` shows the machine's bucket.
4. **Order per machine**: its transcripts and memory files first, then claude-mem, then claude-memory.
   A file waits for every earlier-ordered file that shares one of its sessions, a held file included.
5. **Review** as above, and also:
   - `census.skipped`: `task-notification` (a row the store flagged as the harness's own background-task message),
     `interrupt`, `interrupted turn`, `narration` (the assistant messages between tool calls, which live capture never
     records), and the empty and incomplete rows; a prompt that only *starts* with the marker reaches the engine and is
     counted in `events.skipped["task-notification"]` instead;
   - `events.live_overlap` and `events.superseded`, and each session's `held_by`: the other origins already holding it
     on the machine (`lifecycle`, `backfill`, the other store);
     a dry run sees the store as it is, so a session another of the machine's files holds shows in `held_by` only once
     that file is written: a machine reviewed whole before its first write finds that overlap from its reports'
     `sessions[].id`;
   - the facts: every observation and summary is Episodic, a how-to note (`problem-solution`, `pattern`, `gotcha`)
     starting at importance 0.6, the others at 0.5.

   A transcript dry run whose `held_by` names a store is not written without a decision: a transcript uploaded after
   its store's rows imports whole, beside them.
6. **Delete the export directory** once the machine's run is done.

## Undo

- **One fact**: `forget` it from a session of its project.
  `erase --fact` keeps the upload's event and receipt, so the erased fact stays deleted when you send the same file
  again. The resend counts each entry with a surviving matching receipt as a duplicate. Entries that overlapped live
  capture replay as `live_overlap`.
- **One memory, to import it again** once what was wrong with it is fixed: `erase --fact <id> --with-receipt` also
  deletes the receipt its upload left, and the event unless another fact names it. For a memory file or a `claude-mem`
  observation or summary only:
  1. stop the unit;
  2. `memory-engine-cli erase --dry-run --fact <id> --with-receipt`: it must show `receipts=1`, and names every fact that
     would go, those derived from it included;
  3. the same without `--dry-run`, then start the unit;
  4. send the file again: a dry run, its review, then the write. The memory is `created`, with a new ID and none of the
     old one's history, or an identical one already in its Home is `reinforced`.

  Only the upload that created the memory is freed: another upload that reinforced it keeps its receipt, and stays a
  duplicate. The command refuses, and erases nothing, for a memory of a session (a final message or a compaction
  summary, from a transcript or a claude-memory export), whose turn its session's segment has already counted; for one
  no upload created; and for a forgotten text, which stays blocked: `unforget` it first. A memory already erased without
  the flag cannot be freed this way.
- **A whole host**: `memory-engine-cli erase --machine <host>`, with the unit stopped. It takes every row the host's
  uploads wrote, beside its live captures: events, facts, queue rows, activities, receipts and segments.

No source is deleted before its ingestion and a verified backup taken after it.

## Accepted residuals

- A synthetic user entry the transcript does not mark (neither `isMeta` nor an interrupt marker) imports as a prompt,
  in the event log only.
- A resume within 30 minutes stays in one segment, where live capture would have split it.
- A subagent's entry recorded in two files can still answer 409 when the server's redaction rules or the denylist changed
  between the two uploads: the stored copy no longer reads the same.
- A fork copied into the same file under another Claude Code version answers 409: its entries keep their IDs and their
  digests differ.
- An `erase` of the first machine takes a memory a second machine's copy reinforced.
- A tombstone matches the text as stored, so a text forgotten under one denylist and re-imported under another is not
  blocked.
- A subagent file uploaded long after its parent's can find the parent's segment ended and import as late events:
  stored, with no segment change (ADR-0020 §5, rule 1).
- Plugin stores:
  - a session's last turn gives a stop whether or not it completed: the store keeps no stop reason;
  - a synthetic user message claude-memory does not mark (a compaction summary, a command echo) imports as a prompt,
    in the event log only;
  - a task notification that arrived mid-turn splits that turn in two, and the stop it gives is the store's own: live
    capture keeps the notification turn's stop and its final-message fact, and never stores the prompt;
  - a re-export of a grown session whose last turn gained assistant messages adds a second stop for that turn;
  - a row edited at the source between two exports collides and stops its file;
  - a project file over 256 MiB is refused whole;
  - a store row in the minute before a live session's first event is dropped, and one recorded more than a minute
    before its own live twin imports twice;
  - a transcript uploaded after its store's rows doubles that session's prompts, stops and final-message memories.
