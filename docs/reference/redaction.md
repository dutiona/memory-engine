# Redaction

memory-engine redacts known secret formats on every write path before anything is stored, embedded or handed to a
consumer's callback (#1024). This page holds the rules, the paths they cover, the capture contract for tool calls and
the two counters. The code is `crates/memory-engine/src/redact/`.

## Rules

A detected secret is replaced by `[REDACTED:<rule>]`. Private keys go first, each as one block
([below](#private-keys), #1319). Then the detectors run in priority order; an earlier one wins an overlap.

| Priority | Rule | Matches |
|---|---|---|
| 0 | `denylist` | A literal of 4 bytes or more from the author's denylist file (`ME_REDACT_DENYLIST_FILE`). Every write path takes it (#1356), and the session-start reads; [its reach](#the-denylists-reach) names what it leaves alone. |
| 1 | `machine-token` | `me_` and exactly 32 base62 characters, with no `[0-9A-Za-z_]` on either side (ADR-0020 §4). `me_types::Fact` is untouched. |
| 2 | provider prefixes | A prefix below at a token boundary, 20 bytes or more in all. |
| 3 | `connection-string-password` | The password of a `user:pass@` URL authority. |
| 4 | `hex-secret` | A run of 32 or more hex digits whose preceding word holds a secret key word (`key`, `token`, `secret`, `password`, …); in a JSON value, the member's key counts as that word. |
| 5 | `high-entropy` | A token of 20 or more characters of the secret charset at 4.3 bits per character or more. |
| 6 | `password-assignment` | The value given to a password or token name: `password: v`, `PASSWORD=v`, `--password v`, `{"password": "v"}` ([below](#password-assignments), #1186). |

| Rule | Prefixes | Body |
|---|---|---|
| `aws-access-key` | `AKIA` | token |
| `github-pat` | `ghp_` | token |
| `github-fine-pat` | `github_pat_` | token |
| `github-token` | `gho_`, `ghu_`, `ghs_`, `ghr_` | base62 |
| `openai-key` | `sk-` | token |
| `google-api-key` | `AIza` | token |
| `slack-token` | `xoxb-`, `xoxp-`, `xapp-` | token |
| `jwt` | `eyJ` (needs a dot past the prefix) | token |
| `sendgrid` | `SG.` (needs a dot past the prefix) | token |
| `huggingface-token` | `hf_` | base62 |
| `tailscale-key` | `tskey-` | token |
| `gitlab-pat` | `glpat-` | token |
| `stripe-key` | `sk_live_`, `rk_live_` | base62 |
| `npm-token` | `npm_` | base62 |
| `pypi-token` | `pypi-` | token |
| `age-secret-key` | `AGE-SECRET-KEY-1` | token |
| `supabase-token` | `sbp_` | base62 |
| `docker-pat` | `dckr_pat_` | token |
| `digitalocean-token` | `dop_v1_` | base62 |

A token body holds alphanumerics and `. _ - + / =`; a base62 body holds ASCII alphanumerics only, because those
providers document one, so an identifier such as `npm_config_user_agent` stays readable.

Never redacted:

- Email addresses.
- Link contents (`scheme://` and the RFC 3986 characters but `'(),;`), query keys included: only private keys and rules 0, 1 and 3
  apply to a match that starts in a link's body, after its `://`, and its userinfo is not part of it (owner ruling,
  2026-11-17). A token glued to a URL with no separator (`AKIA…https://`, `ghp_…/https://`) starts before the body,
  so it is redacted; its placeholder then keeps the link, so a later pass leaves the link's content alone (only a
  placeholder of a rule the engine emits does; any other bracketed text opens no link).
- An event's capture context (`redact::PROVENANCE_KEY`, `project`) when it has exactly the shape the MCP server writes:
  its strings get the machine-token rule only, because the other rules misread ordinary paths (a dot-free root holding
  a UUID, a checkout named `sk-learn-tutorial-2024`) and scrubbing a fact the project key is derived from would merge
  distinct projects. Any other shape under that key is scrubbed normally.
- A declared machine's name (#1136): the top-level `machine` member of an event payload or of a fact's metadata,
  when it equals a name the engine was built with (`MemoryEngineBuilder::machines`; the MCP server passes its token
  file's). It is that machine's identifier, which `erase --machine` matches, so a long random-looking name (which
  reads as high-entropy) is kept as written and never counted. The same name anywhere else, a `machine` nested
  deeper, or a `machine` no deployment declared, is content and takes every rule.

**The fixpoint.** One pass can leave a remainder the next one catches, so write paths call `scrub`, which repeats
passes until one changes nothing, at most 8. A text that does not settle is refused with
`ConflictError::Redaction("redaction did not settle; nothing was stored")` and nothing is written; an import counts such
an item as refused and goes on. Each scan is one pass plus binary searches, so its cost is bounded by the 1 MiB write limit.

Two memories that differ only by a redacted secret become the same text, so a forget's tombstone of one also keeps the
other out.

**JSON.** In metadata, tool inputs and event payloads, every string and every object key takes the same rules, the
denylist included: a key is content too. Keys that redact to one text keep every member,
the later ones in key order renamed `~1`, `~2`, …. A key the core writes itself is the record's schema and is never
rewritten, only its value: an event payload's own member names (they take every rule but the denylist), a stub's
`sensitive_path`, and a memory file's metadata names at its top level (`source`, `file`, `name`, `description`,
`memory_type`, `route`); any other metadata key, nested ones included, is the caller's and is redacted. A tool input's
own keys are scrubbed when the call is captured.

## Private keys

A private key becomes one `[REDACTED:private-key]`. The rule runs before every other, the denylist included, because a match
inside a key's body would otherwise save the rest of it. knowledge-base ports this section, and the shared fixture's `key-`
cases pin it.

A *marker* is `-----BEGIN L-----` or `-----END L-----`, anywhere on its line, where `L` is 1 to 64 ASCII letters, digits and spaces. It
is private when `L` holds `PRIVATE KEY`: RSA, EC, PKCS#8, OpenSSH and PGP keys. A *run* is as many `[A-Za-z0-9+/=]` as follow one
another. Lengths count characters.

- **A whole key** is a private BEGIN whose next marker is a private END. It is taken with both markers when its runs of 16 or
  more make up at least half of what stands between them. Indentation, line numbers, a diff's `+`, armor headers and line
  breaks written as escapes do not outweigh a key's lines; prose or code that only names both markers does, and stays.
- **A key cut short** has no END. Its BEGIN is taken with the runs of 40 or more that follow it, each within 16 characters of
  the last and with no `://` before it.

It applies inside a link too: a key glued to one is still a key. A marker alone is no secret and stays. **Left by choice:** the last line of a cut key when it is under 40 characters; a cut
key with armor headers; a piece of a key without its BEGIN, whose long lines `high-entropy` judges; PuTTY's `.ppk` and OpenVPN's
static keys, judged the same way. **Taken by choice:** a sample key, a drawn body (`AAAA…`) included. A certificate's, a public
key's or a signature's long lines read as `high-entropy`, though they are no secret.

## Password assignments

A password a person chose has no format to recognise, only the name it is given to. Rule 6 reads that name and judges the
value. It runs last, so nothing an older rule takes changes its placeholder, and when a text is in doubt it stays as
written: a redacted variable name or sentence loses a memory's meaning. This section is the rule, which knowledge-base
ports; the shared fixture's `assign-` cases pin each clause.

**The rate.** On 300 invented texts (code, configuration, shell, English and French prose, documentation placeholders) by
an author who had not seen the rule. This is the first score, taken before the review; the edges the review then fixed left
it the same:

| | Count | Rate | 95 % interval |
|---|---|---|---|
| Texts without a secret that lost words | 3 of 205 | 1.5 % | 0.3 to 4.2 % |
| Secrets caught, by this rule alone | 83 of 105 | 79 % | 70 to 86 % |

The three losses are a locale file (`password: "Kennwort"`), a policy (`password: rotate-90d`) and a file of validation
patterns (`token: "^[a-f0-9]{40}$"`). The texts are set D of `tests/fixtures/password-assignments.jsonl`; sets B and C, by two other
authors, were read while the rule was written and measure nothing. `password_assignment_rate` fails when a change damages another
text of any set or catches one secret fewer.

**Definitions.** Digits, letter case and names are ASCII. A *letter* is an ASCII letter or any other character outside ASCII
that is no white space. *White space* is Unicode's `White_Space`, which leaves out U+001C to U+001F. Lengths count
characters. A *symbol* is one of `!@#$%^&*+?~`.

**Name.** A run of `[A-Za-z0-9_-]`, not right after `[REDACTED:`. It splits into words: upper-case letters that no lower-case
one follows (`API` in `APIToken`), lower-case letters with at most one upper-case letter before them, digits. Digits, `_` and
`-` at its end are dropped, and its last word decides, in any case:

- a password name: `password`, `passwd`, `pwd`, `mdp`, `passphrase`, a word that ends in `password` or `passwd`
  (`PGPASSWORD`), `passe` after `mot de`;
- a token name: `token`, `secret`, `apikey`, `pass`, `sshpass`, `key` after `api`, `secret` or `access`. `pass` and `sshpass` are
  password names in the environment form.

The words before the last one may also stand before the run, as whole runs of ASCII letters one space away (`API key`, `mot de passe`).

**Separator.** On the same line, after closing quotes (backticks included), backslashes, `*` or `]`: `:`, `=`, `:=` or
`=>`, but not `==` or `::`; or the space after a `--flag`. Spaces, tabs, U+00A0 and U+202F may surround it, and
Markdown's `**` before a space or a tab is skipped.

**Value.** After a quote, which backslashes may escape: up to the same quote after as many backslashes, on the same
line, where backslashes that end the value itself, doubled as that level of quoting writes them, do not count; quotes
and their backslashes stay. Else up to white space, a quote or a backslash, or before one of `,;&|` that a new
assignment follows, without trailing `,;.:)}]*>|`; a run of over 520 characters is no value. A new assignment is an
ASCII letter or `_`, then name characters, dots and spaces up to a `=` or `:` (`User Id=`), within 40 characters,
spaces and tabs before it included. Its form is *environment* (upper-case name, nothing around the `=`), quoted or
not; else *quoted*, after a flag too; else *flag* or *bare*. Backticks are bare, and a command after an environment
name. A name closed by a quote takes a quoted value only (`"password": 864000` is kept).

**Never redacted:**

- a value under 4 or over 512 characters, of at most two distinct characters (letter case aside), without a letter or digit, or that ends in an ellipsis;
- a reference: it starts with one of `$ % < { [ ( /`, with `./`, `../` or `~/`, with a link's scheme (`HTTPS://…`, `s3://…`), or with
  two or more lower-case letters, a colon and no space (`arn:…`);
- a placeholder: it holds, where no ASCII letter precedes it, `your`, `votre`, `change`, `example`, `exemple`, `placeholder`,
  `replace`, `todo` or `redacted`, so any rule's own placeholder too;
- a value whose leading `[A-Za-z0-9-]`, hyphens dropped, is `true`, `false`, `null`, `none`, `undefined`, `required`, `optional`, `string`,
  `text`, `boolean`, `number`, `integer`, `unknown`, `hidden`, `disabled`, `enabled`, `empty`, `prompt`, `sha256`, `sha512`, `bcrypt`, `scrypt`,
  `argon2id` or `pbkdf2`;
- a value that holds `passw`, `secret`, `token` or `de passe`, unless it has a digit and is quoted, or has a digit and a symbol under a
  password name.

**Otherwise redacted when:**

- it holds white space, or `\n`, `\r` or `\t` written as escapes: only quoted, in the environment form of a password name or under
  `passphrase`;
- it is all digits: 6 or more, under a password name;
- it is unquoted: it holds none of `(`, `[`, `<`, and as a flag's or bare value starts with none of `&*!@~-=:|?>`;
- under a token name: 8 characters or more with a letter and a digit, no identifier with `_`, no compound;
- under a password name: any value in the environment form; quoted with a digit or a symbol, or all letters; after a flag or bare, 6
  characters or more with a letter and a digit or symbol, and when bare no identifier with `_` and no compound that holds a `.` or starts
  with a digit.

A *compound* is lower-case words with at most three digits at their ends, joined by `-`, `.` or `_` (`color.accent.500`,
`12-character`).

**In JSON**, the name is read at the end of a member's key (`db.password`), and its string is the quoted value, read
once the string itself has been scrubbed. Numbers, arrays and nested objects under a password name are walked as any
other.

**What it leaves, by choice:** an unquoted plain word or phrase (`password: otterpop`); a quoted phrase under a plain `password` name,
which reads like an interface message; a password that starts with a placeholder word (`changeit77`); quoted words joined by `-`, `_` or
`.` with neither digit nor symbol; a bare value with `_` or a leading symbol; digits under 6 or under `pass`; a token under 8 characters or
without a digit; typed declarations (`TOKEN: &str = "…"`), `["--password", "x"]`, arrays, and a `name:` and its `value:` on two lines.
`-p hunter2`, `-u user:pw` and `Bearer x` are no assignment.

**What it damages, by choice:** a pattern or a hyphenated word with a digit given to a password name, as above; a variable with a digit (`password=value2`, which nothing separates from `hunter2`); one plain word in a
locale file, the price of `"password": "azerty"`; an interface message under `passphrase`; a long measure after a token name (`first
token: 1234.56ms`).

Rows stored before this rule keep their values. A memory forgotten before it no longer matches its tombstone if its text held an
assignment, since the same text now redacts to another one.

## The denylist's reach

The author denylist governs what is stored, and what is recalled and injected from the store. The engine holds it
(`MemoryEngineBuilder::denylist`), so every write path below stores its content without the listed names, whichever
tool, route or command brought it (#1356); the methods that also take a list add it to the engine's. A session-start read scrubs its recall-log row and
each injected item's header and content before the block is measured and rendered, so a memory stored before its name
was listed is injected without it.

No list, or an empty one, is a normal state: the built-in rules apply alone. The server reads `ME_REDACT_DENYLIST_FILE` once, at start. A file that
is named and cannot be read is a mistake: the server warns, starts, and applies the built-in rules alone to every
write, and refuses uploads. `memory-engine-cli status` [shows](cli-inspector.md) what became of the list at the server's last start.

It leaves alone:

- **Queries.** Embedding inputs are exempt (owner decision, 2026-12-10): the session-start retrieval seed and
  `recall`'s query reach the configured embedder without a denylist pass, and the search runs without one too; both take the
  built-in rules ([below](#queries)). The query that the log keeps loses the listed names.
- **The answer to a refused call**, which quotes the caller's own argument back to it. The record of the call keeps the
  message without the listed names.
- **Identifiers**: those of a [captured event](#captured-events), the name of a machine the engine declares, session
  and event IDs, scope paths, and the actor of a lane correction. The list holds host names, which are machine names, and a redacted machine
  would hide a row from `erase --machine`.
- **The `project` block** of an event, with the shape the server writes, and beside it the members of a tool call's
  record that code reads back: `call`, `tool`, `level`, `scope`, `project_arg`, `from` and `to`. They take the
  built-in rules. So **a listed name that is part of a project's path stays in that path**, there and in the project's scope. In any other
  payload these members are content.

## Write paths

Every `MemoryEngine` write method checks its raw size, then (after its open and writable checks, so `ReadOnly` still
wins, #972) scrubs its content fields and stores the scrubbed copy: fact content and metadata, event payloads, forget
and move records, forget reasons, checkpoint summaries and metadata, recorded embedder errors, tool activities,
cycle deltas, consolidation summaries, captured lifecycle events, backfill uploads and what `bootstrap` imports. `tests/redaction_write_paths.rs` reads every
public method of `crates/memory-engine/src/engine/` and fails until each is listed as gated, with its test, or exempt,
with its reason. A new write method must scrub its content and join the gated list.

Exempt, by reason:

- **No new text**: identifiers, numbers, edges, pins, lineage, decay pruning, archives, re-embedding stored text, and
  every read.
- **Restore and import**: `restore_json`, `restore_sqlite` and `memory-engine-cli import` load an operator-supplied ME
  snapshot as it is, because scrubbing its text would detach it from its stored vectors. A snapshot taken before this
  release restores its unredacted rows.
- **Not this store**: `record_insight` (the consumer's `InsightStream` stores it), `dump_state` (writes a file).

**Vectors the caller computed.** A write that brings its own vector is refused with `ConflictError::Redaction` when
redaction would change the text the vector was computed from: `add_fact_precomputed`, `resolve_conflict`'s candidate
and `DreamCtx::promote`. A listed name refuses it as a secret does. A clean write still succeeds, so the precomputed-vector API stays open; its metadata and
provenance, which are not embedded, are scrubbed.

**Cycle deltas.** `apply_cycle_report`, and `apply_unit_report` through the same gate, skips an `AddFact` or `Synthesize` delta whose text is not clean and counts it
in `ApplyResult.blocked`, like a tombstone-blocked delta (#1023): the window is still marked, so a deterministic
proposer cannot livelock on it. Quarantine reasons, promotion provenance, the report's own `method_version` (kept in
the cycle history) and every metadata leaf are scrubbed. Every raw bound is checked before a delta is read: an
oversized delta is skipped as blocked, while an oversized quarantine reason or report label becomes an omission
marker, so the action still applies. The 1 MiB bound admits caller text: the engine's own annotations (a quarantine's
envelope, the cycle's `dream_cycle` stamp) may take a fact already at the limit a few dozen bytes past it.
Consolidation scrubs its `SummaryGenerator`'s output before embedding it. `LlmDreamCycle` embeds its proposer's
summaries below the facade, so `redact::ScrubbingProposer` wraps a proposer with the denylist and scrubs each summary (dropping a group
whose summary exceeds the write limit or does not settle); `memory-engine-cli consolidate --backend llm` uses it. A
library caller that builds its own `LlmDreamCycle` without the wrapper embeds raw summaries, though the core still
refuses to store them.

**Nightly reports** (#1289, [the nightly job](mcp-server.md#the-nightly-job)). A kept unit holds no memory text: memory and
segment IDs, similarities and other numbers, times, fixed phrases, and for a failed unit the class of its error, never
its message, which may quote a memory. So `commit_unit`, `fail_unit` and `keep_nightly_run` have nothing to scrub. The
names a report is shown with (scope paths, machine names, session IDs) are read from their own rows for the answer and
for `status`, and are never stored in a `nightly_units` row.

## Tool calls

`record_activity` applies ADR-0020 §6's capture contract:

- **Redact, then cut.** The input and the result are scrubbed, then cut to 512 bytes of UTF-8, back to a character
  boundary (`redact::cut`). The cut is then settled: a cut inside a word can expose a match the whole word did not
  hold, so it is scrubbed and cut again until nothing changes, and a later scrub can never grow it past the cap. An input whose compact JSON fits stays JSON; a longer one is stored as a JSON string of its
  first 512 bytes. The cap applies to the decoded text; its JSON encoding may be longer. A promotion is built from the
  scrubbed result, so its own 200-byte cut also follows redaction. An `OutcomeClass::Other` text is redacted, then
  cut, like the result, on a stub too.
- **The tool name** is redacted too, never cut, on a stub as well (#1135): two calls whose names differ only by a secret
  merge, as their inputs do. A name over the 1 MiB write limit is refused, and nothing is written.
- **Deduplication** hashes the scrubbed, uncut input: two calls that differ only by a secret merge, and two long inputs
  that share their first 512 bytes stay two rows.
- **Over 1 MiB.** A raw input, result or `Other` outcome over the write limit keeps a redacted excerpt: its first
  1 MiB (back to a character boundary; an input's compact JSON) is scrubbed, then cut to 512 bytes as above, so the
  excerpt is as redacted as a small one. The rest is never scanned, which is safe because a secret that starts in the
  first 512 bytes ends far below the window's end. An input that large never deduplicates (its hash is a per-call
  random stand-in, so no digest of the content is kept), and such a result is never promoted. The call is still
  recorded. An input's excerpt is read from its compact JSON, so a secret there is matched as the compact form spells
  it, not leaf by leaf as a smaller input is.
- **Stubs.** A call whose `touched_paths` names a secret is stored as a stub: its input becomes
  `{"sensitive_path": "<token>"}` (the token as spelled, scrubbed and cut), it keeps no result, is never promoted and
  never deduplicates with an ordinary call. Session, scope, time and outcome are kept.

`touched_paths` holds each path token as the harness adapter found it and as the call spelled it (ADR-0020 §11); the
request's `cwd` is the call's working directory. The core judges each token as given and joined lexically with `cwd`.
The server never sees the client's file system, so symlink targets are outside the contract.

The classifier, `redact::is_sensitive_path`, is a port of my-dotfiles' live command guard (`guard/internal/rules/names.go`,
`IsSecret` for a spelled path) with its name table as tests: `.env` and `*.env` files, key and certificate extensions,
known credential files (`.netrc`, `.pgpass`, `credentials.json`, …), home credential stores (`.aws/credentials`,
`.kube/config`, `.docker/config.json`, ME's own `.config/memory-engine/secrets/`, …), and data files named or filed as
secrets (`token.json`, `secrets/x.yaml`). Templates (`.example`, `.sample`, `.template`) are exempt. Case and the
Unicode folds a case-insensitive file system applies are folded. Where it departs from the guard, because ME decides
what persists rather than what an agent may read:

- the server knows no client's home, so a home-relative store matches as a whole path or after any `/`;
- every file under a `.ssh` directory but public keys, `config`, `known_hosts*` and `authorized_keys*` is a secret, and
  so are `/etc/shadow` and `/etc/gshadow`;
- the guard's exemptions for my-dotfiles' own policy files are not ported.

Because a relative token is also judged inside `cwd`, every data or extensionless file touched in a checkout whose path
holds a `secrets`, `credentials` or `vault` directory is stubbed too.

## Captured events

`POST /lifecycle/events` ([MCP server](mcp-server.md#lifecycle-events)) hands the engine one neutral record per
event, and `MemoryEngine::record_lifecycle_event` redacts it before anything is stored, queued or embedded; the
redaction tripwire lists it as gated. Capture is not restore: a captured event is redacted even though it is the
client's own session.

- **A kept prompt reaches `recall`** (#1339). A main agent's prompt that says something by itself is also kept, as
  redacted, in the `prompts` table, and `recall` can show it to a later session of the same project
  ([the prompts of past sessions](mcp-server.md#the-prompts-of-past-sessions)). So a secret that redaction missed in a
  prompt, an unquoted plain-word password for instance, no longer only lies in the store: it can come back in an
  answer. A name on the author denylist cannot: `recall` applies the list again when it answers, so a prompt stored
  before the name was listed is shown with its placeholder, though its row and its full-text index still hold the
  name. `forget` on the prompt hides it and every prompt of its text; `erase --prompt` takes it out of recall for
  good; neither removes the text from the event log, which only `erase --machine` does.
- **Texts.** A prompt, a final message and a compaction summary are redacted and kept in full. They are bounded at the
  wire only, by the route's 16 MiB body limit (`LIFECYCLE_BODY_BYTES`): the engine applies neither the 1 MiB payload
  check nor the 1 MiB fact check to them, so a text that fits the body is stored whole after redaction, whatever the
  envelope fields, the provenance or the placeholders add to it. The engine enforces the same bound for any caller: a
  delivery whose `body_size`, or a record whose texts, exceed it is refused, and nothing is written. A memory made from
  such a text is embedded in chunks like any other, and a text over the embedder's input size is marked failed by the
  drain and stays found by full-text search.
- **Tool calls.** The tool name is redacted (a name over the 1 MiB write limit refuses the record), and the input and the result are redacted, then cut to 512 bytes, as for `record_activity`
  ([Tool calls](#tool-calls)): a call touching a sensitive path is a stub, and a text over the 1 MiB write limit keeps an
  excerpt of its first 1 MiB.
- **The payload.** It takes the event payload scrub: its `project` provenance block, when it has exactly the shape the
  server writes, and its identifier members (`machine`, `event_id`, `time`, `seq`, `harness`, `client_version`,
  `harness_version`, `kind`, `actor`, `agent_id`, `agent_type`) get the machine-token rule only; every other member
  gets every rule, `cwd` included. A directory name that looks high-entropy may therefore be over-redacted in the
  payload, which no key is derived from.
- **The author denylist.** Every content member of a captured event loses the names of the engine's
  [list](#the-denylists-reach), as an upload's does ([Backfill uploads](#backfill-uploads)): the prompt, the final message
  and its memory, the summary, the tool name, input and result (before the cut), `cwd` and a stub's path. Identifiers
  and the provenance block never do. A capture stored before the file was loaded or changed is not rewritten, and a redelivery of the same body
  is a duplicate.
- **Identifiers.** The event ID, the session ID and the agent ID are stored as sent, in columns and in the payload,
  never redacted; one the machine-token rule would change is refused with a 422, so no key and no column holds a token. The server's log names
  an event ID only after the machine-token rule too, on every path, so a token pasted into `ME-Event-Id` is not logged.
- **Quarantine.** A body that does not parse was never redacted, so a quarantine record holds no byte of it: the
  machine, the event ID, the client time as sent, the time of receipt, the harness, the byte size, the SHA-256 and the
  parse error as a class with its line and column, never the parser's message. The server logs the same and no more.
- **Counters.** Each captured event adds its findings to `redact_count` and each stub to `stub_count`, once its
  transaction has committed; a duplicate or a refusal counts nothing.

**Memory files** (#1432). `POST /lifecycle/memory-files` ([MCP server](mcp-server.md#memory-files)) hands the engine a whole
memory folder, and `MemoryEngine::sync_memory_folder` redacts each file's text, its name and its description with the built-in rules and
the denylist before anything is compared, stored or queued. So two names that differ in a listed name only count as one.

## Backfill uploads

`POST /backfill/uploads` ([MCP server](mcp-server.md#backfill-uploads)) imports a machine's copied history through
`MemoryEngine::import_backfill_from`, gated like `record_lifecycle_event`. Its events take exactly the
[captured events](#captured-events) rules, through the same code, the **author denylist** included, with one
difference: the server refuses every upload, dry runs included, when `ME_REDACT_DENYLIST_FILE` was unset or unreadable
at its start, so no dry run is reviewed under weaker redaction than its write would get. The `claude-mem` and
`claude-memory` plugin-store kinds take the same path: every row redacted with every rule and the denylist, a memory's
text and metadata with `scrub_metadata`, and their session IDs identifiers.

- **What the denylist reaches.** Every content member an upload stores: prompts, tool names, inputs, results and errors
  (before the cut), final messages, summaries, `cwd`, the upload's source, a memory's body and its frontmatter
  metadata, and a stub's path.
- **What it never reaches.** Identifiers: `machine`, `event_id`, `time`, `seq`, `harness`, `client_version`,
  `harness_version`, `kind`, `actor`, `agent_id`, `agent_type`, the session ID, and a memory's `metadata.machine`. The
  denylist holds host names, which are machine names, and a redacted machine would hide a row from `erase --machine`.
  They get the machine-token rule alone, in every event payload, never another rule (a 20-character machine name
  reads as high-entropy), and one the machine-token rule would change is refused.
- **The provenance block** keeps the machine-token rule alone, as for a live event: keys and ADR-0021's re-filing read
  it, so a denylisted name inside a project path stays in the provenance and in the report's `project`.
- **The report** holds no byte the store would not: its texts are the stored texts, its identifiers passed the
  machine-token rule, and a refused item is counted by its reason only. Its `redaction` member counts the placeholders
  of the stored texts by rule.
- **Counters.** A committed upload adds its stored items' findings to `redact_count` and its stubs to `stub_count`; a
  dry run, a duplicate and a refusal count nothing.

A tombstone matches a text as stored, so a text forgotten under one denylist and re-imported under another is not
blocked.

## Queries

The MCP `recall` tool scrubs its query before building its search terms and before embedding it, so a query quoting a
token searches for its placeholder, which is what a stored fact holds. `memory-engine-cli query` scrubs only the text
it embeds and keeps its FTS5 expression as typed (an unquoted placeholder is an FTS5 syntax error, and that text is
neither stored nor sent). No embedder receives a known token format from a query. The author denylist applies to the query
the recall log keeps, not to what is searched or embedded.

Upstream error bodies are quoted the same way: the embedder and proposer clients redact a body of at most 8 KiB whole,
then cut it to 1,000 bytes; a longer one is named by its status and size only.

## Counters

The store keeps two totals in its `config` table, shown by `memory-engine-cli status`
([CLI](cli-inspector.md)) and read by `memory_engine::read_redaction_counts`:

- `redact_count`: secrets redacted in text that was written. A forget's reason counts only when the fact was
  forgotten; a partial batch counts its stored records; a deduplicated activity counts the result it rewrote (its input
  only matched the row); an activity's input counts its findings past the 512-byte cut too.
- `stub_count`: activities stored as sensitive-path stubs, not counting their duplicates.

Uncounted: text scrubbed before the engine sees it (the MCP server's refusal errors and forget reasons,
`ScrubbingProposer`'s summaries, embedder and proposer error bodies) and a `recall`'s query as it is searched and
embedded; what the denylist replaces in the query that the log keeps is counted. The totals
start at 0 on upgrade, and a crash between a write's commit and its count undercounts that write. A cycle's counts
are taken just before its apply, so a forget that commits between the two can count the findings of a delta the
apply then skips.

## The shared fixture

`tests/fixtures/redaction-cases.jsonl` pins the rule set shared with knowledge-base: one pass of `redact::redact`
reproduces every case, and both repositories carry the file byte for byte, each pinning its `sha256sum` in a test. A
rule change is a pair of PRs, memory-engine first, both quoting the same digest; an edit of one copy alone fails that
repository's pin. A case named `json-…` holds a JSON document: the JSON walk (`scrub_json`) must also turn it into its
output, which pins the key-as-context rule for hex values (knowledge-base#626) and the redaction of object keys
(knowledge-base#652). Keys that redact to one text are each repository's own test, since one text pass cannot rename
them.

## Residuals

- Rows stored before this release, or before a name was listed, are not rewritten. `memory-engine-cli query '"<name>"'` finds
  the memories that hold a name, and `erase --fact <id>` deletes them. A name in an old event goes only with its machine.
- A redacted text can be longer than the text that was given, so it can pass the 1 MiB write limit, which is checked first.
- A caller can write the capture-context shape itself; its strings then get the machine-token rule only, and the members
  of a call record beside it (`call`, `tool`, …) the built-in rules only.
- The server's own log of a `recall` whose query could not be embedded can quote the embedder's answer, which can quote the
  query: it takes the built-in rules, not the denylist. Nothing of it is stored.
- Rows stored before #1136 keep a `machine` that a rule rewrote: `erase --machine` does not find them by machine
  (`erase --fact` does).
- A provider token typed into a project path or branch is stored, as one in a link is.
