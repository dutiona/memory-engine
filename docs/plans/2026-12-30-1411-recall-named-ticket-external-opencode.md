Reviewer: OpenCode (opencode-go/deepseek-v4.1-flash) via opencode-round.sh, round 4 of 4

~~~~~~
LGTM

The finding is settled. The Documentation bullet now requires the reference to state the lead's limit as `LEAD_READ` with the value the code has (200, or more if item 1 raised it), which matches item 1's raise rule and item 3's use of the constant instead of freezing 200 in prose. The one-sentence change adds no surface or duplication; altitude remains appropriate.

Altitude report SHA-256: 0a9e7f122089898210c4ef953ce5308647dd83b24b94001f1bfd164d51e50d0a

REVIEW COMPLETE
~~~~~~

## Resolution

Four rounds, Codex (`gpt-6.1-terra`, medium) and OpenCode (`opencode-go/deepseek-v4.1-flash`), both on every round; both wrote LGTM on
the final bytes. Degradation: agy is out (quota), so OpenCode has its seat. Three lens drafts (mvp-first, risk-first,
architecture-first); the risk-first sequence was kept. Every finding, by round:

Round 1 (the plan was rewritten after it):
- Codex [BLOCKER] another owner's repository of the same name could match: recognition is strict (the last two segments of the
  project's key for `owner/repo#N`, host and path for a URL; one segment is never recognised).
- Codex [HIGH] and OpenCode [MEDIUM] the recognition table contradicted its rule: the rule states its boundaries and the table names
  the cases.
- OpenCode [HIGH] the own-repository rule applied to the query only: one function reads the query and every stored text.
- Codex [HIGH] the candidate limit made "none" false; OpenCode [MEDIUM] the guard counted a cut table: nothing new in the answer, no
  claim of absence, the log says when a read was possibly cut, item 1 counts at all dates.
- Codex [HIGH] prompts deduplicated by ID: merged by their stored text, the project's copy kept, `as_listed_now` on each.
- Codex [HIGH] folding could invalidate the cap: fold, order, cap, then today's results without a text that leads in the same Home.
- Codex [HIGH] and OpenCode [MEDIUM] the measure could flatter the change: one order fixed in the plan; item 1 is a count with a stop
  rule; item 6 measures main beside the branch once, blind, and reports losses.
- Codex [HIGH] "today's place" undefined for new candidates: ranked before unranked; the five places a sentence loses are stated.
- Codex [MEDIUM] visibility and failure; the conditional 200-deep read; a machine's bucket: all stated and tested.
- Codex [LOW] the second trial order: cut.
- OpenCode [MEDIUM] the order key's direction, leading prompts' passage, the ADR amendment's breadth, `api.md`: all taken.
- OpenCode, surplus contract (`named` in the answer, `lead.asked`): cut. OpenCode [LOW] three factual claims: corrected.

Round 2:
- Codex [HIGH] folding with `one_per_text` cut at ten before ordering: its identity is used without its cut.
- Codex [MEDIUM] keyword and URL grammar against the table; equality with the limit: taken ("possibly cut").
- OpenCode [MEDIUM] `REREAD` would deepen the copies' read: the lead has `LEAD_READ`. OpenCode [MEDIUM] no content hash on a prompt
  hit: merged by stored text.
- OpenCode [LOW] x6 (a test clause, `FUNCTION_WORDS`, the description's test, the failed second read, the passage fixture, "in the
  same Home", null scores and asserted log fields): all taken.

Round 3: Codex [LOW] and OpenCode [LOW] the documented limit could become wrong: the reference states the constant's value.

Round 4: both LGTM.
