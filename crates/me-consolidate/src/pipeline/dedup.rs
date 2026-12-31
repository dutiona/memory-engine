use std::collections::HashSet;

#[cfg(test)]
use me_types::types::Timestamp;
// `Connection`/`Result`/`FactStore` are production-unused here since `apply_dedup`
// lives in me-backend-sqlite — needed only by this file's own `#[cfg(test)]`
// `local_dedup` helper and the test module below (via `use super::*`).
#[cfg(test)]
use rusqlite::Connection;

#[cfg(test)]
use me_backend_sqlite::store::facts::FactStore;
#[cfg(test)]
use me_types::error::{Result, StorageError};
use me_types::math::cosine_similarity;
use me_types::types::consolidation::{NearPair, NearPairs};
use me_types::types::{Fact, FactId};

/// Floating-point tolerance for the dedup similarity comparison.
///
/// The f32 cosine of two identical vectors is `1.0` only in exact arithmetic;
/// `dot / (√S·√S)` rounds it to `1.0 ± ε` because `√S·√S != S` by up to ~1 ULP.
/// That error is ~`1.2e-7` and dimension-independent (`dot` and the norms
/// accumulate the *same* sum `S`), so `1e-6` clears it with an 8× margin while
/// staying far tighter than any gap between genuinely distinct facts.
const DEDUP_SIMILARITY_EPSILON: f32 = 1e-6;

/// Outcome of the single-connection [`local_dedup`] wrapper.
///
/// Retained as the return shape exercised by this module's unit tests (hence
/// `#[cfg(test)]`): the production path is [`compute_dedup`] → `apply_dedup`, which
/// carries the skip state in [`DedupComputed::skipped`] instead. This enum still encodes
/// the #272 contract — the skip is in the type, never an in-band `usize::MAX` count.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "a DedupOutcome must be inspected — a Skipped pass must suppress the watermark advance"]
enum DedupOutcome {
    /// The pass ran to completion.
    Ran {
        /// Number of near-duplicate facts expired.
        removed: usize,
        /// Ids of the expired facts (so the caller can update vector indexes).
        expired_ids: Vec<i64>,
    },
    /// The pass was skipped because the active corpus exceeded the `max_facts`
    /// safety cap. The orchestrator must NOT advance the consolidation watermark,
    /// so the skipped facts are retried once the corpus shrinks.
    Skipped {
        /// Number of active facts that tripped the cap.
        active_count: usize,
    },
}

/// The similarity of two facts, when it is *at least* `threshold`, compared with a small
/// floating-point tolerance.
///
/// The naive `similarity >= threshold` is unreliable at `threshold = 1.0`: the f32 cosine of
/// *identical* vectors is `1.0` only in exact arithmetic — it rounds to `1.0 ± ε` (e.g.
/// `0.99999994` for `[1, 1, 3]`), so a bare `>=` would non-deterministically miss exact
/// duplicates. Subtracting [`DEDUP_SIMILARITY_EPSILON`] absorbs that noise in both directions, so
/// `dedup_threshold = 1.0` reliably finds exact (and within-noise) duplicates without folding in
/// genuinely distinct facts.
fn near(a: &Fact, b: &Fact, threshold: f32) -> Option<f32> {
    let similarity = cosine_similarity(&a.embedding, &b.embedding);
    (similarity >= threshold - DEDUP_SIMILARITY_EPSILON).then_some(similarity)
}

/// The near pairs of `facts`, newest first and at most `max_pairs` of them: pass 1 as a candidate
/// finder, which decides nothing (ADR-0022 §6).
///
/// `facts` holds unpinned facts, as pass 1 compares: a promoted copy has the vector of its source.
/// Those without a vector are left out. With `members`, only the pairs with a member are listed,
/// and only the members are compared with the others.
pub fn compute_near_pairs(
    facts: Vec<Fact>,
    threshold: f32,
    max_pairs: usize,
    members: Option<&HashSet<FactId>>,
) -> NearPairs {
    near_pairs_by(facts, max_pairs, members, |walked, other| {
        near(walked, other, threshold)
    })
}

/// [`compute_near_pairs`] over the comparison it is given, which a test counts.
fn near_pairs_by(
    mut facts: Vec<Fact>,
    max_pairs: usize,
    members: Option<&HashSet<FactId>>,
    mut compare: impl FnMut(&Fact, &Fact) -> Option<f32>,
) -> NearPairs {
    facts.retain(|fact| !fact.embedding.is_empty());
    facts.sort_unstable_by_key(|fact| std::cmp::Reverse(fact.id));
    let mut pairs = Vec::new();
    let mut complete = true;
    'walk: for (i, walked) in facts.iter().enumerate() {
        let others = match members {
            None => &facts[i + 1..],
            Some(members) if members.contains(&walked.id) => &facts[..],
            Some(_) => continue,
        };
        for other in others {
            // Not itself, and a pair of two members is the higher one's.
            if members.is_some_and(|members| other.id >= walked.id && members.contains(&other.id)) {
                continue;
            }
            let Some(similarity) = compare(walked, other) else {
                continue;
            };
            pairs.push(NearPair {
                older: walked.id.min(other.id),
                newer: walked.id.max(other.id),
                similarity,
            });
            // The walk of every memory finds pairs newest first: one over the cap ends it.
            if members.is_none() && pairs.len() > max_pairs {
                break 'walk;
            }
            // The walk of the members does not, so it cuts as it goes.
            if pairs.len() > max_pairs.saturating_mul(2) {
                complete &= keep_newest(&mut pairs, max_pairs);
            }
        }
    }
    complete &= keep_newest(&mut pairs, max_pairs);
    NearPairs { pairs, complete }
}

