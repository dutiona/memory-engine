Reviewer: Claude (fresh code-reviewer subagent, no earlier context) via the Agent tool

~~~~
# Review of the plan for #1383

The plan rests on a correct reading of the code, and the change is small. I found no Blocker and no High. Two Medium findings need a plan edit: the byte-order mark breaks D1, and the planned server test proves less than it says.

I ran no build and no test. Beyond the repository, I read this machine's memory folders to test the rule, printing counts only. I also used `ls`, `wc`, `awk`, `sort`, `uniq`, `head`, `git log` and `git status`, which your tool list did not name; all were for reading only.

## Findings

### 1. Medium: a byte-order mark defeats D1
**Where:** `crates/memory-engine/src/bootstrap/memory_dir.rs:61-62` and `:112-119`

- **Cause:** `parse_memory_file` strips the mark before it calls `split_frontmatter`, which does not strip it. The plan's `is_log(text)` calls `split_frontmatter` on the raw text.
- **Input:** a file with a BOM, then `---\nname: decisions\n---\n`, then five lines `- [2026-10-05 14:00] …`.
- **Wrong outcome:** `split_frontmatter` finds no front matter, so the file is left out as a log. Front matter is the only way to keep such a file (D3), and it fails here.
- **In practice:** none of the 796 `.md` files in this machine's memory folders has a BOM, but the parser handles one on purpose.
- **Change to the plan:**
  - Move the BOM strip into `split_frontmatter`, which has one caller today.
  - Have `is_log` count over the body it returns when there is no front matter. This also fixes a first dated line hidden behind a BOM.
  - Add one guard test: BOM, front matter and log lines are imported.

### 2. Medium: the planned server test cannot prove "no table changes"
**Where:** `crates/memory-engine-mcp/tests/backfill_upload.rs:1611-1623`

- **Cause:** the loop for the index and the stub sends `Upload::memory(...)`, which is a dry run. A dry run always rolls back.
- **Wrong outcome:** a log placed there passes the table check even if a write would store it. Only the `census.skipped.log` assertion is red before the change.
- **Change to the plan:**
  - Send the log through `dry_run_then_write`, and compare `table_counts` before and after. This proves the "no receipt" constraint.
  - Build the body inline with `Upload::of("memory-file", …)` and `ME-Backfill-Mtime`. A new file in `claude-code-memory/` would also need a fuzz seed and an edit to `fuzz/seeds/backfill_upload/README.md`, which says "seven memory files".

### 3. Low: the message contradicts the sum below it
**Where:** `crates/memory-engine-cli/src/commands/upload.rs:569-572`

- **Input:** `bootstrap --server-url` with one log and one note.
- **Wrong outcome:** the table prints `x.md: left out, a log of dated entries`, then `2 files, 1 with nothing new, 0 left out`. In that sum, "left out" means files never sent.
- **Change to the plan:** in both tables, print `<file>: skipped, a log of dated entries`. It matches `census.skipped`, and the sums stay as they are.

### 4. Low: some documentation places are missing
After the change these are incomplete:

- `crates/memory-engine-cli/src/commands/bootstrap.rs:39-40`, the `--help` text of `--memory-dir`, and the module's line 5. Both name only the index as left out.
- `crates/memory-engine/src/engine/bootstrap.rs:130-131`, the public documentation of `bootstrap_memory_directory` ("index and empty stub left out").
- `docs/usage/bootstrapping-sessions.md:121`, the "A memory file" row of "What is kept". The plan lists only the section above it.
- `docs/reference/cli-inspector.md:418` and `docs/reference/api.md:340`, a few words each.

**Change to the plan:** add these to its Documentation list.

### 5. Low: two effects of an upgrade are not said
**Where:** `docs/usage/bootstrapping-sessions.md:100-110`

- **Stored copies:** a person whose older release stored the log runs the import again. The table says the log is not imported, yet it still comes first at session start.
- **Older server:** with `--server-url` the rule runs on the server (`crates/memory-engine-mcp/src/backfill.rs:481`). A new command against an older server still stores logs.
- **Change to the plan:** add one sentence for each. What an earlier import stored stays until it is forgotten or erased, and the server must run this release.

## The six questions

**1. One reader: true.**
- `read_memory_file` has two production callers, `engine/bootstrap.rs:236` and `memory-engine-mcp/src/backfill.rs:481`. `bootstrap --server-url` sends the raw file to the second.
- `memory_item` is called only by `read_memory_file`. Both importers already accept an upload with no item, so `None` breaks nothing.
- I found no existing test that imports a log-shaped file.

**2. The rule: sound in practice.** I applied it with `rg` to this machine's memory folders. Of 749 files other than `MEMORY.md`, it takes 42. None of the 42 starts with `---`, and no other file has even one such dated line.

- **Wrongly dropped:** a hand-kept journal with times to the minute and no front matter, or a title with one such entry. D1 and D2 are a fair answer to both.
- **Missed:** `*` bullets, indented entries, `T` between date and time, entries that span several lines, and a young log with two header lines and one entry. None matters here: every file with another date-time line shape has front matter, and its share is 25 % at most.
- **CRLF:** harmless if the lines come from `str::lines()`.
- **Non-ASCII text:** safe, because the plan compares bytes. Slicing the `str` by position could panic.
- **Unterminated front matter:** the file counts as having none, as the parser already treats it. The table then names it.
- **"At least one dated":** this condition is needed. Without it an empty file would count as a log.

**3. The reason `log` reaches every report: true.**
- The store report keeps the whole census (`engine/bootstrap.rs:307`), and the server copies `census.skipped` (`backfill.rs:653`).
- In `print_report`, the new arm must come before `Imported if file.events == 0` (`bootstrap.rs:374`), which prints nothing.
- In `print_table`, the new line belongs where `memories + events` is 0 (`upload.rs:550`).

**4. A second import: the stored memory does not change.**
- **Same file, with a receipt:** today it is a duplicate, which writes and reinforces nothing. After the change it is skipped. Only counts move: `known`, `events.duplicate` and `held_already` lose one, and "with nothing new" stays the same.
- **Shorter version stored:** it stays, and the longer one no longer comes in beside it.
- **Copy stored without a receipt:** it is no longer reinforced, which is what you want.

**5. Tests: right, apart from findings 1 and 2.**
- The other red tests do fail before the change, and the three guards are useful.
- `Machine::send` (`crates/memory-engine-cli/tests/upload.rs:112`) and `Setup::run` (`tests/bootstrap.rs:66-68`) force `--format json`. The two table tests need their own call.

**6. Documentation: the listed places are right, but not complete (finding 4).** I found nothing unnecessary in the plan. Leaving out an option (D3) is right.

## Verdict

**Approve with changes.** Findings 1 and 2 should be in the plan before implementation. Findings 3 to 5 are wording and can go in the same edit.

REVIEW COMPLETE
~~~~
