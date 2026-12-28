Plan SHA-256: 6638266e0def23cf07835a7965ae6413a7d67b4516a541e206b7429ba0353f9c

# Altitude of the plan of #1172

- Plan: `docs/plans/2026-12-28-1172-import-session-logs.md`, 266 lines, 31499 bytes, 8 top-level tasks (lines that start with `- [ ]`, counted with grep).
- Literal volume: two fenced blocks, 5 commands (Outcome). No complete file, validator, generated payload or test transcript.
- Existing surface, measured with wc: `bootstrap/*.rs` 4,707 lines, `engine/bootstrap.rs` 477, the CLI command 427, `tests/bootstrap*` 1,818; the readers to move: `transcript.rs` 2,150, `memory.rs` 168.
  New and changed surface: the plan's own "Size", estimates, not measured.
- Predecessor: a plan of the same day with two options, A (rebuild) and B (remove), reviewed in two rounds. Michaël chose to keep the importer. This is a complete successor on A: B and the
  comparison are gone; new are the preview, the memory files on the same path, the `consolidate` rule, the embedding loop of the command and the check as a stranger.
- Required fallback or provenance inputs: none.
- Calibration: a refactor across the core, the CLI, the server's adapters, the storage port and the docs; one plan for the ticket, in two pull requests: the old path cannot stay beside the new one in the first, and the second adds a client for owners of a server, by the decision of 2026-12-28. The growth since round 2 is that second part.
- Disposition: proceed.