/// Keep the `max_pairs` newest pairs, newest first; `false` when one was dropped.
fn keep_newest(pairs: &mut Vec<NearPair>, max_pairs: usize) -> bool {
    pairs.sort_unstable_by_key(|pair| std::cmp::Reverse((pair.newer, pair.older)));
    let all = pairs.len() <= max_pairs;
    pairs.truncate(max_pairs);
    all
}

/// `Expiry` and `DedupComputed` live in `me-types` as pure data; re-exported here so
/// `dedup::{Expiry, DedupComputed}` keep resolving at their original in-crate path.
pub(super) use me_types::types::consolidation::{DedupComputed, Expiry};

/// Compute the local-dedup plan **without touching the store** (#409).
///
/// Compares the facts whose id is above `since` (or all if `None`) against all active facts.
/// Duplicates (cosine ≥ `threshold`, within [`DEDUP_SIMILARITY_EPSILON`]) are resolved
/// by expiring the lower-importance fact ([`choose_expiry`]); the survivor inherits the
/// chain-wide maximum `importance_score` (#264, tracked in a running-max map so a stale
/// in-memory score is never read). Returns the expirations and inherited scores as data
/// for `apply_dedup` to write — no IO happens here, so it is safe to run while the
/// engine holds no lock.
///
/// When `active_facts.len()` exceeds `max_facts` the O(N·M) pass is skipped
/// ([`DedupComputed::skipped`]) so the caller leaves the watermark unadvanced and the
/// over-cap facts are retried once the corpus shrinks.
pub(super) fn compute_dedup(
    active_facts: &[Fact],
    threshold: f32,
    max_facts: usize,
    since: Option<FactId>,
) -> DedupComputed {
    if active_facts.len() > max_facts {
        tracing::warn!(
            count = active_facts.len(),
            max = max_facts,
            "dedup skipped: too many active facts for O(N*M) comparison; \
             watermark will NOT advance so skipped facts are retried when corpus shrinks"
        );
        return DedupComputed::skipped();
    }

    // Split into "new" (to compare) and "all active" (to compare against). New means an id
    // above the watermark, never a `t_created` after it (#1080): ids grow in commit order.
    let new_facts: Vec<&Fact> = since.map_or_else(
        || active_facts.iter().collect(),
        |mark| active_facts.iter().filter(|f| f.id > mark).collect(),
    );

    // `expired_ids` is the loop's skip set (a loser is never re-compared); `expiries` is
    // the ordered plan (loser + its survivor) handed to `apply_dedup`.
    let mut expired_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut expiries: Vec<Expiry> = Vec::new();
    let mut importance_updates: Vec<(i64, f64)> = Vec::new();
    // Running maximum `importance_score` per surviving fact id (#264). The in-memory
    // `active_facts` slice is never mutated, so within a multi-duplicate chain a
    // survivor's in-memory score goes stale once an earlier merge inherited a higher
    // value. This map is the live source of truth; its final state is the set of
    // score writes `apply_dedup` later applies.
    let mut running_scores: std::collections::HashMap<i64, f64> = std::collections::HashMap::new();

    for &new_fact in &new_facts {
        if expired_ids.contains(&new_fact.id) || new_fact.is_pinned {
            continue; // pinned facts are never dedup candidates
        }

        for candidate in active_facts {
            if candidate.id == new_fact.id
                || expired_ids.contains(&candidate.id)
                || candidate.is_pinned
            {
                continue; // skip pinned candidates too
            }

            if near(new_fact, candidate, threshold).is_some() {
                // Expire the lower-importance fact. Tie-break: higher id (newer) expires.
                let expire_id = choose_expiry(
                    new_fact.base_importance,
                    new_fact.id,
                    candidate.base_importance,
                    candidate.id,
                );
                // Survivor inherits the max importance values from the merged pair.
                let (survivor, loser): (&Fact, &Fact) = if expire_id == new_fact.id {
                    (candidate, new_fact)
                } else {
                    (new_fact, candidate)
                };
                expired_ids.insert(expire_id);
                expiries.push(Expiry {
                    loser: expire_id,
                    survivor: survivor.id,
                });
                inherit_max_importance(
                    survivor,
                    loser,
                    &mut importance_updates,
                    &mut running_scores,
                );

                // If the new_fact itself was expired, stop comparing it.
                if expire_id == new_fact.id {
                    break;
                }
            }
        }
    }

    DedupComputed {
        skipped: false,
        expirations: expiries,
        importance_updates,
        importance_score_updates: running_scores.into_iter().collect(),
    }
}

/// Apply a computed dedup plan inside the caller's write context (#409) — lives in
/// `me-backend-sqlite` along with `apply_plan` (`pipeline::apply_plan`), its only
/// production caller (which calls the backend crate's own copy directly through the
/// `StorageBackend` port, not through this crate). Re-exported here so this file's own
/// `#[cfg(test)]`-only [`local_dedup`] wrapper (composing [`compute_dedup`] + `apply_dedup`
/// for this module's unit tests) keeps resolving unchanged. See the backend crate's
/// `consolidation::dedup::apply_dedup` for the full concurrency/#409 doc.
#[cfg(test)]
pub(super) use me_backend_sqlite::consolidation::apply_dedup;

