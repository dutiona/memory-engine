Plan SHA-256: 9d31c721120abed5f7f3bf39f301ab3fc440a2a665b77c56837f15bba6160ca7

# Altitude report

- Plan: `docs/plans/2026-12-26-exact-match-in-fusion.md`, 118 lines, 11559 bytes, 5 top-level tasks (`grep -c '^- \[ \]'`, none inside a fence).
- Fenced bodies: 0 lines. The two tables are the evidence for the decision, not product data.
- Target surface, read in the code: one function of `crates/me-query/src/hybrid.rs` and its tests, `tests/eval/helpers.rs`, `tests/eval/quality/retrieval.rs`, one rustdoc
  line in `me-types`, three documentation files. Estimate, uncertain: about 10 product lines, 100 to 150 test lines.
- No predecessor, no regeneration, no copied material. Required inputs: none.
- Signals looked for: a product file in the plan, a second validator, a frozen manifest, a transcript of the code. None found. The plan is longer than the product change:
  a third of it is the comparison that the issue makes a condition of the change ("recorded on the gate before the default changes"), and it has no other home until the PR.
- Calibration: a ranking change that a user sees; the detail is in the evidence and the named tests. Disposition: proceed.
