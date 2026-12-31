# ADR-0022: The Nightly Derived Job

**Status:** Accepted (owner, 2026-12-25, on #1275, §6 included).
**Date:** 2026-12-25
**Parent:** #1123 (epic #567, sub-epic #240), umbrella dutiona/infra#37
**Amends:** [ADR-0005](0005-consolidation-3pass.md) (which passes the service runs), [ADR-0020](0020-harness-neutral-lifecycle-api.md) §8 "Derived jobs" (turns them on, under the rules below)
**Related:** [ADR-0003](0003-bi-temporal-model.md) (validity), [ADR-0010](0010-wisdom-revision-gate-dsl.md) (promotion gate), [ADR-0014](0014-delta-based-cycle-report.md) (cycle report), [ADR-0015](0015-cross-layer-embedding-identity-policy.md) (embedding identity), [ADR-0021](0021-memory-scope-model.md) §10 (derived memories), #161, #771, #829, #957, #1108, #1114, #1124

Each decision carries its provenance: *(owner)* for a decision the owner made on 2026-12-25, *(proposed,
accepted)* for one this record argued and the owner accepted the same day, *(settled here)* for a detail this record fixes.

## Context

The memory service captures sessions and never consolidates them. ADR-0020 §8 left the derived jobs off: "no tool, route
or timer runs them". Only final messages and compaction summaries become recallable, a wrong one is recalled for good,
and nothing is distilled across sessions.

What exists, at `ccf6b72`:

- Session segments end on their own (ADR-0020 §5).
- Two cycle backends return an unapplied `CycleReport` (ADR-0014): the deterministic `DefaultDreamCycle` and the
  model-backed `LlmDreamCycle`. The apply is one transaction.
- Only `memory-engine-cli consolidate` runs them, and it needs the store lock, so the server must be stopped.

What stands in the way:

- The cycle reads facts in a time window, never a segment's events. It cannot check a memory against what happened.
- The model-backed cycle shows one prompt the facts of every scope in the window and every pinned fact of every scope.
  It checks only that a merge's sources share a scope.
- The 3-pass `consolidate()` of ADR-0005 loads the active set with no scope predicate, expires one of two facts on a
  cosine threshold (the less important, and the newer when importance is equal, as it is between captured memories), and
  gives a cluster summary the majority scope of its sources. ADR-0021 §10 already says the jobs
  "stay off until they follow this section".
- A retired fact gets `t_expired`, the transaction time. Its validity is not ended.
- No report is kept beyond a metadata ring, and no command shows one.

Published work points the same way. Anthropic's dreaming method checks notes against the transcript, keeps every fact,
and states "There's no review by default" as a limit of its own cookbook. Mem0 and Zep use similarity to shortlist and
let a model or a rule decide; Zep ends an edge's validity instead of deleting it. One preprint measures that "cosine
similarity distinguishes a contradicted fact from a duplicated one with AUROC 0.59 (near chance)" (arXiv:2606.26511,
single author, its own benchmark).

## Decision

### 1. The job

- The server runs the job on an in-server schedule, once a night, and on demand. It is never a model tool
  (ADR-0020 §8). *(settled here)*
- It is off by default. A deployment turns it on in the server's configuration. *(settled here)*
- A night is a list of **units**. A unit is one ended segment, or one visibility class (§3) for work that spans
  segments. Each unit produces one report and commits or fails alone. *(settled here)*
- A segment whose memories lie in several classes (a `remember` at `user` level during project work) gives one unit
  per class. *(proposed, accepted)*
- A segment carries a mark once its units have run. A late event does not clear it (ADR-0020 §5, rule 1). *(settled here)*
- The window watermark, the caller-write cursor and the cycle history, one value each today, are kept per class.
  *(proposed, accepted)*