/// Local deduplication pass — compute + apply on a single connection.
///
/// A thin wrapper over [`compute_dedup`] + `apply_dedup`, kept as the per-pass entry
/// point exercised by this module's unit tests (hence `#[cfg(test)]`). The crate's
/// production orchestration no longer calls this: it runs [`compute_dedup`] lock-free
/// and defers the writes to a single final transaction (#409). The behavior is
/// identical.
///
/// `active_facts` is the current active set, loaded once by the caller and shared with
/// the cluster pass (#389). A `threshold` of 1.0 merges only exact duplicates.
#[cfg(test)]
fn local_dedup(
    conn: &Connection,
    embed_dim: usize,
    active_facts: &[Fact],
    threshold: f32,
    max_facts: usize,
    since: Option<FactId>,
    now: Timestamp,
) -> Result<DedupOutcome> {
    let computed = compute_dedup(active_facts, threshold, max_facts, since);
    if computed.skipped {
        return Ok(DedupOutcome::Skipped {
            active_count: active_facts.len(),
        });
    }
    // Mirror the production apply path: the multi-write `apply_dedup` now requires an open
    // transaction (#938), so open one here exactly as `apply_plan` does below the seam.
    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;
    let expired_ids = apply_dedup(&tx, embed_dim, &computed, now)?.expired;
    tx.commit().map_err(StorageError::backend)?;
    Ok(DedupOutcome::Ran {
        removed: expired_ids.len(),
        expired_ids,
    })
}

/// Choose which of two near-duplicate facts to expire: the **lower-importance**
/// one, breaking ties (equal importance) by expiring the **newer** (higher id).
///
/// Pure and total over distinct ids — extracted from the dedup loop so the
/// tie-break rule is property-testable in isolation (#495).
fn choose_expiry(a_importance: f64, a_id: i64, b_importance: f64, b_id: i64) -> i64 {
    if a_importance < b_importance {
        a_id
    } else if a_importance > b_importance {
        b_id
    } else {
        // Equal importance: expire the newer one (higher id).
        a_id.max(b_id)
    }
}

