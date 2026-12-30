# fix(cognitive): a promotion from a group counts distinct texts (#1403)

## Outcome

The nightly job's group rule counts texts, not memories: copies of one text, folded as the retirement rule folds them, count once. A
group of copies proposes no promotion; a promotion's provenance counts distinct texts and names one memory for each. A how-to note is
proposed by its tag as before.

## Constraints

- #1403: "Three copies of one text, and nothing else near them, propose no promotion."
- #1403: "Three different texts within the distance propose one, as today, and a fourth memory that copies one of them does not change
  the group's count."
- #1403: "The provenance of a promotion counts distinct texts (`source_count`, `confidence`) and names one memory for each text."
- #1403: "A how-to note is still proposed by its tag alone."
- ADR-0022 §5: identical text is "identical text after whitespace and case folding"; the copies are the retirement rule's.
- ADR-0022 §7: "'Promoted' means pinned"; an imported how-to tag "makes a memory a promotion candidate by itself".
- One home for the fold: the function the retirement rule uses.

## Implementation sequence

- [ ] **1. One fold for both rules.** Files: `crates/me-types/src/types/nightly.rs`, `crates/memory-engine/src/engine/nightly.rs`.
  - No new behaviour, so no red test: `the_same_text_is_held_and_a_changed_number_is_only_observed` (`tests/nightly_unit_test.rs`) holds
    the retirement rule's fold.
  - Change: `pub fn folded(text: &str) -> String` moves from the engine's `nightly.rs` (private) to `me_types::types::nightly`, with a
    doctest; the engine calls it there.
  - Green: `cargo test -p me-types --all-features folded` and `cargo test -p memory-engine --all-features --test nightly_unit_test`.
    Commit: `refactor(types): share the fold that makes two texts identical`
- [ ] **2. A group counts distinct texts.** File: `crates/me-cognitive/src/default_impl.rs`.
  - Red, in the file's tests: `copies_of_one_text_are_no_group` (three memories of one text, one differing by case and spaces, same
    vector: no promotion); `a_copy_adds_nothing_to_a_group` (three different texts and a copy of one: one promotion, `source_count` 3,
    `representative_ids` three memories of three texts, `confidence` 1 - 1/3); `a_group_of_two_texts_and_copies_is_no_group` (two texts,
    one of them three times: no promotion). `cargo test -p me-cognitive --all-features default_impl` fails on the first and third (a
    promotion today) and on the second's count (4 today).
  - Change, in step 2b of `run`: within a fact type's bucket, the memories are first grouped by `folded` text; each text is one point,
    carried by its most important memory (ties: the smallest ID), with that memory's vector. The points keep the order in
    which their texts first appear in the bucket, never a hash map's: the clusters, the representative and `representative_ids` stay
    deterministic (`run_is_deterministic_on_deltas`). DBSCAN runs on those points, so `MIN_PTS`
    counts texts. The 75th percentile stays computed over the bucket's memories, as today: the gate does not move with the copies. The
    representative of a cluster and `cluster_provenance` work on the points, so `source_count`, `confidence`, the dates and
    `representative_ids` are those of the distinct texts. The how-to step (2a) and the rescoring step (3) do not change.
  - `dense_cluster_yields_a_promote_delta` already uses three different texts and stays as it is.
  - Green: `cargo test -p me-cognitive --all-features`. Commit: `fix(cognitive): count distinct texts in a group to promote`
- [ ] **3. The record.** Files: `docs/design/adr/0022-nightly-derived-job.md` ("As built": a group counts distinct texts, folded as §5
  folds them; the measured 41 of 124), `docs/reference/mcp-server.md` (the line on promotions of a dense cluster). No executable
  behaviour. Green: `uv run --locked sphinx-build -b html -W --keep-going -E docs docs/_build`.
  Commit: `docs(nightly): say that a group counts distinct texts`

## Documentation

The two files of item 3. `docs/reference/api.md`: N/A, no public function of the facade changes; `folded` is a free function of
`me-types`, which the page does not list.

## Testing

Unit tests of the rule in its own file (item 2), on a store in memory through `TestEngine`. The job's own tests
(`tests/nightly_unit_test.rs`, the server's `nightly.rs`) must stay green: the ones with a group use different texts. Not tested: how
many promotions a real first night then holds; the dry run on a copy says it (124 before; 82 or 83 expected).

## Verification

`cargo test -p me-types -p me-cognitive -p memory-engine -p memory-engine-mcp --all-features --no-fail-fast`, clippy on the workspace
with all features and with default features, Sphinx. One crate's rule and a moved private function: the whole matrix once, on the
landing tree, before READY, as the repository's floor asks for a change of a crate that others depend on.

## Resolution

One independent clean-slate reading, agy (`gemini-4-hydrogen-medium`), 2026-12-30.

1. **Medium, the points' order.** Accepted: grouping by text through a hash map would make the order of the points, and so the clusters
   and `representative_ids`, vary between runs; item 2 now says the points keep the order in which their texts first appear.

