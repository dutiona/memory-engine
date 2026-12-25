Plan SHA-256: 07952dfa6d982f4e4c601e8631576aa8af315a033ba9649de2608431e5118926

# Altitude report

- Plan: `docs/plans/2026-12-25-session-start-cold-store.md`, 175 lines, 19917 bytes, 8 top-level tasks (`grep -c '^- \[ \]'`, none inside a fence).
- Fenced code: 9 lines (the index DDL and the acceptance query). Neither is a complete product file.
- Target surface: `context.rs` 2,091 lines, `me-hook` 551 lines, the SQLite store, search and schema modules, ADR-0020, the MCP reference.
  Estimate, uncertain: 500 to 800 changed product lines, as many test lines, with a net removal in the recall-log write path.
- No predecessor, no regeneration, no copied material.
- Required inputs: none. The lens drafts and `diagnosis.md` are working context; the plan restates every number it uses.
- Signals looked for: product files in the plan, a second validator, a mutant catalogue, a transcript of the code. None found. The "Evidence" and
  "Answers" sections are longer than usual because Michaël asked five questions of the plan.
- Disposition: proceed.