/// Record the higher importance values from the loser into the survivor — as **data**,
/// not DB writes (#409): base `importance` into `importance_updates`, `importance_score`
/// into the `running_scores` running-max map (#264).
///
/// Called after a dedup merge so the survivor ends up with the maximum base `importance`
/// and `importance_score` across the merged pair — and, crucially, across an entire
/// chain of merges onto the same survivor.
///
/// `running_scores` tracks the live maximum `importance_score` per fact id so the
/// decision never reads a stale in-memory value (#264): the in-memory `Fact` is not
/// mutated, so an earlier merge's higher inherited score would otherwise be invisible —
/// and overwritten — by a later, lower one. A fact absent from the map has never
/// inherited, so its in-memory score equals the snapshot value and is a safe fallback.
/// The `loser` is consulted through the map too, so a fact that absorbed a high score
/// before itself being expired passes that score on to its own survivor.
fn inherit_max_importance(
    survivor: &Fact,
    loser: &Fact,
    importance_updates: &mut Vec<(i64, f64)>,
    running_scores: &mut std::collections::HashMap<i64, f64>,
) {
    // Base `importance` inheritance is a structural no-op under the current expiry
    // rule: dedup always expires the lower-importance fact (ties broken by id), so the
    // survivor's `importance` is always >= the loser's and the guard below can never
    // fire. It is kept as a defensive symmetric guard; the assert documents and enforces
    // the invariant so a future change to the expiry rule that breaks it (re-introducing
    // the #264 staleness for this field) fails loudly in tests.
    debug_assert!(
        loser.base_importance <= survivor.base_importance,
        "expiry invariant violated: loser.base_importance ({}) > survivor.base_importance ({}); \
         base-importance inheritance would need the same running-max fix as importance_score",
        loser.base_importance,
        survivor.base_importance
    );
    if loser.base_importance > survivor.base_importance {
        importance_updates.push((survivor.id, loser.base_importance));
    }

    // `importance_score`: compare live (not in-memory) maxima for both facts.
    let survivor_score = running_scores
        .get(&survivor.id)
        .copied()
        .unwrap_or(survivor.importance_score);
    let loser_score = running_scores
        .get(&loser.id)
        .copied()
        .unwrap_or(loser.importance_score);
    if loser_score > survivor_score {
        running_scores.insert(survivor.id, loser_score);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use me_types::types::Duration;

    use me_backend_sqlite::store::schema::{init_schema, open_memory};
    use me_types::types::{FactType, NewFact};

    /// A cap so large the safety check never fires — for tests not exercising the
    /// over-cap skip path. (`usize::MAX` is now just a big number, no longer the
    /// "skipped" sentinel it used to be — that's the whole point of #272.)
    const NO_CAP: usize = usize::MAX;

    impl DedupOutcome {
        /// Assert the pass ran and return `(removed, expired_ids)`.
        fn expect_ran(self) -> (usize, Vec<i64>) {
            match self {
                Self::Ran {
                    removed,
                    expired_ids,
                } => (removed, expired_ids),
                Self::Skipped { active_count } => {
                    panic!(
                        "expected DedupOutcome::Ran, got Skipped {{ active_count: {active_count} }}"
                    )
                }
            }
        }
    }

    fn setup() -> (Connection, usize) {
        let conn = open_memory().unwrap();
        init_schema(&conn).unwrap();
        (conn, 4)
    }

    fn vectors(list: &[&[f32]]) -> Vec<Fact> {
        (1..)
            .zip(list)
            .map(|(id, vector)| {
                let new = NewFact::builder("m", vector.to_vec(), FactType::Episodic).build();
                let mut fact = Fact::from_new_for_arbiter(&new);
                fact.id = id;
                fact
            })
            .collect()
    }

    fn ids(found: &NearPairs) -> Vec<(FactId, FactId)> {
        found.pairs.iter().map(|p| (p.older, p.newer)).collect()
    }

    #[test]
    fn near_pairs_list_each_pair_once_newest_first() {
        let facts = vectors(&[&[1.0, 0.0], &[0.0, 1.0], &[1.0, 0.05], &[1.0, 0.0], &[]]);
        let found = compute_near_pairs(facts, 0.9, NO_CAP, None);
        assert_eq!(ids(&found), [(3, 4), (1, 4), (1, 3)]);
        assert!(found.complete);
        assert!((found.pairs[1].similarity - 1.0).abs() < 1e-6);
        assert!(found.pairs[0].similarity < 1.0);

        // The tolerance of pass 1: identical vectors are near at 1.0 whatever the rounding.
        let identical = vectors(&[&[1.0, 1.0, 3.0], &[1.0, 1.0, 3.0]]);
        assert_eq!(
            ids(&compute_near_pairs(identical, 1.0, NO_CAP, None)),
            [(1, 2)]
        );
    }

    #[test]
    fn near_pairs_stop_at_a_cap_and_say_so() {
        let same = || vectors(&[[1.0, 0.0].as_slice(); 3]);
        let cut = compute_near_pairs(same(), 0.9, 2, None);
        assert_eq!((ids(&cut), cut.complete), (vec![(2, 3), (1, 3)], false));
        assert!(
            compute_near_pairs(same(), 0.9, 3, None).complete,
            "exactly three"
        );
    }

    /// The restricted listing is the whole one filtered to the pairs with a member, found by
    /// walking the members alone.
    #[test]
    fn only_the_members_are_walked() {
        let same = || vectors(&[[1.0, 0.0].as_slice(); 100]);
        let members = HashSet::from([2, 50, 51]);
        let mut compared = Vec::new();
        let found = near_pairs_by(same(), NO_CAP, Some(&members), |walked, other| {
            compared.push((walked.id, other.id));
            near(walked, other, 0.9)
        });
        assert!(compared.len() <= 3 * 99, "{} comparisons", compared.len());
        assert!(
            compared
                .iter()
                .all(|(walked, other)| members.contains(walked) && walked != other)
        );

        let mut expected = compute_near_pairs(same(), 0.9, NO_CAP, None).pairs;
        expected.retain(|p| members.contains(&p.older) || members.contains(&p.newer));
        assert_eq!(expected.len(), 3 * 99 - 3);
        assert_eq!((&found.pairs, found.complete), (&expected, true));
        let cut = compute_near_pairs(same(), 0.9, 3, Some(&members));
        assert_eq!((cut.pairs, cut.complete), (expected[..3].to_vec(), false));
    }

    /// Load the active facts and run `local_dedup` over them — the orchestrator now
    /// owns the single load (#389), so tests mirror that here.
    fn dedup(
        conn: &Connection,
        dim: usize,
        threshold: f32,
        max_facts: usize,
        since: Option<FactId>,
        now: Timestamp,
    ) -> Result<DedupOutcome> {
        let active = FactStore::new(conn, dim).list_active(None)?;
        local_dedup(conn, dim, &active, threshold, max_facts, since, now)
    }

    fn insert_fact(
        conn: &Connection,
        embed_dim: usize,
        content: &str,
        embedding: Vec<f32>,
        importance: f64,
    ) -> i64 {
        let store = FactStore::new(conn, embed_dim);
        store
            .insert(&NewFact {
                content: content.into(),
                content_hash: blake3::hash(content.as_bytes()).to_hex().as_str()[..32].to_string(),
                embedding,
                fact_type: FactType::Semantic,
                t_created: Timestamp::now(),
                t_expired: None,
                t_valid: None,
                t_invalid: None,
                source_event_id: None,
                scope_id: 1,
                base_importance: importance,
                access_count: 0,
                last_accessed: Timestamp::now(),
                metadata: serde_json::json!({}),
                is_pinned: false,
            })
            .unwrap()
    }

    #[test]
    fn near_duplicates_detected() {
        let (conn, dim) = setup();
        // Two nearly identical embeddings
        insert_fact(&conn, dim, "fact A", vec![1.0, 0.0, 0.0, 0.0], 0.5);
        insert_fact(&conn, dim, "fact B", vec![0.99, 0.01, 0.0, 0.0], 0.3);

        let (removed, _) = dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();
        assert_eq!(removed, 1);

        // Lower importance (B) should be expired
        let store = FactStore::new(&conn, dim);
        let active = store.list_active(None).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].content, "fact A");
    }

    #[test]
    fn threshold_one_dedups_exact_duplicates() {
        // `dedup_threshold = 1.0` reliably merges exact duplicates. The f32 cosine
        // of identical vectors can round *below* 1.0 (here ~0.99999994), so a bare
        // `similarity >= threshold` would miss them — the DEDUP_SIMILARITY_EPSILON
        // tolerance is what makes this deterministic. Choosing an embedding whose
        // self-cosine undershoots 1.0 turns this into a genuine regression guard.
        let (conn, dim) = setup();
        let emb = vec![1.0, 1.0, 3.0, 0.0];
        assert!(
            cosine_similarity(&emb, &emb) < 1.0,
            "test premise: self-cosine must undershoot 1.0 to exercise the tolerance, got {}",
            cosine_similarity(&emb, &emb),
        );
        insert_fact(&conn, dim, "identical A", emb.clone(), 0.7);
        insert_fact(&conn, dim, "identical B", emb, 0.3);

        let (removed, _) = dedup(&conn, dim, 1.0, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();
        assert_eq!(removed, 1, "threshold 1.0 must dedup exact duplicates");

        // The lower-importance fact (B) is expired; the survivor is A.
        let store = FactStore::new(&conn, dim);
        let active = store.list_active(None).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].content, "identical A");
    }

    #[test]
    fn dissimilar_facts_not_deduped() {
        let (conn, dim) = setup();
        // Orthogonal embeddings
        insert_fact(&conn, dim, "fact X", vec![1.0, 0.0, 0.0, 0.0], 0.5);
        insert_fact(&conn, dim, "fact Y", vec![0.0, 1.0, 0.0, 0.0], 0.5);

        let (removed, _) = dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();
        assert_eq!(removed, 0);

        let store = FactStore::new(&conn, dim);
        assert_eq!(store.list_active(None).unwrap().len(), 2);
    }

    #[test]
    fn only_facts_above_the_watermark_drive() {
        let (conn, dim) = setup();
        // #495: derive every timestamp from a single captured `base` so the test is
        // deterministic — no race between independent `Timestamp::now()` calls for the
        // fixture, the `since` filter, and the dedup clock.
        let base = Timestamp::now();
        let old_time = base - Duration::days(10);

        // Insert an "old" fact
        let store = FactStore::new(&conn, dim);
        store
            .insert(&NewFact {
                content: "old fact".into(),
                content_hash: "h_old".into(),
                embedding: vec![1.0, 0.0, 0.0, 0.0],
                fact_type: FactType::Semantic,
                t_created: old_time,
                t_expired: None,
                t_valid: None,
                t_invalid: None,
                source_event_id: None,
                scope_id: 1,
                base_importance: 0.5,
                access_count: 0,
                last_accessed: old_time,
                metadata: serde_json::json!({}),
                is_pinned: false,
            })
            .unwrap();

        // Insert a SECOND old fact that is a near-duplicate of "old fact". Both sit
        // at or below the watermark, so the filter must keep them from being compared against
        // each other — this is what makes the test diverge from a no-filter run.
        let old_dup = store
            .insert(&NewFact {
                content: "old dup".into(),
                content_hash: "h_old2".into(),
                embedding: vec![0.999, 0.001, 0.0, 0.0],
                fact_type: FactType::Semantic,
                t_created: old_time,
                t_expired: None,
                t_valid: None,
                t_invalid: None,
                source_event_id: None,
                scope_id: 1,
                base_importance: 0.5,
                access_count: 0,
                last_accessed: old_time,
                metadata: serde_json::json!({}),
                is_pinned: false,
            })
            .unwrap();

        // Insert a "new" near-duplicate (lower importance, so it expires when driven). It is
        // backdated before both old facts (#1080): its id, not its `t_created`, makes it new.
        let backdated = old_time - Duration::days(1);
        store
            .insert(&NewFact {
                content: "new duplicate".into(),
                content_hash: "h_new".into(),
                embedding: vec![0.99, 0.01, 0.0, 0.0],
                fact_type: FactType::Semantic,
                t_created: backdated,
                t_expired: None,
                t_valid: None,
                t_invalid: None,
                source_event_id: None,
                scope_id: 1,
                base_importance: 0.3,
                access_count: 0,
                last_accessed: backdated,
                metadata: serde_json::json!({}),
                is_pinned: false,
            })
            .unwrap();

        // Only facts above the watermark (the old dup's id) DRIVE comparisons — i.e. just
        // the new one, the oldest by `t_created`. It compares against all active and is expired against "old
        // fact" (lower importance). Crucially, the two OLD near-duplicates are never
        // compared against each other (neither drives), so both survive. Without the
        // since-filter, "old fact" would drive and expire "old dup" too (removed=2,
        // one survivor) — so this fixture's result genuinely depends on the filter.
        let (removed, _) = dedup(&conn, dim, 0.90, NO_CAP, Some(old_dup), base)
            .unwrap()
            .expect_ran();
        assert_eq!(
            removed, 1,
            "only the new duplicate is expired (it alone drives)"
        );

        let active = store.list_active(None).unwrap();
        let mut survivors: Vec<&str> = active.iter().map(|f| f.content.as_str()).collect();
        survivors.sort_unstable();
        assert_eq!(
            survivors,
            vec!["old dup", "old fact"],
            "both pre-`since` near-duplicates survive — the filter kept them from \
             driving a comparison against each other"
        );
    }

    #[test]
    fn higher_importance_survives() {
        let (conn, dim) = setup();
        insert_fact(&conn, dim, "low importance", vec![1.0, 0.0, 0.0, 0.0], 0.2);
        insert_fact(
            &conn,
            dim,
            "high importance",
            vec![0.99, 0.01, 0.0, 0.0],
            0.8,
        );

        dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();

        let store = FactStore::new(&conn, dim);
        let active = store.list_active(None).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].content, "high importance");
    }

    #[test]
    fn equal_importance_newer_expires() {
        let (conn, dim) = setup();
        // Same importance — newer (higher id) should be expired
        insert_fact(&conn, dim, "older fact", vec![1.0, 0.0, 0.0, 0.0], 0.5);
        insert_fact(&conn, dim, "newer fact", vec![0.99, 0.01, 0.0, 0.0], 0.5);

        dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();

        let store = FactStore::new(&conn, dim);
        let active = store.list_active(None).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].content, "older fact");
    }

    fn insert_pinned_fact(
        conn: &Connection,
        embed_dim: usize,
        content: &str,
        embedding: Vec<f32>,
        importance: f64,
        is_pinned: bool,
    ) -> i64 {
        let store = FactStore::new(conn, embed_dim);
        store
            .insert(&NewFact {
                content: content.into(),
                content_hash: blake3::hash(content.as_bytes()).to_hex().as_str()[..32].to_string(),
                embedding,
                fact_type: FactType::Semantic,
                t_created: Timestamp::now(),
                t_expired: None,
                t_valid: None,
                t_invalid: None,
                source_event_id: None,
                scope_id: 1,
                base_importance: importance,
                access_count: 0,
                last_accessed: Timestamp::now(),
                metadata: serde_json::json!({}),
                is_pinned,
            })
            .unwrap()
    }

    #[test]
    fn pinned_facts_not_deduped() {
        let (conn, dim) = setup();
        // Insert a pinned fact and a near-duplicate unpinned fact
        insert_pinned_fact(
            &conn,
            dim,
            "pinned fact",
            vec![1.0, 0.0, 0.0, 0.0],
            0.5,
            true,
        );
        insert_pinned_fact(
            &conn,
            dim,
            "pinned fact copy",
            vec![0.99, 0.01, 0.0, 0.0],
            0.5,
            false,
        );

        let (removed, _) = dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();
        // Neither should be deduped because one is pinned
        assert_eq!(removed, 0);

        let store = FactStore::new(&conn, dim);
        let active = store.list_active(None).unwrap();
        assert_eq!(active.len(), 2);
    }

    #[test]
    fn both_pinned_not_deduped() {
        let (conn, dim) = setup();
        insert_pinned_fact(&conn, dim, "pinned A", vec![1.0, 0.0, 0.0, 0.0], 0.5, true);
        insert_pinned_fact(
            &conn,
            dim,
            "pinned B",
            vec![0.99, 0.01, 0.0, 0.0],
            0.8,
            true,
        );

        let (removed, _) = dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();
        assert_eq!(removed, 0);

        let store = FactStore::new(&conn, dim);
        assert_eq!(store.list_active(None).unwrap().len(), 2);
    }

    #[test]
    fn survivor_inherits_max_importance() {
        let (conn, dim) = setup();
        // Low importance fact, high importance fact — near-duplicate embeddings
        insert_fact(&conn, dim, "low imp", vec![1.0, 0.0, 0.0, 0.0], 0.3);
        insert_fact(&conn, dim, "high imp", vec![0.99, 0.01, 0.0, 0.0], 0.9);

        // Set distinct importance_scores before dedup
        let store = FactStore::new(&conn, dim);
        store.update_importance_score(1, 0.8).unwrap(); // low imp fact gets higher score
        store.update_importance_score(2, 0.4).unwrap(); // high imp fact gets lower score

        dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();

        let active = store.list_active(None).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].content, "high imp");
        // Survivor inherits max base importance (0.9 > 0.3)
        assert!((active[0].base_importance - 0.9).abs() < f64::EPSILON);
        // Survivor inherits max importance_score (0.8 > 0.4)
        assert!(
            (active[0].importance_score - 0.8).abs() < f64::EPSILON,
            "expected importance_score 0.8, got {}",
            active[0].importance_score
        );
    }

    /// Regression for #264: when a chain of 3+ near-duplicates collapses onto a
    /// single survivor, that survivor must inherit the MAXIMUM `importance_score`
    /// across the whole chain — not whichever loser it happened to merge with last.
    ///
    /// The pre-fix bug read the survivor's *stale in-memory* score on every merge:
    /// the in-memory `active_facts` Vec is never updated after a DB write, so a
    /// later, lower loser score (C's 0.5) silently overwrote an earlier, higher one
    /// (B's 0.8). The existing `survivor_inherits_max_importance` test only exercises
    /// the two-fact case and cannot catch this.
    #[test]
    fn survivor_inherits_max_importance_across_multi_duplicate_chain() {
        let (conn, dim) = setup();
        // Three near-duplicates (all pairwise cosine > 0.90) with EQUAL base
        // importance, so the tie-break (higher id expires) makes the lowest-id fact
        // (A) the sole survivor that B and C both merge into.
        let a = insert_fact(&conn, dim, "A", vec![1.0, 0.0, 0.0, 0.0], 0.5);
        let b = insert_fact(&conn, dim, "B", vec![0.99, 0.01, 0.0, 0.0], 0.5);
        let c = insert_fact(&conn, dim, "C", vec![0.98, 0.02, 0.0, 0.0], 0.5);

        // Survivor A starts LOW; the chain-wide maximum is B's 0.8. C (merged last)
        // is 0.5 — the value the stale-read bug wrongly leaves behind.
        let store = FactStore::new(&conn, dim);
        store.update_importance_score(a, 0.3).unwrap();
        store.update_importance_score(b, 0.8).unwrap(); // the true maximum
        store.update_importance_score(c, 0.5).unwrap();

        let (removed, _) = dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();
        assert_eq!(removed, 2, "B and C both collapse onto A");

        let active = store.list_active(None).unwrap();
        assert_eq!(active.len(), 1);
        // Pin the collapse topology: A is the survivor. The 0.8-vs-0.5 regression
        // value is order-sensitive — it assumes the merge order A→B then A→C, which
        // now holds as a contract: `list_active` is `ORDER BY id` (#495), so it scans
        // in rowid (insertion) order rather than relying on an implicit SQLite default.
        assert_eq!(active[0].id, a);
        assert_eq!(active[0].content, "A");
        assert!(
            (active[0].importance_score - 0.8).abs() < f64::EPSILON,
            "survivor must hold the chain-wide max importance_score 0.8, got {} \
             (the stale-read bug overwrites B's 0.8 with C's 0.5)",
            active[0].importance_score
        );
    }

    /// Regression for #264 (loser-side propagation): a fact that absorbs a high
    /// `importance_score` *as a survivor* and is then itself expired *as a loser*
    /// must pass the absorbed score on to its final survivor. This exercises the
    /// `running_scores.get(&loser.id)` branch — the half of the fix the pure-survivor
    /// chain test above cannot reach.
    #[test]
    fn survivor_then_loser_propagates_absorbed_score() {
        let (conn, dim) = setup();
        // Near-duplicates with ASCENDING base importance so the expiry rule (expire
        // the lower-importance fact) makes B survive L, then A survive B:
        //   L(imp 0.2) loses to B(imp 0.5) → B absorbs L's high score 0.9
        //   B(imp 0.5) loses to A(imp 0.8) → A must inherit that 0.9 via the map
        let l = insert_fact(&conn, dim, "L", vec![1.0, 0.0, 0.0, 0.0], 0.2);
        let b = insert_fact(&conn, dim, "B", vec![0.99, 0.01, 0.0, 0.0], 0.5);
        let a = insert_fact(&conn, dim, "A", vec![0.98, 0.02, 0.0, 0.0], 0.8);

        let store = FactStore::new(&conn, dim);
        store.update_importance_score(l, 0.9).unwrap(); // the score that must survive two hops
        store.update_importance_score(b, 0.1).unwrap();
        store.update_importance_score(a, 0.1).unwrap();

        let (removed, _) = dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();
        assert_eq!(removed, 2, "L collapses onto B, then B onto A");

        let active = store.list_active(None).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, a);
        assert!(
            (active[0].importance_score - 0.9).abs() < f64::EPSILON,
            "final survivor must inherit the score absorbed by an intermediate \
             survivor (0.9), got {} (stale-read bug reads B's in-memory 0.1)",
            active[0].importance_score
        );
    }

    /// #895: `apply_dedup` writes the inherited `importance_score`s through a single
    /// bulk `update_importance_scores_bulk` UPDATE instead of an N+1 per-row loop. This
    /// exercises the bulk path with **more than one** score write in a single apply — two
    /// mutually-dissimilar duplicate groups, each producing a distinct survivor that
    /// inherits its loser's higher score — so `importance_score_updates` carries two
    /// entries and both must land. A regression to a partial/mis-keyed bulk statement (or
    /// a survivor missed by the `json_each` join) shows up as a wrong score on either
    /// survivor.
    #[test]
    fn apply_dedup_bulk_updates_all_survivor_scores() {
        let (conn, dim) = setup();
        // Group 1 near [1,0,0,0]; A survives (higher base importance), B is the loser.
        let a = insert_fact(&conn, dim, "A", vec![1.0, 0.0, 0.0, 0.0], 0.9);
        let b = insert_fact(&conn, dim, "B", vec![0.99, 0.01, 0.0, 0.0], 0.3);
        // Group 2 near [0,0,1,0] (orthogonal to group 1, so the groups never merge across);
        // C survives (higher base importance), D is the loser.
        let c = insert_fact(&conn, dim, "C", vec![0.0, 0.0, 1.0, 0.0], 0.9);
        let d = insert_fact(&conn, dim, "D", vec![0.0, 0.01, 0.99, 0.0], 0.3);

        // Each survivor starts LOW; its group's loser holds the higher score it must inherit.
        let store = FactStore::new(&conn, dim);
        store.update_importance_score(a, 0.2).unwrap();
        store.update_importance_score(b, 0.8).unwrap(); // A inherits 0.8
        store.update_importance_score(c, 0.1).unwrap();
        store.update_importance_score(d, 0.7).unwrap(); // C inherits 0.7

        let (removed, _) = dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();
        assert_eq!(removed, 2, "one loser per group collapses (B, D)");

        // Both survivors remain, each carrying the score bulk-written in a single UPDATE.
        let active = store.list_active(None).unwrap();
        assert_eq!(active.len(), 2);
        let score_of = |id: i64| {
            active
                .iter()
                .find(|f| f.id == id)
                .unwrap_or_else(|| panic!("survivor {id} must be active"))
                .importance_score
        };
        assert!(
            (score_of(a) - 0.8).abs() < f64::EPSILON,
            "survivor A must inherit 0.8 via the bulk write, got {}",
            score_of(a)
        );
        assert!(
            (score_of(c) - 0.7).abs() < f64::EPSILON,
            "survivor C must inherit 0.7 via the bulk write, got {}",
            score_of(c)
        );
    }

    #[test]
    fn empty_db_dedup_is_noop() {
        let (conn, dim) = setup();
        // No facts in the DB — dedup must return (0, []) without error.
        let (removed, expired) = dedup(&conn, dim, 0.90, NO_CAP, None, Timestamp::now())
            .unwrap()
            .expect_ran();
        assert_eq!(removed, 0);
        assert_eq!(expired, [] as [i64; 0]);

        let store = FactStore::new(&conn, dim);
        assert_eq!(store.list_active(None).unwrap(), []);
    }

    /// #272/#345/#142: when the active corpus exceeds the injected cap, the pass
    /// returns `DedupOutcome::Skipped { active_count }` instead of the old
    /// `usize::MAX` magic value — assertable directly, and no facts are touched.
    /// The injected cap is what makes this testable without a 50 000-fact corpus.
    #[test]
    fn over_cap_returns_skipped_without_expiring() {
        let (conn, dim) = setup();
        // Two near-duplicates that WOULD collapse under the normal path...
        insert_fact(&conn, dim, "dup A", vec![1.0, 0.0, 0.0, 0.0], 0.5);
        insert_fact(&conn, dim, "dup B", vec![0.99, 0.01, 0.0, 0.0], 0.5);

        // ...but a cap of 1 (corpus is 2) trips the safety skip.
        let outcome = dedup(&conn, dim, 0.90, 1, None, Timestamp::now()).unwrap();
        assert_eq!(
            outcome,
            DedupOutcome::Skipped { active_count: 2 },
            "over-cap dedup must report Skipped with the tripping count, not run"
        );

        // Skipped means untouched: both facts remain active.
        let store = FactStore::new(&conn, dim);
        assert_eq!(store.list_active(None).unwrap().len(), 2);
    }

    /// The merges a run plans for the memories above `since`, as (loser, survivor).
    fn planned(conn: &Connection, dim: usize, since: FactId) -> Vec<(FactId, FactId)> {
        let mut active = FactStore::new(conn, dim).list_active(None).unwrap();
        active.sort_unstable_by_key(|fact| fact.id);
        let plan = compute_dedup(&active, 0.90, usize::MAX, Some(since));
        let pairs = plan.expirations.iter();
        pairs
            .map(|expiry| (expiry.loser, expiry.survivor))
            .collect()
    }

    /// Once merged away, a memory is compared no further: one it has not met yet stays. One it
    /// took before that is gone, so the order counts: here it meets `kept` first.
    #[test]
    fn a_memory_merged_away_is_compared_no_further() {
        let (conn, dim) = setup();
        // 20 degrees apart: each is near its neighbour, the two ends are not near each other.
        let kept = insert_fact(&conn, dim, "kept", vec![1.0, 0.0, 0.0, 0.0], 0.9);
        let far = insert_fact(&conn, dim, "far", vec![0.766, 0.643, 0.0, 0.0], 0.3);
        let new = insert_fact(&conn, dim, "between", vec![0.940, 0.342, 0.0, 0.0], 0.5);

        assert_eq!(planned(&conn, dim, far), [(new, kept)]);
    }

    /// The memory kept takes every copy of it in one run, not the first alone.
    #[test]
    fn the_memory_kept_takes_all_its_copies() {
        let (conn, dim) = setup();
        let first = insert_fact(&conn, dim, "one", vec![1.0, 0.0, 0.0, 0.0], 0.5);
        let second = insert_fact(&conn, dim, "two", vec![0.99, 0.01, 0.0, 0.0], 0.3);
        let new = insert_fact(&conn, dim, "three", vec![0.98, 0.02, 0.0, 0.0], 0.9);

        assert_eq!(planned(&conn, dim, second), [(first, new), (second, new)]);
    }

    /// Boundary: a corpus exactly AT the cap must RUN (the predicate is strict `>`),
    /// not skip. Guards against a `>` → `>=` off-by-one in the cap check.
    #[test]
    fn corpus_at_cap_runs_not_skipped() {
        let (conn, dim) = setup();
        insert_fact(&conn, dim, "dup A", vec![1.0, 0.0, 0.0, 0.0], 0.5);
        insert_fact(&conn, dim, "dup B", vec![0.99, 0.01, 0.0, 0.0], 0.5);

        // corpus len == cap (2 == 2): NOT over cap → runs and collapses the pair.
        let (removed, _) = dedup(&conn, dim, 0.90, 2, None, Timestamp::now())
            .unwrap()
            .expect_ran();
        assert_eq!(removed, 1, "a corpus exactly at the cap must run, not skip");
    }

    // --- #495: property-based coverage of the dedup tie-break (`choose_expiry`) ---

    use proptest::prelude::*;

    proptest! {
        /// For distinct importances, the lower-importance fact is always expired
        /// (the survivor keeps the higher importance).
        #[test]
        fn choose_expiry_expires_lower_importance(
            a_imp in 0.0f64..=1.0,
            a_id in 1i64..10_000,
            b_imp in 0.0f64..=1.0,
            b_id in 1i64..10_000,
        ) {
            prop_assume!(a_id != b_id);
            // Meaningfully distinct importances so the `<`/`>` branch is unambiguous.
            prop_assume!((a_imp - b_imp).abs() > 1e-9);
            let expired = choose_expiry(a_imp, a_id, b_imp, b_id);
            let lower_id = if a_imp < b_imp { a_id } else { b_id };
            prop_assert_eq!(expired, lower_id);
        }

        /// On equal importance, the newer (higher id) fact is expired — the
        /// deterministic tie-break.
        #[test]
        fn choose_expiry_tie_breaks_to_higher_id(
            imp in 0.0f64..=1.0,
            a_id in 1i64..10_000,
            b_id in 1i64..10_000,
        ) {
            prop_assume!(a_id != b_id);
            prop_assert_eq!(choose_expiry(imp, a_id, imp, b_id), a_id.max(b_id));
        }
    }
}
