Plan SHA-256: bd61fe65793f4530dcbb67a50b6b71a7f73322eb4edd68557d9af6656e9b84fa

# Altitude report

- Plan: `docs/plans/2026-12-25-nightly-derived-job.md`, 455 lines, 41659 bytes, 10 top-level tasks (`grep -c '^- \[ \]'`, none inside a fence).
- Fenced bodies: 15 lines (`awk` over the fence markers), in two places: the DDL of schema 22 (item 3, five lines of SQL that the migration must
  contain exactly) and the sample of `status` (item 9, the user-facing output the documentation must show). Neither is a complete product file.
  Signatures, the types of items 4 to 6 and the sorting table of item 6 are inline: they are decisions, not code.
- Target surface, read in the code: `me-types` (3 files, one new), `me-cognitive` (1), `me-consolidate` (2), the storage port (3 files) and its
  SQLite half (6, one new, plus the schema directory and its renamed downgrade file), the facade (one new module, one new test target), the server
  crate (one new module, 5 touched, `clippy.toml`, one new test file), the CLI (one new command, `status`), 9 documentation files.
  Estimate, uncertain: 1,500 to 2,500 changed product lines and as many test lines. The plan is shorter than that.
- No predecessor, no regeneration, no copied material.
- Required inputs: none. The four lens drafts (risk-first, mvp-first, security-first, migration-first) are working context, not inputs.
- Signals looked for: a product file in the plan, a second validator, a frozen manifest, a mutant catalogue, a transcript of the code. Found: a
  list of four mutants in Testing, each naming the test that must turn red; it is a check list for the implementer, not a catalogue of the test
  apparatus. Two review rounds made the plan longer (391 lines at first) and the product smaller: the added lines state rules the reviewers found unstated
  (an empty unit, a refused embedding, late events, the commit path), and the cuts remove a stored backlog, start tallies and a second downgrade file. The Decisions section is long (12 points) because the issue leaves ten design points to the plan and names two
  (how the job yields, how that is measured) that the plan must answer; each point is a decision an implementer cannot derive.
- Calibration: a cross-cutting feature over six crates with a schema step and a new listener; the detail sits in decisions, signatures and named
  tests, not in code. Disposition: proceed.
