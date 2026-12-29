Plan SHA-256: 99a6d084af45b03cf6e15dab7f4a007ba7263b263bb6fcb80c021395e80682a7

# Altitude report: docs/plans/2026-12-29-nightly-apply-reject-revert.md

- Measured with `wc` and `grep -c '^- \[ \] '`: 218 physical lines, 23411 bytes, 10 top-level implementation items.
- Fenced code: none. Literal volume: one table definition inside item 3 (about 6 lines), which is the schema step's frozen text and has no
  other home until the step is written; test names and signatures, one line each.
- Named target files, existing surface (`wc -l` at origin/main 81c79e10b4): `crates/memory-engine-mcp/src/nightly.rs` 1,007,
  `crates/me-backend-sqlite/src/sqlite/consolidation.rs` 2,033, `crates/memory-engine/src/engine/nightly.rs` 572,
  `crates/memory-engine-cli/src/commands/nightly.rs` 250, `crates/me-types/src/types/nightly.rs` 256, `crates/me-storage/src/consolidation.rs` 299.
  Estimate of new or changed surface (uncertain, from the drafts): 1,200 to 1,800 lines with tests, across five crates and four documents.
- Regeneration: none. This is the first candidate, revised in place after review rounds 1 and 2 (the reviewed bytes are kept in the review
  tree as `.review/last-reviewed-plan.md`). Four ephemeral lens drafts were read and are not inputs.
- Required fallback or provenance inputs: none. The ticket (#1396) is copied beside the plan for the reviewers' convenience only.
- Calibration: the plan assigns work, rules and acceptance for a change with an authentication boundary, a schema step and a revert; its
  detail is in the refusal rules (what "changed" is, what revert restores), which are the decisions an implementer cannot guess. It holds
  no product file, validator or transcript, and is shorter than the code it describes.
- Disposition: proceed.
