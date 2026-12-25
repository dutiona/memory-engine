Plan SHA-256: 532828d9128cbf2e27909c30e50305ed8fbc6ddc9f8e21d18c5708fb30299e54

# Altitude report

- Plan: `docs/plans/2026-12-25-consolidation-visibility-class.md`, 140 lines, 18395 bytes, 8 top-level tasks (`grep -c '^- \[ \]'`, none inside a fence).
- Fenced code: none. Signatures are inline.
- Target surface: `me-cognitive` (6 files, one new), `me-consolidate` (2), the consolidation port and its SQLite half, `me-types` (5), four facade methods, one CLI command, 6 docs.
  Estimate, uncertain: 400 to 600 changed product lines, as many test lines.
- No predecessor, no regeneration, no copied material.
- Required inputs: none. The lens draft (one lens, security-first: the design is settled by ADR-0022 and Super was forced by the access boundary) is working context.
- Signals looked for: product files in the plan, a second validator, a mutant catalogue, a transcript of the code. None found. The table of cross-class paths is the point of the change: each row names the item that closes it.
- Disposition: proceed.
