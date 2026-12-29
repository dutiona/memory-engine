# Importing your session logs

Claude Code keeps every session as a log in `~/.claude/projects`. `memory-engine-cli bootstrap` reads those logs into a
memory store, so that you do not start from an empty one. It shows you what it would store before it stores anything.

The first part of this page is for a store of your own, which you search with the CLI or the library. **If you run a
memory-engine server,** read [Into a server](#into-a-server) instead, and do not point `--db` at its store: your sessions
look for memories under their own project, and would never find these. The command refuses such a store.

## What you need

- **The command**, built from this repository with [Rust 1.89 or later](../getting-started/installation.md):

  ```sh
  cargo install --git https://github.com/dutiona/memory-engine memory-engine-cli
  ```

- **An embedding model** behind an OpenAI-compatible endpoint, on your machine or elsewhere, for the import itself. The
  preview needs none. The examples use `nomic-embed-text` in Ollama, whose vectors have 768 dimensions.

## 1. Preview

```sh
memory-engine-cli --db memory.db bootstrap --jsonl-dir ~/.claude/projects --dry-run
```

Nothing is written, and `memory.db` need not exist. Each log that would add something has a line, then come the sums:

```text
-home-ada-dev-parser/0b7f….jsonl: 14 memories, 212 events, 1 redacted
…
Would import: 96 files, 3 with nothing new, 0 imported by an older release, 1 refused
  memories: 801 created, 0 reinforced, 0 kept out by a forget
  events:   14210 stored, 0 the store cannot take
  redacted: 23 secrets
```

**Look at the texts before you go on.** `--format json` gives every memory (up to 512 bytes of each) and, per log, up to
four prompts and four tool calls, exactly as they would be stored:

```sh
memory-engine-cli --db memory.db --format json bootstrap --jsonl-dir ~/.claude/projects --dry-run > preview.json
jq -r '.files[].memories[].preview' preview.json | less
```

`preview.json` holds your sessions' texts: keep it private, and delete it when you are done.

A preview looks at each log on its own. A forked session repeats entries of the session it came from, so they count in both
logs; the import stores them once.

### What is redacted

Keys, tokens, passwords and the like are always replaced, with `[REDACTED:<rule>]`, before anything is stored or sent to
the embedder. There is no way to turn this off. [Redaction](../reference/redaction.md) lists the rules.

No rule can know that a name, a client or a host is private. Put those in a file, one per line, and name it in
`ME_REDACT_DENYLIST_FILE`:

```sh
export ME_REDACT_DENYLIST_FILE=~/.config/memory-engine/denylist
```

The command says at each run how many of these are in effect; one shorter than 4 bytes is ignored. A session's ID is stored as it is.

## 2. Import

The same command, with a store to create and an embedder:

```sh
memory-engine-cli --db memory.db bootstrap --jsonl-dir ~/.claude/projects --create --embed-dim 768 \
  --embed-url http://localhost:11434/v1/embeddings --embed-model nomic-embed-text
```

The logs are only read. If the embedder cannot be reached, or fails, the memories are stored all the same: a search finds them by
their words. The command then exits 1 and prints the command that embeds the rest. A text that the embedder refuses for
good, one too long for it for instance, stays searchable by its words only, and the command says how many there are.

Then search:

```sh
memory-engine-cli --db memory.db query "why did we drop the cache"
```

With the same two `--embed-` flags, the search goes by meaning as well as by words.

## 3. Run it again, or take it back

Run the import again whenever you like, without `--create` and `--embed-dim`: it adds the new sessions, and the new turns of
those that grew. What is stored already is never stored twice.

To take the whole import back, with everything it stored:

```sh
memory-engine-cli --db memory.db erase --machine bootstrap --dry-run
memory-engine-cli --db memory.db erase --machine bootstrap
```

A memory that was there before, and that an imported memory file only reinforced, stays.

## Memory files

Claude Code also keeps notes, one per file, in each project's `memory/` folder. `--memory-dir` imports such a folder, with the
same preview, alone or beside `--jsonl-dir`:

```sh
memory-engine-cli --db memory.db bootstrap --memory-dir ~/.claude/projects/-home-ada-dev-parser/memory --dry-run
```

Every `.md` file under the folder is taken for a memory, but each `MEMORY.md` index, so name the `memory/` folder and not
`~/.claude/projects`, which can hold other Markdown files.

A log that a hook or a script keeps there is no memory either, and is skipped: a file of which at least half of the lines
that are not blank start with a date and a time, as `- [2026-10-05 14:00 UTC] …`. The report names each one. If one of them is a note of yours,
give it front matter (`---`, `name: decisions`, `---` at its top), and the next run takes it. A log that an earlier release
imported stays in the store until you forget or erase it. With `--server-url` it is the server that skips them, so an older
server still takes them.

## What is kept

| In the log | In the store |
| --- | --- |
| The final message of each completed turn | One memory, whole, dated by the message |
| A compaction summary | One memory, whole |
| Your prompts | The event log, and a [table of their own](../reference/mcp-server.md#the-prompts-of-past-sessions) for those that say something by themselves |
| Tool calls and their results | The event log, each text cut to 512 bytes; a call that touches a sensitive path keeps no text |
| Thinking, meta entries, task notifications, interrupted turns | Nothing |
| A memory file | One memory, typed by its frontmatter and dated by it, else by its name, else by its modification time; nothing for the index or an activity log |

A memory from a log is episodic, with an importance of 0.5. `--scope project:my-app` files a run under a scope of its own,
which `query --scope` can then search alone; without it, everything is at the root.

The event log makes the store larger than its memories alone: it holds every prompt and tool call. The import embeds the memories only. The prompts of
that table stay without a vector, and `status` counts them as waiting: nothing searches them yet.

## Into a server

With the Claude Code plugin (`plugins/memory-engine/README.md`), a session reads the memories of its own project and
yours. So the server must file each log under the project it came from. Run the command on the machine that holds the
logs, with a server that has a [list of names to hide](../reference/redaction.md#the-denylists-reach); an empty file is
enough:

```sh
memory-engine-cli bootstrap --jsonl-dir ~/.claude/projects --server-url https://memory.example.net --dry-run
memory-engine-cli bootstrap --jsonl-dir ~/.claude/projects --server-url https://memory.example.net
```

The machine's token is read from the plugin's token file; `--token-file` names another. **The logs travel as they are, for
a `--dry-run` too, and the server redacts them:** over `http://` to another host they travel in clear, and the command says so. The server
makes the vectors in its own time. A second run adds nothing, nor does a session that the plugin already captured.

### Which project a log goes to

The command reads the folder that the log names and asks `git` there, as the plugin does for a live session:

| The folder today | Where its logs go |
|---|---|
| A repository with an `upstream` or `origin` remote | The project of that remote |
| A folder without a usable remote | Where the plugin files that folder's sessions: pass `--dev-root` with the value of the plugin's `dev_root` option, or `--no-dev-root` if it has none. Without either, nothing is imported. When only the server finds a remote unusable, the files of that folder are refused and the others go on |
| A deleted worktree, under `.worktrees/` or `.claude/worktrees/` of a repository that is still there | That repository's project |
| Any other folder that is gone | Nowhere: the log is left out and listed with its old folder |

For a folder that moved, a new clone, or logs copied from another place, name the project yourself, one run per project:
`--jsonl-dir <the folder of its logs> --project <the project's folder today>`. Take care: a log filed under the wrong
project cannot be moved by sending it again.

Memory files go with `--memory-dir`, such as `~/.claude/projects/<project>/memory`: each goes to the project of the newest
log beside that folder.

### When the server refuses

A file that the server refuses is named with the reason, and the others go on. The command stops when the server gives no
answer, does not know the token or has no list of names to hide. What it wrote is kept: run it again to go on.

To take the import back, stop the server and erase the machine's rows, which takes the live sessions of that machine too:
`memory-engine-cli --db <store> erase --machine <name>`.

If you imported into a store of your own before and a server opens it now, send the logs to the server all the same: its
memories come beside the first ones, which no session reads. `erase --machine bootstrap`, with the server stopped, removes
the first ones alone.

## Limits

- A log over 512 MiB or 1,000,000 entries, or a memory file over 256 MiB, is refused whole and named in the report. So is a log in which an
  entry has changed since it was imported.
- The logs of subagents (`subagents/`) are left out.
- Only Claude Code's logs are read.
- A log read at the instant Claude Code writes its last message can leave a memory of that message's beginning beside the
  whole one, which the next run adds.

## From Rust

`bootstrap_directory` and `bootstrap_memory_directory` are the same import:

```rust
use std::path::Path;

use memory_engine::{BootstrapConfig, MemoryEngine};

let engine = MemoryEngine::builder(384).path("memory.db").build()?;
let mut config = BootstrapConfig {
    scope: Some("project:my-app".into()),
    dry_run: true,
    ..BootstrapConfig::default()
};
let preview = engine.bootstrap_directory(Path::new("logs"), &config).await?;
for file in &preview.files {
    println!("{}: {} memories", file.file, file.memories.len());
}

config.dry_run = false;
let report = engine.bootstrap_directory(Path::new("logs"), &config).await?;
println!("{} memories created", report.totals().created);
```

The memories wait for their vectors, which you give them:

```rust
use memory_engine::{Backoff, EmbeddingProvider, NextEmbedding, Settled};

while let NextEmbedding::Due(item) = engine.next_embedding().await? {
    let vector = embedder.embed(&item.content);
    let model = embedder.fingerprint();
    let settled = engine
        .settle_embedding(&item, vector, &model, Backoff::DEFAULT)
        .await?;
    if settled != Settled::Embedded {
        break; // see `Settled` for what each answer asks of you
    }
}
```

A file that is not on disk goes through `bootstrap::transcript::read_each` and `MemoryEngine::import_backfill_from`.

## Coming from an older release

Until 0.2.0-rc.17 this command extracted facts by keywords. Now one log gives the same memories as the server's upload
route:

- A memory is a turn's final message or a compaction summary, whole. Before, it was a prompt and its answers when a keyword
  matched, cut to 2,000 bytes.
- The same text in two sessions is two memories.
- Every memory has a date from which it is valid, that of its message.
- A session that an older release imported is left out, and the report counts it. `--reprocess` imports it too, but its old facts
  stay beside the new memories: start from a new store instead.
- A second run no longer reinforces the memory files it knows, and the same file, by name and text, in two folders is one memory.
- `--max-turns` is gone. In Rust, `bootstrap_session`, `SessionExtractor`, `KeywordExtractor` and their types, the
  `PersistenceClassifier` and embedder arguments, and the old fields of `BootstrapConfig` and `BootstrapReport` are gone.
