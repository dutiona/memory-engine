Plan SHA-256: 6861718fcad2cb51fc17a5b9b60211b34ae59138fd2d0b3fd417b15a5288176a

# Altitude report: docs/plans/2026-12-30-1411-recall-named-ticket.md

- Measured with `wc` and `grep -c '^- \[ \] '`: 169 physical lines, 17001 bytes, 6 top-level implementation items (two of them are
  measures outside the repository, with no commit).
- Fenced code: none. Literal volume: one recognition rule with its table (accepted and refused spellings, about 20 lines), one tool-description
  sentence, test names and signatures, a line each. The table is the rule's specification and has no other home until the module exists.
- Named target files, existing surface (`wc -l` at origin/main): `crates/memory-engine-mcp/src/tools/recall.rs` 785,
  `crates/me-backend-sqlite/src/store/prompts.rs` 1762. Estimate of new or changed surface (uncertain): 500 to 800 lines with tests,
  one new module and one new test file in the server's crate, one line in the store.
- Regeneration: none. The candidate was rewritten in place after review rounds 1 to 3 (the reviewed bytes are kept in the review tree as
  `.review/last-reviewed-plan.md`); it came from three lens drafts (mvp-first, risk-first, architecture-first), which are not inputs. The
  risk-first draft's sequence is kept; the three agree on where the rule lives, on the two-step match and on the project-only lead.
- Required fallback or provenance inputs: none. The ticket (#1411) is copied beside the plan for the reviewers' convenience only.
- Calibration: a ranking rule whose worth can only be measured outside the repository; the plan's detail is in the recognition rule,
  the order's steps and the two measures with their stop rule. It holds no product file and is shorter than the code it describes.
- Disposition: proceed.
