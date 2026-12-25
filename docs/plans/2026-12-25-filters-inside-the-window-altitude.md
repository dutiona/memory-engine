Plan SHA-256: 581e3d95e8cbd1ff6653050a4cf8c7cb22bb302cbfd87bf2abd16353070f72d8

# Altitude report

- Plan: `docs/plans/2026-12-25-filters-inside-the-window.md`, 179 lines, 18172 bytes, 5 top-level tasks (`grep -c '^- \[ \]'`, none inside a fence).
- Fenced bodies: 0 lines. The two SQL statements given inline are decisions (what the row test asks, what to count before the merge), not product files.
- Target surface, read in the code: `me-storage` (2 files), `me-backend-sqlite` (7 files), `me-query` (2), `me-archive` (1), `me-consolidate` (1 call),
  `me-types` (rustdoc), `me-test-support` (3), the facade's tests, one eval test, three documentation files. Estimate, uncertain: 150 to 300 changed
  product lines, some of them removals, and as many or more test lines.
- No predecessor, no regeneration, no copied material.
- Required inputs: none. The two lens drafts (mvp-first, risk-first) are working context, not inputs.
- Signals looked for: a product file in the plan, a second validator, a frozen manifest, a mutant catalogue, a transcript of the code. None found. The
  plan is about as long as the product change because it fixes signatures, the rule of the split and the test that proves each item, in five
  separately reviewable commits over the storage port, one backend and the query layer.
- Calibration: a bug fix over several crates whose naive form would slow every session start; the detail sits in decisions and named tests.
  Disposition: proceed.
