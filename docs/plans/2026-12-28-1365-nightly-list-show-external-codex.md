Reviewer: Codex (gpt-6.1-terra, medium) via codex-headless-round.sh, one clean-slate reading

~~~~~~~~
Michaël, the plan needs revision before implementation. Confidence: high in the findings below.

1. **[HIGH] Items 1–2: a kept run with no units disappears.** The server keeps a run record before reading work and can finish with an empty `homes` set ([nightly.rs](crates/memory-engine-mcp/src/nightly.rs:108)). Grouping only `nightly_units` omits that run even though `status` can show it. This also occurs while a run has started but has not committed its first unit. **Fix:** include the last run from `LAST_RUN_KEY` when it has no units, and let `show` return it. Test both an empty completed run and a started run. Older empty runs cannot be recovered; state that limit.

2. **[HIGH] Item 2: the proposed projection cannot use the existing kind classifier.** `MemoryKind::of` takes a full `Fact`, whereas the plan reads only five columns ([facts.rs](crates/me-types/src/types/facts.rs:263)). The implementer must guess whether to duplicate its metadata rules or change the API; either can drift from `recall`. `MemoryKind` also lacks serialization derives, although the proposal must support JSON. **Fix:** share the existing classification from metadata and specify how the result is serialized; test captured, remembered and unknown markers.

3. **[HIGH] Items 2–3: consistency during concurrent writes is unspecified.** `read_last_nightly` uses one transaction for schema, run, units and names ([nightly.rs](crates/memory-engine/src/engine/nightly.rs:454)). The new proposal read combines a held record with multiple fact lookups, and a run read combines the last record, units and names. Without a single snapshot, an erase or a progressing run can produce a mixed report. **Fix:** explicitly require one read transaction per public read and test a concurrent change across its component reads.

4. **[MEDIUM] Items 1 and 3: observation counts are ambiguous.** A unit stores both the listed observations and `observed_total` ([nightly.rs](crates/me-types/src/types/nightly.rs:64)); the existing display uses the total ([nightly.rs](crates/memory-engine-cli/src/commands/nightly.rs:126)). “Counts from the report’s JSON” could instead count the truncated array. **Fix:** specify summing `observed_total`, and test a unit whose total exceeds its listed observations.

5. **[MEDIUM] Items 2–3: several acceptance cases lack named tests.** The plan has no explicit test for a missing unit or an address that holds nothing becoming a CLI error; a schema mismatch and absence of migration for **both** commands; escaped store text; or all three formats for each requested output. The out-of-range engine test alone does not establish the CLI error. The named `show` tests also do not state that they cover an older run or an erased memory. **Fix:** add assertions for these cases to the named CLI tests, including nonzero exit and a sentence for missing addresses. The documentation acceptance maps to the Documentation section, but has no documentation check named beyond the general verification matrix.

6. **[MEDIUM] Item 3: the older-run output has no specified representation.** The existing printer requires a `RunReport` with a non-optional `NightlyRun` ([nightly.rs](crates/memory-engine-cli/src/commands/nightly.rs:75)); `KeptRun` instead has `last: Option<NightlyRun>`. The plan does not say how the older run’s key and absent fields appear in table, plain and JSON, or what an unknown run does. **Fix:** specify those outputs and a missing-run error, with tests. Reuse the existing unit rendering where practical.

7. **[MEDIUM] Items 2–3: proposal contents and JSON shape need a rule.** A held `Promote` names one fact; `Supersede` names old and new facts ([cycle_report.rs](crates/me-types/src/types/cycle_report.rs:87)). The plan does not specify their order, how to handle another stored delta variant, or the JSON representation of the new types. **Fix:** define those mappings and test both shipped variants, including an erased or expired fact.

8. **[LOW] Item 3: flag combinations are undefined.** The current `nightly` accepts `--dry-run` and `--operator-port` ([nightly.rs](crates/memory-engine-cli/src/commands/nightly.rs:19)). Adding optional subcommands leaves it unclear whether those flags with `list` or `show` are rejected or ignored. **Fix:** reject incompatible combinations and test them while preserving existing no-subcommand invocations.

9. **[LOW] Item 1: the additional `more` field in `RunLine` can be cut.** The ticket asks list for counts, while the existing unit report already exposes `more` ([nightly.rs](crates/me-types/src/types/nightly.rs:54)). Removing the extra aggregate avoids an unspecified list-format field without losing the requested outcome.

REVIEW COMPLETE
~~~~~~~~

## Resolution

Reviewer: agy (`gemini-4-hydrogen-medium`), one clean-slate reading, 2026-12-28.

1. **Blocker, `units_of` cannot be `latest_units` renamed.** Accepted: `latest_units` stops at the first row of another run. `units_of` is its own read, `WHERE run = ?1 ORDER BY id`, with a test on an older run; `latest_units` stays.
2. **Blocker, an older run has no trigger and no waiting count to rebuild a `RunReport` from.** Accepted: `read_nightly_run` returns a `KeptRun` whose `last` holds the run's own record only for the last run; `NightlyRun` and `status`'s JSON are unchanged.
3. **High, "one indexed scan" is untrue: no index by run.** Accepted by cutting the claim. No index is added: #1353 bounds the table.
4. **Medium, `Proposal` is undefined, a named memory may be erased, and `FactStore` needs a dimension.** Accepted: the types are named with their home, an erased memory is `found: None`, and the read is a direct projection.
5. **Medium, `lib.rs` and the CLI's `main.rs` are missing from the files.** Accepted: both are in items 2 and 3.
6. **Low, the run's key is to the microsecond while `status` prints seconds; the SQL query is in the CLI reference.** Accepted: `list` prints the key, and Documentation names the right file.

Second reviewer: Codex (`gpt-6.1-terra`, medium), one clean-slate reading of the text above the first Resolution, 2026-12-28.

7. **High, a run with no unit is not listed.** Accepted: `read_nightly_runs` adds the last run from its own record; an older run with no unit left no trace, which the plan states.
8. **High, the kind cannot be read from five columns with `MemoryKind::of`.** Accepted: the rule moves to `MemoryKind::of_metadata`, which `of` calls; the proposal carries the kind's label.
9. **High, no snapshot across the reads of one answer.** Accepted: one read transaction per public read, as `read_last_nightly` has. No test interleaves a writer: the tests cannot place a write between two statements of one transaction.
10. **Medium, which observation count.** Accepted: the sum of `observed_total`, with a unit whose total exceeds its list.
11. **Medium, acceptance lines without a named test.** Accepted: the CLI tests name the missing address, the schema refusal for both commands, the escaped text and the three formats.
12. **Medium, an older run has no stated output.** Accepted: stated for the three formats, with the error for an unknown run.
13. **Medium, which memories a proposal names, and the JSON.** Accepted: one fact for a promotion, old then new for a retirement, none for another delta; the types are `Serialize`.
14. **Low, the run request's flags with a subcommand.** Accepted: refused by clap, tested.
15. **Low, `more` in `RunLine`.** Accepted: cut.
