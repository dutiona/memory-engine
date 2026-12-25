Plan SHA-256: 9fd16be927174e82030e233c754b1fc6d05877d50393196e161a02f66514419e

# Altitude report

- Plan: `docs/plans/2026-12-25-archive-fallback-visibility.md`, 107 lines, 13531 bytes, 6 top-level tasks (`grep -c '^- \[ \]'`, none inside a fence).
- Fenced code: none. Signatures are inline.
- Target surface: `me-archive` (3 files), `me-query` (2, one of them comments), the facade (2), `me-types` (2, docs only), `me-storage` (1, a comment), 1 doc page. Estimate, uncertain: 80 to 120 changed product lines, about 400 test lines added (250 of them written and red) and 100 removed.
- No predecessor, no regeneration, no copied material.
- Required inputs: none. The lens draft (one lens, security-first: the design is settled by the issue and ADR-0021, and Super was forced by the access boundary alone) is working context.
- Signals looked for: product files in the plan, a second validator, a mutant catalogue, a transcript of the code. `admits` is a second evaluation of a filter the SQL backends compile. It is necessary: a pak has no SQL engine, and the twin test holds the two together.
- Disposition: proceed.
