Reviewer: vibe (mistral-5-0-flash) via vibe-round.sh (headless)

~~~~text
# Round 4 review (restated) — password-assignments plan delta (r3→r4)

**Altitude.** Unchanged; disposition "proceed" stands. The report is re-bound to the r4 plan (166 lines / 16,712 bytes, verified against `.review/plan.md`); every other cited figure matches the tree as read in rounds 2–3. Digests were not recomputed (read-only round, no commands); all checkable counts were verified by reading. Standing caveat: the cited `docs/plans/…` path is absent from this tree — the reviewed copy is `.review/plan.md`, identical in size and line count.

Altitude report SHA-256: 9252d9a90b133eb192f5710c7465fad37b438d7a9cf8bb67627cc6bb6570cb8e

**Duplication.** No finding — the delta is one in-place line rewrite; nothing restated, nothing copied from AGENTS.md or the reference page.

**Round-3 [MEDIUM].** Resolved as proposed and still my verdict: the shared case at `.review/plan.md:125` now takes `[REDACTED:github-token]: xylophone9` as its input, which pins the skip (`.review/plan.md:47`) in one pass — with the skip the text is kept with rules `[]`; without it the value `xylophone9` is accepted and redacted, failing the case — while the encoded raw line still passes `fixture_is_canonical_and_holds_no_secret` (per-run first-char hiding breaks the key words; the value position starts with `\`). Nothing else in the plan changed.

**Completeness.** Documentation (`.review/plan.md:146`), Testing (`:152`) and Verification (`:163`) sections all present.

**Verdict.** LGTM — no findings, no suspected test failure to report. This was a read-only round: no command, test, gate, build or network call was made; all verification evidence remains the implementation owner's.

REVIEW COMPLETE
~~~~

## Resolution

Four rounds, agy and Vibe. Round 1:

Every claim about the rule below was run on the prototype: sets A, B, C 0 clean texts damaged, 37 of 39, 108 of 136, 80 of 111 caught.
agy:
- [HIGH] escaped white space: accepted. `\n`, `\r`, `\t` written as escapes in a quoted value count as white space, so text and tree agree; pinned by `json-password-kept`.
- [HIGH] ambiguities: accepted. Word splitting, backslashes before both quotes, the `scheme:` class and where a placeholder word may start are now defined.
- [MEDIUM] interface text under `passphrase`: kept and listed in decision 4. The clause catches 5 of the 247 secrets of B and C and damaged none of 464 clean texts.
- [MEDIUM] unlisted misses, [LOW] multi-word JSON keys, [LOW] the pin in item 4: accepted (decision 4, decision 2, item 4).
Vibe:
- [HIGH] member name reader, [HIGH] item 4's pin, [HIGH] plaintext corpus: accepted. The key goes through the text rule's own name reader; the corpus uses the fixture's encoding and item 2 runs gitleaks.
- [MEDIUM] ambiguities, unlisted misses, red statements, second mutation, span without quotes, set D's order: accepted. D is committed before the detector and first scored in item 6.
- [MEDIUM] decision 2, partial placeholder: refuted. `x2[REDACTED:github-pat]` holds `redacted` after a character that is no letter, so it is refused as a placeholder; now said in the rule.
- [LOW] port notes, verification, encoding note, outcome wording, altitude figures: accepted. [LOW] first-look figures and decision 5 stay (the owner decides from them); a fuzz seed and a corpus pin are declined: the property test and the asserted IDs cover them.
Simplicity review (advisory): dropped the *measure* clause, `==`, `::`, the `./ ../ ~/` prefixes, the capital-letter placeholder start, the skip after `[REDACTED:`, set A from the corpus, the `cat` field and three tests; items 4 and 5 are shorter. Kept: hyphens dropped from the head (`SHA-256`), digits after a name, the escape clause, a key word with digit and symbol (`Secret2024!`), anything in env form.

Round 2:

agy: LGTM. Vibe's seven:
1 [MEDIUM] accepted: the skip for a name right after `[REDACTED:` is back, with a shared case (`gho_…: xylophone9`).
2 accepted: decision 4 lists a password that starts with a placeholder word. 3 accepted: a name followed by `==` or `::` has no separator. 4 accepted: `./`, `../`, `~/` are references again.
5 accepted: the note names the class. 6 accepted: the Name paragraph says which words may be joined by one space.
7 declined: the floor tested the data and not the code; the asserted IDs and catch floors fail when the corpus shrinks.
The prototype has these changes: 0 clean texts damaged in A, B and C; 37, 108 and 80 caught.

Round 3:

agy: LGTM. Vibe's one [MEDIUM]: accepted as proposed; the shared case's input now holds the placeholder itself, so one pass pins the skip. Nothing else changed.

Round 4: both LGTM. Vibe's round 2 stopped at its time limit and was finished in the same session; its round 4 verdict was restated to put the digest on its own line.
