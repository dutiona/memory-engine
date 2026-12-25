Plan SHA-256: 6c463852e4af3a34d482dd6413fc305e46802bcfc1bce181fc7fd9f8fb276c56

# Altitude report

- Plan: `docs/plans/2026-12-25-archive-fallback-visibility.md`, 103 lines, 11854 bytes, 5 top-level tasks (`grep -c '^- \[ \]'`, none inside a fence).
- Fenced code: none. Signatures are inline.
- Target surface: `me-archive` (3 files), `me-query` (2, one of them comments), the facade (2), `me-types` (2, docs only), `me-storage` (1, a comment), 1 doc page. Estimate, uncertain: 80 to 120 changed product lines, 400 to 500 test lines (250 of them written and red).
- No predecessor, no regeneration, no copied material.
- Required inputs: none. The lens draft (one lens, security-first: the design is settled by the issue and ADR-0021, and Super was forced by the access boundary alone) is working context.
- Signals looked for: product files in the plan, a second validator, a mutant catalogue, a transcript of the code. `admits` is a second evaluation of a filter the SQL backends compile. It is necessary: a pak has no SQL engine, and the twin test holds the two together.
- Disposition: proceed.
