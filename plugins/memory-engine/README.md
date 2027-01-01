# memory-engine plugin for Claude Code

Captures every Claude Code lifecycle event that [ADR-0020](../../docs/design/adr/0020-harness-neutral-lifecycle-api.md)
maps, queues it in a local outbox, and delivers it to a memory-engine server. Nothing captured is lost to a session
exit, a `claude -p` teardown, an offline machine or a server restart: an event leaves the outbox only when the server
acknowledges it. It also gives the model memory-engine and knowledge-base tools over MCP, with a short skill that
tells it when to use them.

## Install

```sh
claude plugin marketplace add dutiona/memory-engine
claude plugin install memory-engine@memory-engine \
  --config me_url=https://memory.example.net --config kb_url=https://kb.example.net \
  --config dev_root="$(cd ~/dev && pwd -P)"
```

Or, inside Claude Code, `/plugin install memory-engine --marketplace dutiona/memory-engine`. Change the options later
with `claude plugin configure memory-engine@memory-engine`, then restart running sessions: until they end, events go
to whichever URL a session recorded last.

| Option | Meaning |
|---|---|
| `me_url` | The memory-engine server's base URL, `http://` or `https://`, printable ASCII. Until it is first set, events queue locally. Unsetting it later does not withdraw the URL already recorded: to hold delivery, delete `~/.local/state/memory-engine/outbox/endpoint`. No trailing `/`: a URL ending in `/` gives `//mcp` and breaks its MCP server, while the hooks tolerate it. An unset `me_url` shows `memory: unreachable` at every session start, even while the outbox drains to the endpoint recorded earlier. |
| `kb_url` | Optional. The knowledge-base server's base URL, without a trailing `/`. Its server stays unavailable until it is set; an unset URL fails that server alone. |
| `dev_root` | Optional. The machine's dev root: an absolute path in printable ASCII without space, `"`, `%` or `\`. Any other value is ignored. It must be its physical path, as `pwd -P` prints it: a dev root reached through a symlink gives remote-less projects no key, on both channels. |

