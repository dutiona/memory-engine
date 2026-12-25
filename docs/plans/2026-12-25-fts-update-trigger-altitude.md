Plan SHA-256: 530c160818fc01e67962835b83942cf28ddaa31ae1aad475418f3cee9799b7b9

# Altitude report

- Plan: `docs/plans/2026-12-25-fts-update-trigger.md`, 100 lines, 9651 bytes, 3 top-level tasks (`grep -c '^- \[ \]'`, none inside a fence).
- Fenced code: none. The trigger and the downgrade's statements are described inline.
- Target surface: the SQLite schema module (`ddl.rs`, `migrations.rs`, `mod.rs`, `tests.rs`), one operator SQL file renamed and changed, one new integration test, three golden files, one policy document, one stale comment in a CLI test.
  Estimate, uncertain: 40 changed product lines, 250 to 350 test lines.
- No predecessor, no regeneration, no copied material.
- Required inputs: none. The lens draft (one lens, migration-first: the change is settled and Super was forced by the on-disk schema) is working context.
- Signals looked for: product files in the plan, a second validator, a mutant catalogue, a transcript of the code. None found. The table of text paths is what the issue's risk asks for: each row names its proof. The rollout section is there because the rollback is part of the change.
- Disposition: proceed.
