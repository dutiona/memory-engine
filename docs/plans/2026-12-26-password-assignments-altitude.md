Plan SHA-256: 6dfa1d56f851f049ed3db03ef3788e1e701853837f079561299ac97e26015a5e

# Altitude report

- Plan: docs/plans/2026-12-26-password-assignments.md, 166 lines, 16712 bytes, 6 top-level tasks (wc, and grep on the task marker).
- Fenced code or literals: none. The rule section (about 55 lines) is a specification of behaviour: word lists, limits and two short patterns. Two engines in two languages must agree on it and the reference page will state it, so it is decided here. No product file is transcribed.
- Existing surface: `crates/memory-engine/src/redact/mod.rs` 1,275 lines, `redact/tests.rs` 452, `tests/redaction_conformance.rs` 325, `docs/reference/redaction.md` 279.
- Estimated new surface: `redact/assignment.rs` about 250 lines, about 45 shared cases, one corpus file of about 1,000 lines of data, about 120 lines of tests, about 60 lines of documentation.
- Predecessor: none. Required fallback or provenance inputs: none.
- Calibration: one new detector, one changed JSON step, six tasks. The plan is shorter than the code it describes, holds no validator or generator of its own, and its measurements are cited, not reproduced.
- Disposition: proceed.