- A fact that still waits for its first vector is held back by the embedding queue's state, not by a missing-vector
  test, and every vector the job proposes comes from the server's own embedder, so ADR-0015's identity check holds.
  *(settled here, from #1127's plan)*

### 2. What a unit reads

- A segment unit reads the segment's redacted events and the memories of the segment's visibility class. Until the cold
  tier exists it reads the 512-byte excerpts of ADR-0020 §6; with it, the full redacted tool calls (#1124).
- A class unit reads the memories of one class and their provenance.
- Everything a unit reads is data. A prompt frames it as quoted material and says so; no text in it is followed
  (#957). *(settled here)*

### 3. One visibility class per unit

A visibility class is a Home and an Audience as ADR-0021 §10 defines their meet.

- A unit reads, compares and writes inside one class. Prior memories shown to a model are those of that class.
- A project or bucket unit may also be shown the `user` memories, which every context reads (ADR-0021 §10), as
  context only: it derives from them into its own class (`user` ∧ X = X) and never compares them with its own for
  retirement, nor writes them. The `user` class has its own units. *(settled here, after review)*
- A derived memory's Home is the meet of its sources' Homes and its Audience their meet. No meet: the memory is not
  produced.
- Two memories in different classes are never compared. Both stand.

*(settled here: this is ADR-0021 §10 applied; the three sites #1123 pins to code, and the prompt, are brought under it
before the job can be turned on)*

### 4. What applies by itself

*(owner)* At night the job may add by itself. Anything that removes, retires or merges waits for the owner's approval.

| Delta (ADR-0014) | At night |
| --- | --- |
| `AddFact`, with provenance to the events it came from | applied |
| `AdjustScore`, `TagOutcome` | applied |
| `Quarantine`, `Supersede`, `Synthesize` | held as a proposal |
| `Promote` | held as a proposal (§7) |

A held proposal changes nothing until `apply`. A proposal whose sources changed since the report is refused at apply,
as today.

### 5. Retiring a memory

- **A similarity score nominates. It never retires.** A proposal to retire needs a second ground that a reader can
  check: a stated rule that matched, or a model's verdict with the evidence the next rule asks for. *(owner, #1123)*
- The one stated rule so far is identical text after whitespace and case folding, the only ground that was safe under
  Evidence. Token overlap and correction markers are not adopted. *(proposed, accepted)*
- A model's verdict that one memory corrects another counts only with evidence the server can check: the identifiers
  of the segment's events it rests on, which the report shows beside the proposal. Without them, the pair is reported
  as a conflict and nothing is proposed. A quotation the model copies is not such evidence. *(settled here; revised
  after the second experiment under Evidence, which showed that a copied quotation neither makes a verdict right nor is
  reliably reproduced)*
- A memory the user wrote is never proposed for retirement by the job. A conflict with it is reported. (#829)
  User-written is what `recall` calls remembered (ADR-0020 §8): a memory with no capture marker that the job did not
  derive. The safety slice pins imported memories against the stored markers. *(settled here, after review)*
- A nominated pair and a conflict are observations in the unit's report. They are not deltas, and ADR-0014's
  vocabulary gains only what tells a correction (validity end) from a duplicate (expiry). *(proposed, accepted)*
- With no model, a unit runs the deterministic backend inside its class: its promotions and rescoring under §4, exact
  duplicates as held proposals, every other near pair as an observation. *(proposed, accepted)*
- A correction ends the old memory's validity: `t_invalid` is set to the successor's `t_valid`, with the `supersedes`
  edge. An exact duplicate is expired in transaction time, with the same edge. Nothing is copied. *(settled here)*
- When two memories conflict and neither is plainly the later correction, both stand and the report says so.
  *(settled here)*

### 6. The 3-pass pipeline in the service

*(proposed here; accepted by the owner, 2026-12-25)* The service keeps pass 1 of ADR-0005 as a **candidate finder**: inside one class, it lists near pairs for
§5 and expires nothing. The service does not run pass 2 (cluster summaries) or pass 3 (the root-scoped global summary).

Why. The deterministic cycle does not deduplicate, so something must find the pairs, and pass 1 already does at the
right cost. Passes 2 and 3 write summaries whose scope ADR-0021 §10 has superseded, they rewrite in place with no
report to review, and the segment unit of §2 produces better-grounded summaries because it reads the events. The
library keeps all three passes for embedded consumers.

### 7. Order of work and promotion

- Units are ordered by recall history (ADR-0020 §9), age and how-to tags, not by the registry of #771, which tracks
  derived geometric structures. #1123's acceptance line is amended to say so. *(owner)*
- An imported how-to tag (`problem-solution`, `pattern`, `gotcha`) makes a memory a promotion candidate by itself. The
  window's importance percentile no longer decides alone. *(owner, #1123; until #1429, below)*
- "Promoted" means pinned, with a recorded gate trace (ADR-0010) and the owner's approval. The adversarial check of
  #161 runs before a candidate is shown. The git corpus of #955 is not part of this record. *(owner)*
- **Amended for the first version (owner, 2026-12-30, #1396):** asked "When you accept one of the nightly job's
  proposals, is your own yes enough?", the owner answered yes. Their `apply` is the gate of a promotion, and the checks
  the server ran at that moment are its recorded trace. ADR-0010's policy evaluation and the check of #161 are not run
  and stay owed; "As built" says so.
- **Amended (owner, 2026-12-30, #1429):** a how-to tag alone proposes nothing any more. A tagged memory is a candidate
  as any other is, when it leads a group of similar memories. The owner is shown ten promotions at a time: what a
  session was shown last first, then the most important; the tag gives no advantage. One command applies the retirement
  of every identical copy.

### 8. The model

- **The job runs without a model for now.** Three readers were tried, and none earned its place (Evidence). *(owner,
  2026-12-25)* The rules below hold for the day one does.
- The model endpoint is configuration. With none, the job runs the deterministic backend alone. *(owner, #1123)*
- The store is personal data. A model that reads it runs on the owner's machines; the server may reach one over the
  tailnet, which counts as local. Content never goes to an outside service. *(owner)*
- When the endpoint does not answer, that night's units run deterministic only and the report says so. *(settled here)*
- A model's answer is validated against a schema, its ids are clamped to what the unit showed it, and its text passes
  redaction again before anything is stored or embedded. *(settled here)*

### 9. Reports and review

- Every unit's report is kept: what it read, the deltas proposed, applied, held and refused, each with its ground, the
  backend, the model, tokens and time. `status` shows the last night. *(settled here)*
- `memory-engine-cli` lists and shows reports, applies or rejects a held proposal, and reverts an applied one. It asks
  the running server through an operator route bound to loopback; it does not take the store lock. *(settled here)*
- A dry run produces the report and applies nothing. *(settled here)*
- The report flags each segment that ended without a summary: it went on after its last stored final message, or ended
  on an error (a spend limit, a crash). Nothing distilled such a session, so it is where a memory is most likely to be
  lost, and what a model reader would be tried on first. *(owner, 2026-12-25)*

### 10. The cold tier

The full redacted tool calls of a segment are kept until 30 days after the owner accepts that segment's report, then
dropped. *(owner)* #1124 decides its format; erasure and backup reach it. Keeping full tool calls amends the capture
promise of ADR-0020 §6 (512 bytes); that amendment is #1124's (owner, 2026-11-22) and is not yet written into ADR-0020.

## As built (#1289)

Dated 2026-12-26. The job runs as [the MCP server reference](../../reference/mcp-server.md#the-nightly-job) describes
it. The decisions above stand; this note records how they were read and what is not built yet.

- §1's window watermark, cursor and cycle history per class need no stored value of their own: the `dream_cycle` mark
  says what a class has left to read, and the kept units are its history.
- §4 and §5: `Quarantine` on negative outcomes has no accepted ground, so it is shown as an observation and never
  proposed.
- §4: `AddFact` is not applied yet. No backend of this slice makes one and nothing checks its provenance, so the unit's
  write refuses every delta but `AdjustScore` and `TagOutcome`.
- §7 (#1366, 2026-12-29): "recall history" is read as what session starts were served, since a model's own recalls are
  still rare. The order is: served most recently, then the oldest segment of the run, then a how-to note still to read,
  then the scope ID. A how-to tag proposes its memory with a provenance of its own (`how-to-tag-v1`; until #1429).
- §7 (#1403, 2026-12-30): a group of "similar memories" counts distinct texts, folded as §5 folds them (whitespace and
  case): copies of one text are one member, carried by the most important of them, and a group needs three texts. On a
  first dry night of a real store, 41 of 124 group promotions rested on one text saved several times; those are the
  retirement rule's. The importance gate (the 75th percentile of the fact type) is still computed over the memories,
  copies included, so many copies of one important text still raise the bar for the others.
- §9 (#1365, 2026-12-28): `nightly list` and `nightly show` read the store's file, read-only and without the lock, as
  `status` does. They do not go through the operator route: it is for what writes, and its authentication is settled
  with `apply` and `reject`.
- §4, §5, §7 and §9 (#1396, 2026-12-30): the owner decides a held proposal with `memory-engine-cli nightly apply`,
  `reject` and `revert`, asked of the running server.
  - **The operator listener asks for a key** on every route, `run` and `dry-run` included: 64 hex digits drawn at each
    start, published in a file of the server's user alone beside the store (`<db>.operator-key`, mode 0600). Holding it
    proves that the caller could read that file, on a listener bound to loopback; it does not prove where a forwarded
    connection comes from.
  - **A decision and its change are one transaction**, kept in `nightly_decisions` (schema 24), one row by the proposal's
    address; no row means held. A proposal is decided once; a rejected or reverted one is closed, and the same change is
    not held again, until the memory is erased: the row keeps an ID and nothing of the text.
  - **"Changed since the report" (§4) is judged on the store as it is**, since a report holds no copy of a memory: each
    memory the proposal names exists, is not expired, is still valid and is filed at the unit's Home; a copy to retire is
    captured, not pinned, and has the text of the memory kept once both are folded; a memory to promote is not pinned,
    no pinned memory of the Home has its text, no forget blocks it, and today's redaction would change nothing of what
    is copied. A memory that left that state and came back counts as unchanged, and the other members of a promotion's
    group are not checked.
  - **The trace (§7)** is the unit's ground and the names of the checks that passed, kept with the decision. No policy
    of ADR-0010 was evaluated and the check of #161 did not run: both are owed.
  - **A promotion leaves its source active** beside the pinned copy, as `promote` does. The two hold the same text in
    the same Home, so `recall` shows it once (ADR-0020, the #1297 amendment). Whether the source should then be retired
    is open.
  - **Revert** undoes only what the decision wrote, while it stands as written: the pinned copy is expired (its row and
    lineage stay); a retired copy is active again and its edge expired, when its expiry is still the decision's own,
    the memory kept still stands and no forget blocks either text.
  - The vector index is told after the commit; if it fails, the decision stands and the answer says so.
- §7 and §9 (#1429, 2026-12-31): a rehearsal of one night on a real store held 995 proposals, of which 698 for a tag
  alone, 208 retirements of identical copies and 89 groups. So the tag's own proposal (`how-to-tag-v1`) is gone (that
  night was dry, and the job had not run in service, so no kept report holds one), and
  - `nightly next` reads the queue over every kept run, ten at a time. Nothing is dropped and no state is kept for it: a
    proposal waits while it is undecided and the store still holds what `apply` checks. The denylist is the server's:
    a promotion that today's redaction would change is shown until the owner rejects it.
  - `nightly apply --copies` asks the operator route for each waiting copy, one decision each. It has no route of its
    own, so every check and the precedence of session starts are those of `apply`.
  - A copy that leads a waiting promotion is held back until that is decided. Retired first, it would end the promotion,
    whose text would then stay unpromoted without anybody having said so.
  - **Revert (#1396) reaches through a chain.** "The memory kept still stands" also holds when an applied decision
    retired it since for an identical one that stands. So a copy comes back alone while others of its text stay
    retired by a decision; a forget of one of these texts still ends it. The same goes for the source of a promotion.

## Evidence

The first of three experiments (2026-12-25, code at `ccf6b72`). A scratch store was built through the backfill route from 106
session transcripts of one machine: 342 memories, 13,150 same-project pairs, 97 of them at the shipped dedup threshold
(cosine 0.90). 60 pairs were drawn, 15 per cosine band from 0.80 up, and labelled blind to the cosine and to the models,
the rule written first: 23 duplicates, 1 correction, 36 distinct. "Retire" is right for a duplicate or a correction.

| Who decides | Retired | Wrong | Precision | Recall |
| --- | --- | --- | --- | --- |
| Cosine at 0.90, as shipped | 30 | 12 | 0.60 | 0.75 |
| Identical text, or token overlap of 0.90, or a correction marker | 15 | 0 | 1.00 | 0.62 |
| Cosine shortlist, then Gemma 4 12B (Q4_K_M) | 35 | 11 | 0.69 | 1.00 |
| Cosine shortlist, then Gemma 4 E4B (Q4_K_S) | 26 | 7 | 0.73 | 0.79 |

- Similarity alone retired wrongly 12 times in 30. This supports §5's first rule.
- The experimenter had predicted, before scoring, a precision of at least 0.90 for the 12B model. It reached 0.69, and
  was not more precise than the E4B, though it missed fewer (recall 1.00 against 0.79). "Duplicate" verdicts were
  mostly right (12B 21 of 21, E4B 18 of 20); "correction" verdicts were mostly wrong (12B 3 of 14 retirable, E4B 1 of
  6). Hence §5's evidence rule, and §4 holding every retirement.
- Cost on a 32 GiB Apple M4: the 12B model took 10 GB and a median 9.2 s a pair, the E4B 3.1 GB and 3.6 s.

Limits. One labeller, the experimenter. 15 pairs it marked hard carry most of the models' errors and were not put to
the owner, since no model may retire alone: judged in the models' favour they would give 0.86 (12B) and 0.96 (E4B), so
each precision is a range. Recall is within the sample, which starts at cosine 0.80. 60 pairs. Most pairs above 0.95 were identical one-word messages, so the experiment says nothing for
a higher threshold. One untuned prompt, reasoning off, notes cut to 1,500 characters. One machine's sessions, not the
service's store. One correction in the sample: telling a correction from a duplicate by similarity is untested here.

A second experiment (same day, same store and models) asked what reading a segment adds. The protocol, the selection
rule and the judging rule were written before any output existed.

- **Noise.** 98 of the 153 segments (64%) were not work by a mechanical rule (fewer than 10 tool events, no prompt, or
  no stored memory of 400 characters). That store comes from a machine that runs many agent-harness probes.
- **Reading the segment.** On 20 work segments, a reader given the stored memories and the events was compared with a
  reader given the stored memories alone, each allowed two items with a verbatim quotation. Of 132 items, 55 quoted
  text that was not found, 75 quoted a stored memory, and 2 drew on the events; neither of those 2 was a valid
  enrichment. No reader found the one real correction the fixture held. The predicted gain (a valid item in at least
  4 of 20 segments for the 12B model) was refuted: 0 of 20, for both models.
- **Corrections.** 6 real corrections had a cosine of 0.49 to 0.86 with the memory they correct: the shipped threshold
  would never see them. 8 synthetic ones (a memory copied with one number changed) all sat at 1.00, where the shipped
  rule, at the equal importance captured memories have, expires the newer memory, the corrected one (read in
  `choose_expiry`, not run).
- **Quotations.** Asked for a verbatim quotation, the E4B and the 12B still called 10 and 12 of 36 distinct pairs a
  correction, and 7 and 8 of those quotations were found. On the 6 real corrections the quotation was found 2 times
  (E4B) and 1 time (12B).
- **Model size.** In this experiment the 12B model was better than the E4B on no measure, at 2.3 times the time on the
  segment reader (median 90.8 s against 38.6 s) and 10 GB against 3.1 GB.

Limits of the second experiment. 20 segments; tool input and output were the 512-byte excerpts of ADR-0020 §6, and the
cold tier of §10 may change the result; one untuned prompt, reasoning off; final messages written by a strong model
already hold what a small reader extracts; 6 real and 8 synthetic corrections.

A third experiment (same day, same 20 segments) asked whether the readers were at fault. With the owner's agreement for this one
test, Claude Haiku 5.5 read the redacted segments. Two Claude judges labelled the items without knowing the reader. The rule, fixed before the
runs: a valid item in at least 5 of 20 segments, with at most half as many wrong ones.

- **Same input and prompt as before:** a valid item in 4 segments, 1 wrong item. Fails by one segment.
- **The whole segment and one better prompt:** a valid item in 9 segments, 11 valid and 10 wrong of 37. Fails on wrong items.
- **Use.** Of 13 distinct valid finds, both judges expected a session of the following week to use 2, and one judge 4 more.
- **Sessions cut off.** 2 of the 20 segments ended on a spend limit before any summary. They gave 4 of the 13 finds.
- **Cost.** About 24,000 input and 2,800 output tokens a segment: 0.05 dollars on a median day of December, 1.50 on the busiest.

Limits of the third experiment. The limits of the second hold. The better prompt changed three things at once. Both judges are Claude
models. "Would use it" is an opinion, not a measured recall.

What this means for the slices that follow. The zero of the second experiment came from the local readers, not from the
sessions; a stronger reader finds something, too little and too imprecise to build on yet. The model-backed segment
reader of §2 is built only after a reader shows a gain, tried first on the segments §9 flags, with quotations or event
identifiers the server checks. Which segments are worth
reading at all is a question for the job's ordering (§7). Not yet tested: the promotion signals of §7.

## Consequences

### Positive

- A wrong memory can be corrected against the segment that produced it.
- Nothing is removed without the owner seeing it, and every proposal names its ground.
- No derived memory crosses a visibility boundary.
- With no model the job still runs, and with one the content stays on the owner's machines.

### Negative

- The owner reviews proposals by hand until the evaluation (#1108) supports applying a class of them.
- The service produces no cluster or global summaries.
- One prompt per class and per segment costs more model calls than one prompt per window.

### Revisit when

- The evaluation shows a class of held proposals precise enough to apply by itself.
- A second user exists (ADR-0021, "Not decided here").

## Alternatives considered

- **Apply everything, review afterwards.** Refused: a wrong merge hides a correction, and the published method names
  the missing review as its limit.
- **Retire on a cosine threshold.** Refused by #1123 and by the measurement quoted in Context.
- **Run the job from the CLI on a timer.** Refused: the CLI needs the store lock, so the service would stop every night.
- **One prompt over the whole window.** Refused by §3.

## References

- Anthropic, "The components of agent memory", 2026-11-06, and "Dreaming with a dynamic workflow" (Claude Cookbook).
- P. Chhikara et al., "Mem0", arXiv:2504.19413. P. Rasmussen et al., "Zep", arXiv:2501.13956.
- N. Yadav, "Temporal Validity in Retrieval Memory", arXiv:2606.26511.