The plugin captures sessions from now on. To send the ones before it to the server too, see [Into a
server](../../docs/usage/bootstrapping-sessions.md#into-a-server).

The helper lives in `libexec/`, not `bin/`: the hooks run it by path, and Claude Code 2.1.337's `claude plugin validate
--strict` refuses a plugin with files in `bin/` (claude.ai does not accept one).

## The token file

Each machine has its own token, in `~/.config/memory-engine/secrets/token`: mode 0600, the token and at most one
line feed. It is written once, when the machine is set up, and is never part of the plugin's configuration. The
helper reads it at send time and hands it to `curl` on standard input, so it reaches no command line and no queued
file. Until the file exists, events queue and every session start shows `memory: no token file`.

## The session start

The `SessionStart` hook queues its event like every other hook, starts the flush, then makes one read of the server's
`POST <me_url>/lifecycle/context` with the queued event's headers, the machine's queued and parked counts and the hook
input as its body. What the hook prints is the status line the interface shows, and, when the server answers, the block of
recalled memories that goes into the model's context (the block is the server's: see Session-start context in
[`docs/reference/mcp-server.md`](../../docs/reference/mcp-server.md)). The read has `curl` limits of 3 s to connect and 4 s in
all, one try and no redirect, inside the hook's 8 s. The connection, its TLS handshake included, gets that much because the first one
after a laptop wakes also waits for the VPN tunnel. So a start waits at most 3 s for a server that is away. Exactly one of these comes out:

| Output | When |
|---|---|
| The server's JSON, as it is | A 200 whose media type is `application/json`. Its `systemMessage` is the status line, e.g. `memory: OK; outbox 2 queued, 1 parked`. The second line the server adds for the kept block (below) is not printed. |
| `memory: unreachable` | No answer in time, a refused connection, `me_url` unset or not an `http://` or `https://` URL, or the hook could not copy the event for the read (no read is made). |
| `memory: token rejected` | A 401 or 403. |
| `memory: error N` | Any other status N, and a 200 with no body or of another media type, a type with a leading space included (`N` is 200 then). |
| `memory: no token file` | The token file is missing, empty or unreadable. No read is made. |

The last four are fixed lines, made by the hook, with `; outbox Q queued, P parked` appended when either count is not zero.
Q counts only events queued two minutes or more: one captured just before the start is still being delivered.
The status line is the only text the user sees. The read cannot lose the event: it is queued before the read and leaves the
outbox only on the server's acknowledgement.

### The kept block

The hook keeps each project's last block of memories, and shows it when a later start's read gets no usable answer:
`unreachable`, `error N`, or a server that ran out of time. The status line then dates it, and the block's first line tells the model that
the memories may have been corrected or forgotten since:

```text
memory: unreachable, showing memories of 2026-12-25T14:10:05Z; outbox 2 queued, 0 parked
```

A kept block is a private file on this machine, at most 24 hours old when shown, and shown only to the same project, against
the same server and with a token. It is deleted when the server answers that it has nothing to offer. All projects' blocks
are deleted when the server rejects the token, and as soon as a session on this machine calls the plugin's `forget`. A forget
made on another machine, or an administrator's erasure, does not reach the file: the memory can still show here for up to
24 hours, only while the server gives no answer. To drop every kept block by hand: `rm -r ~/.local/state/memory-engine/blocks`.

## The memory files

Claude Code keeps what a session saves for later in a folder of `.md` files, one folder for each repository, on that machine
only. When a session ends in a repository, the plugin brings the server in step with that folder:

- It sends the folder when a file in it changed since the server last confirmed it, and once a week in any case. It always
  sends the whole folder, so that a lost sending is put right by the next. The index `MEMORY.md`, subfolders and symlinks are left out.
- A changed file replaces its earlier text on the server, which stays as history. A deleted file is set aside, not erased.
- **No session start shows any of it.** `recall` finds it.
- The hook only leaves a note under `files/`. The background flush reads the folder, after the events. Without an answer the
  note stays, and is tried again after ten minutes, five times in all.
- A folder over 8 MB is not sent, and neither is one that was always empty. A session outside a repository sends nothing,
  and neither does a repository with no remote outside the dev root, which the server could file nowhere.

`memory-engine-cli status` on the server says for each machine how many files are in step, refused, replaced and set aside, and
when the last folder was sent. That date standing still is the sign to look for: the plugin finds the folder by Claude Code's
own rule for its name (`~/.claude/projects/<path with dashes>/memory`, or under `CLAUDE_CONFIG_DIR`). It does not find
one that a setting puts elsewhere, or whose repository path is over 200 characters.

Memory files hold personal notes. They go to the same server, with the same token and the same redaction there, as every
message of a session does.

## The lane

A session can declare the lane it works in (a slug such as `me-1209`, or a provisional label that starts with `~`). The
declaration is a file written by my-dotfiles, never by this plugin, and the contract is
[dutiona/memory-engine#1209](https://github.com/dutiona/memory-engine/issues/1209#issuecomment-7604237030):

```text
~/.local/state/agent-lane/claude-code/<session ID>
```

Every hook that queues an event reads the file's first line and stamps it as the `ME-Lane` header, percent-encoded as the
project facts are. The file is read on every hook and never cached, so an amendment shows on the next event; an event
delivered later keeps the lane it was captured with. The session ID is `CLAUDE_CODE_SESSION_ID`, which must match
`[A-Za-z0-9][A-Za-z0-9_-]{0,127}` or no file is read. No file, an empty first line, a line over 256 bytes, a symlink, a
file that is not a regular file the user owns, or no session ID mean no lane and no header; none of them fails the hook,
and a missing lane never says which. A lane the server judged bad is dropped there and flagged as `project.dropped.lane`.
The MCP servers send no lane: a plugin's `headersHelper` gets no session ID (ADR-0020 §12).

## MCP servers

The plugin declares two HTTP MCP servers: `me` (memory-engine, at `<me_url>/mcp`) and `kb` (knowledge-base, at
`<kb_url>/mcp`). Claude Code shows them as `plugin:memory-engine:me` and `plugin:memory-engine:kb`. The skill
`skills/memory/SKILL.md` tells the model when to use them.

The model gets seven tools, and three more once the knowledge base serves them: `judge_query` (since its 0.2.0-rc.4),
`related_papers` (since its 0.2.0-rc.9) and `read_on` (since its 0.2.0-rc.12):

- `mcp__plugin_memory-engine_me__recall`
- `mcp__plugin_memory-engine_me__remember`
- `mcp__plugin_memory-engine_me__forget`
- `mcp__plugin_memory-engine_me__set_level`
- `mcp__plugin_memory-engine_kb__search_index`
- `mcp__plugin_memory-engine_kb__read_on`
- `mcp__plugin_memory-engine_kb__judge_query`
- `mcp__plugin_memory-engine_kb__related_papers`
- `mcp__plugin_memory-engine_kb__ingest_text`
- `mcp__plugin_memory-engine_kb__ingest_url`

Each MCP connection runs `libexec/me-hook headers me` or `libexec/me-hook headers kb` (Claude Code's `headersHelper`). The
helper reads the token file at every connection, and Claude Code re-runs it when a tool call gets a 401, so a rotated
token is picked up without restarting the session. `me` receives the token, `ME-Harness`, `ME-Client-Version` and the
project facts of the session's project directory (`CLAUDE_PROJECT_DIR`, which a `cd` does not move), plus the dev root
in a static header; `kb` receives the token only. The helper sends only a token of the right shape (`me_` and 32
letters or digits) and writes nothing. Claude Code's `--debug` output can show the `Authorization` header it prints.

Check the servers with `claude mcp list` from a project directory. Allow rules for the tools are
`mcp__plugin_memory-engine_me` and `mcp__plugin_memory-engine_kb`; the plugin ships none.

## The outbox

Everything lives under `~/.local/state/memory-engine/`, directories 0700 and files 0600:

| Path | Content |
|---|---|
| `bin/me-hook` | A copy of the helper, refreshed by every hook. The watcher runs it. |
| `outbox/<id>/body`, `outbox/<id>/headers` | One queued event: the hook input byte for byte, and the curl header file holding its envelope |
| `outbox/rejected/<id>/` | An event the server refused, or never answered, kept for ever |
| `outbox/head` | The oldest event, when it got no answer: its ID, how often that happened with the server up, and when |
| `outbox/endpoint` | The server URL the hooks recorded |
| `outbox/seq/`, `outbox/tmp/`, `outbox/lock/` | Seq reservations, files being written, the flusher's lock |
| `blocks/<hash>` | One project's kept block: a line with its time, the server and the project facts, then the memories. The name is git's hash of the project root |
| `files/<hash>/` | One memory folder: its path, the note that it is to be sent, and the fingerprint of what the server last confirmed. No text of a file |
| `forgot` | The time of the last `forget` on this machine: no block of an earlier start is kept or shown |

`<id>` is `<epoch>-<seq>-<pid>`, so the queue lists in delivery order. Queued bodies are not redacted (the server
redacts): they stay on the machine, like Claude Code's own transcripts.

A flush sends the oldest event first and reacts to each answer as ADR-0020 §3 says: a 204 removes the event; 400, 409,
413 and 422 move it to `rejected/` and the flush goes on; anything else ends the flush and keeps the queue.

An event that gets no answer (none at all, a 408, a 502 or a 504) must not hold the later ones for good. Before it is sent again, the
flush asks the server for a sign of life, with an empty request that stores nothing. No sign is an outage: the queue waits, in
order. With one, the event is sent again, the second of these tries and later ones a minute apart at least, and after five it moves to
`rejected/`. The next session start counts it: `outbox 0 queued, 1 parked`.

To replay a parked event after a server fix, move it back: `mv ~/.local/state/memory-engine/outbox/rejected/<id> ~/.local/state/memory-engine/outbox/`.

Every hook starts a flush in the background. That flush may or may not outlive a `claude -p` run (both were observed);
whatever it does not deliver stays queued and goes with the next hook or with the watcher. Requests go straight to the server, never through a proxy, so
the token reaches nothing else.

## The watcher

A per-machine timer, installed by my-dotfiles, delivers what a machine queued while no session was open:

```sh
/bin/sh ~/.local/state/memory-engine/bin/me-hook flush
```

It needs no argument and no environment, and exits 0; 1 only when it can find no state root (no HOME, and not run from
the stable path).

## Upgrading from 0.5.3

`claude plugin update memory-engine@memory-engine` with no session open, once the server runs the release after
memory-engine 0.2.0-rc.21: an older one answers 404 to the [memory files](#the-memory-files), and each session's end asks
again. 0.6.0 sends them, and gives a session start's connection up to 3 s of its 4 (#1438), so a laptop that just woke
gets its memories; a server that is away costs a start up to 3 s instead of 1. The options, the token file and the outbox
are unchanged.

## Upgrading from 0.5.2

`claude plugin update memory-engine@memory-engine` with no session open, before or after either server's own upgrade.
Only texts changed: the memory skill names two more tools of the knowledge base, `related_papers` and `read_on`, and
says to go on without them where an older one lacks them. It also has the session pass on a warning about an ingested
page. The hooks, the options, the token file and the outbox are unchanged.

## Upgrading from 0.5.1

`claude plugin update memory-engine@memory-engine` with no session open, before or after the server's own upgrade. Only
texts changed: the memory skill says what the prompts beside a `recall` are, which a server from memory-engine
0.2.0-rc.19 on answers with, and this page says how to send the sessions from before the plugin. The hooks, the options,
the token file and the outbox are unchanged.

## Upgrading from 0.5.0

`claude plugin update memory-engine@memory-engine` with no session open, before or after the memory-engine server's own
upgrade, but only once the knowledge base runs v0.2.0-rc.8 or later: the memory skill now revises a text under its own
name, and an older knowledge base would keep the earlier text current beside it. 0.5.1 also puts aside an event the
server never answers, so the events behind it are no longer held for good. The options, the token file and the outbox
are unchanged, and the next event replaces the watcher's stable copy.

## Upgrading from 0.4.1

`claude plugin update memory-engine@memory-engine` with no session open, once the server runs memory-engine 0.2.0-rc.14 or
later: an older server ignores the request for a block to keep, so nothing is kept and every start shows what 0.4.1 shows.
0.5.0 adds [the kept block](#the-kept-block) and a second hook on the plugin's `forget` tool; the options, the token file,
the outbox and the watcher's stable copy are unchanged.

## Upgrading from 0.4.0

`claude plugin update memory-engine@memory-engine` with no session open. 0.4.1 reports only events queued two minutes
or more at session start, and waits up to 4 s for the context read (the hook's timeout is 8 s) to match memory-engine
0.2.0-rc.13's session-start budget (#1270). Against an older server the read simply ends sooner. Nothing else changes.

## Upgrading from 0.3.0

`claude plugin update memory-engine@memory-engine` with no session open, and only once the server runs memory-engine
0.2.0-rc.9 or later: a server that predates the lane ignores `ME-Lane`, answers 204 and the client deletes its only copy,
so every lane captured meanwhile is lost (never an event). 0.4.0 changes nothing else: the options, the token file, the
outbox and the watcher's stable copy are as before, and a machine with no lane file sends the same headers as 0.3.0.

## Upgrading from 0.2.0

`claude plugin update memory-engine@memory-engine` with no session open. 0.3.0 adds the session-start context read and
moves the helper from `bin/` to `libexec/`; the options, the token file and the watcher's stable copy are unchanged.

## Upgrading from 0.1.0

With no session open:

```sh
claude plugin update memory-engine@memory-engine
claude plugin configure memory-engine@memory-engine   # set kb_url; check me_url and dev_root
claude mcp list                                      # from a project: both servers connected
```

`me_url` takes no trailing `/`, and `dev_root` is reset from `pwd -P` if it goes through a symlink. Then remove any hand-written user-scope MCP server for memory-engine
(`claude mcp remove <name> -s user`) and replace allow rules that name its tools, before the next session; otherwise the
model sees every tool twice. Its calls carried no project fact, so what was remembered through it sits in the machine's
unscoped bucket; a session outside any project can raise one with `set_level` to `user`, and a session of the project
can then bring it down with `set_level` to `project` (ADR-0020 §8). A machine not yet updated keeps capturing unchanged.

## Rolling back

Roll back with a later release that removes the servers: `claude plugin disable` would stop capture too. Memories,
forgets and call records stay on the server, and the outbox is untouched.

## Requirements

Claude Code 2.1.332 or later for the MCP servers. POSIX `sh`, git 2.31 or later (`--path-format`), curl 7.55 or later
(`-H @file`). The tests also need `python3`, `pgrep` and `openssl`.

## Tests

```sh
sh plugins/memory-engine/tests/run.sh                     # the shell suite; also under macOS /bin/sh
python3 -I plugins/memory-engine/tests/latency.py         # a capture's p95, against the 50 ms budget
ME_TEST_CLAUDE_TOKEN_FILE=<file> [ME_TEST_KB_DIR=<knowledge-base checkout>] sh plugins/memory-engine/tests/real-claude.sh
```

`real-claude.sh` runs real `claude -p` sessions under a scratch HOME against a local stub server. Its token file holds
a token from `claude setup-token`; the script never reads your own Claude Code credentials. It needs the
`memory-engine-mcp` and `memory-engine-cli` binaries (`cargo build --workspace --locked`; `ME_TEST_ME_BIN` overrides the
path). Its phase S runs a session start and its `--resume` against a local memory-engine on a loopback port: the status
line and block of the session start appear in the `--output-format stream-json --include-hook-events` stream, every
event the hooks reserved reaches the server, and the resumed session gets its own context and keeps capturing. Its phases
M and L run the plugin's MCP servers against that memory-engine and a local knowledge-base; they need
`ME_TEST_KB_DIR`, a knowledge-base checkout whose `.venv` was synced with `uv sync --locked`, and are skipped without it.

## Releasing

Bump `version` in `.claude-plugin/plugin.json` and `ME_VERSION` in `libexec/me-hook` together; the `version` test checks
that they agree.
