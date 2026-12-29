Plan SHA-256: f3464d24095e3e5a983303220dc7c1a3cafb210a4fc01c5c6ac0e84799549f8c

# Altitude report: docs/plans/2026-12-29-segment-work-once.md

- Measured with `wc` and `grep -c '^- \[ \] '`: 121 physical lines, 12821 bytes, 5 top-level implementation items.
- Fenced code: none. Literal volume: test names, one signature and the expected values of one contract test, a line each.
- Named target files, existing surface (`wc -l` at origin/main): `crates/me-backend-sqlite/src/store/lifecycle.rs` 2453,
  `crates/memory-engine-mcp/src/nightly.rs` 1212, `crates/me-test-support/src/lifecycle.rs` 1285. Estimate of new or changed surface
  (uncertain): 300 to 500 lines with tests.
- Regeneration: none; first candidate, revised in place after review rounds 1 and 2, from one lens draft (risk-first), which is not an input.
- Required fallback or provenance inputs: none. The ticket (#1397) is copied beside the plan for the reviewers' convenience only.
- Calibration: a bug fix whose risk is a silently changed answer; the plan's detail is in the pinned answers and the two red tests. It holds
  no product file and is shorter than the code it describes.
- Disposition: proceed.
