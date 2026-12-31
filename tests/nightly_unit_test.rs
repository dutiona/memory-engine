//! One unit of the nightly job (#1289, ADR-0022 §4-§6): what it applies, holds, refuses and
//! observes, and what its commit keeps.
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use memory_engine::error::{CycleError, MemoryError};
use memory_engine::traits::{
    ConsolidationConfig, EmbeddingProvider, SummarizableContent, SummaryGenerator,
};
use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord};
use memory_engine::types::nightly::{
    Decision, NextProposal, NightlyRun, NightlyTrigger, NoSummary, ProposalAct, ProposalChange,
    ProposalRefusal, ReportedDelta, RunNames, RunUnit, SegmentName, UnitRecord, Verdict, Waiting,
};
use memory_engine::types::{Duration, Timestamp};
use memory_engine::{
    AddFactOptions, AddFactRequest, CycleDelta, EmbeddingFingerprint, EventType, FactType,
    MemoryEngine, NewEvent, Outcome, PreparedUnit, VisibilityClass, read_last_nightly,
    read_nightly_next, read_nightly_proposal, read_nightly_run, read_nightly_runs,
};
use rusqlite::Connection;
use rusqlite::types::Value;
use serde_json::json;

const DIM: usize = 4;
const USER: &str = "user:alice";
const P: &str = "user:alice/project:p";
const SESSION: &str = "session-0b6c1f";

const E1: [f32; DIM] = [1.0, 0.0, 0.0, 0.0];
const E2: [f32; DIM] = [0.0, 1.0, 0.0, 0.0];
const E3: [f32; DIM] = [0.0, 0.0, 1.0, 0.0];
const E4: [f32; DIM] = [0.0, 0.0, 0.0, 1.0];

/// In the text of every memory of [`corpus`], and nowhere else.
const SENTINEL: &str = "zanzibar";

// ── The store ────────────────────────────────────────────────────────────────

struct Store {
    _dir: tempfile::TempDir,
    db: PathBuf,
    engine: MemoryEngine,
}

impl Store {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let engine = MemoryEngine::builder(DIM).path(&db).build().unwrap();
        for path in [USER, P] {
            engine.ensure_scope_path(path).await.unwrap();
        }
        Self {
            _dir: dir,
            db,
            engine,
        }
    }

    async fn add(&self, content: &str, vector: [f32; DIM], opts: AddFactOptions) -> i64 {
        self.add_at(P, content, vector, opts).await
    }

    async fn add_at(
        &self,
        home: &str,
        content: &str,
        vector: [f32; DIM],
        opts: AddFactOptions,
    ) -> i64 {
        let request = AddFactRequest {
            content: content.into(),
            fact_type: FactType::Semantic,
            source_event_id: None,
            scope: Some(home.into()),
            opts: Some(opts),
        };
        let declared = EmbeddingFingerprint::new("mock", "test", DIM);
        self.engine
            .add_fact_precomputed(&request, vector.to_vec(), &declared, None)
            .await
            .unwrap()
    }

    async fn outcomes(&self, id: i64, outcome: Outcome, times: usize) {
        for _ in 0..times {
            self.engine.record_outcome(id, outcome).await.unwrap();
        }
    }

    async fn class(&self) -> VisibilityClass {
        self.class_of(P).await
    }

    async fn class_of(&self, home: &str) -> VisibilityClass {
        let id = |path| self.engine.resolve_scope_path(path).unwrap();
        let (home, user) = (id(home), id(USER));
        self.engine.visibility_class(home, user).await.unwrap()
    }

    async fn prepare(&self, run: Timestamp) -> PreparedUnit {
        let class = self.class().await;
        self.engine.prepare_unit(class, run).await.unwrap()
    }

    async fn unit(&self, run: Timestamp) -> UnitRecord {
        let unit = self.prepare(run).await;
        self.engine.commit_unit(&unit, &[]).await.unwrap().record
    }

    /// An ended segment of P whose last prompt got no answer.
    async fn ended_segment(&self) -> i64 {
        let at = Timestamp::from_ymd_hms(2026, 11, 21, 9, 0, 0).unwrap();
        let delivery = Delivery {
            machine: "laptop".into(),
            event_id: "e1".into(),
            time: at,
            seq: 1,
            harness: "claude-code".into(),
            client_version: "1.0.0".into(),
            body_sha256: [0; 32],
            body_size: 100,
            received_at: at,
            home: P.into(),
            provenance: json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
        };
        let record = NeutralRecord {
            session_id: SESSION.into(),
            actor: Actor::Main,
            cwd: None,
            harness_version: None,
            content: Content::Prompt {
                text: Some("go".into()),
            },
        };
        self.engine
            .record_lifecycle_event(&delivery, Ok(record), &[])
            .await
            .unwrap();
        let later = at + Duration::seconds(3600);
        assert_eq!(self.engine.end_idle_segments(later).await.unwrap(), 1);
        self.engine.pending_segments().await.unwrap()[0]
    }

    /// The cells of every row `sql` selects.
    fn rows(&self, sql: &str) -> Vec<Vec<Value>> {
        let conn = Connection::open(&self.db).unwrap();
        let mut statement = conn.prepare(sql).unwrap();
        let columns = statement.column_count();
        statement
            .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
}

fn captured() -> AddFactOptions {
    AddFactOptions {
        metadata: Some(json!({ "capture": "final_message" })),
        ..AddFactOptions::default()
    }
}

/// Captured, and valid since `since`.
fn captured_since(since: &str) -> AddFactOptions {
    AddFactOptions {
        t_valid: Some(Timestamp::parse_rfc3339(since).unwrap()),
        ..captured()
    }
}

/// What `remember` stores: no capture marker.
fn remembered() -> AddFactOptions {
    AddFactOptions::default()
}

fn run(hour: u8) -> Timestamp {
    Timestamp::from_ymd_hms(2026, 12, 26, hour, 15, 0).unwrap()
}

const fn nightly_run(started: Timestamp) -> NightlyRun {
    NightlyRun {
        run: started,
        trigger: NightlyTrigger::Schedule,
        ended_at: None,
        waiting: 0,
    }
}

/// The proposal to retire the copy `old_id` for `new_id`.
fn held(old_id: i64, new_id: i64) -> ReportedDelta {
    ReportedDelta {
        delta: CycleDelta::Supersede { old_id, new_id },
        ground: "identical text".into(),
        before: None,
    }
}

fn observed(record: &UnitRecord) -> Vec<(Vec<i64>, &str)> {
    record
        .observed
        .iter()
        .map(|o| (o.facts.clone(), o.ground.as_str()))
        .collect()
}

/// One of each thing a unit reports: a cluster, two identical texts, a copy with one number
/// changed, a captured and a user-written memory with three negative outcomes, and a memory with a
/// positive one.
async fn corpus(store: &Store) {
    let add = async |text: &str, vector, opts| {
        store.add(&format!("{SENTINEL} {text}"), vector, opts).await
    };
    for text in ["we build with ninja", "ninja builds it", "use ninja"] {
        add(text, E1, captured()).await;
    }
    for _ in 0..2 {
        add("the port is 8080", E2, captured()).await;
    }
    for limit in ["512", "1024"] {
        add(&format!("the limit is {limit}"), E3, captured()).await;
    }
    let wrong = add("the server is on mars", E4, captured()).await;
    let disliked = add("always rebase", E1.map(|x| -x), remembered()).await;
    let liked = add("run the linter", E2.map(|x| -x), captured()).await;
    store.outcomes(wrong, Outcome::Negative, 3).await;
    store.outcomes(disliked, Outcome::Negative, 3).await;
    store.outcomes(liked, Outcome::Positive, 1).await;
}

// ── What a unit may do ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_night_expires_supersedes_and_pins_nothing() {
    let store = Store::new().await;
    corpus(&store).await;
    let segment = store.ended_segment().await;
    let work = store
        .engine
        .session_work(segment, &[segment])
        .await
        .unwrap();
    let [work] = work.as_slice() else {
        panic!("one segment listed: {work:?}");
    };
    let facts = "SELECT id, t_expired, t_invalid, is_pinned, content FROM facts ORDER BY id";
    let counts = "SELECT (SELECT COUNT(*) FROM facts), (SELECT COUNT(*) FROM edges),
                         (SELECT COUNT(*) FROM lineage)";
    let before = (store.rows(facts), store.rows(counts));

    let unit = store.prepare(run(1)).await;
    assert_eq!(store.rows("SELECT id FROM nightly_units").len(), 0);
    let kept = store
        .engine
        .commit_unit(&unit, &[(segment, work.no_summary)])
        .await
        .unwrap()
        .record;

    assert_eq!((store.rows(facts), store.rows(counts)), before);
    // It did decide something, or the comparison above proves nothing.
    let decided = (
        kept.applied.len(),
        kept.held.len(),
        kept.refused.len(),
        kept.observed.len(),
    );
    assert_eq!(decided, (1, 2, 1, 5), "{kept:?}");
    assert_eq!(
        kept.held[0].ground,
        "the most important of 3 similar memories"
    );
    assert_eq!(
        kept.observed[0].ground,
        "3 or more negative outcomes, no positive one; no accepted ground to retire"
    );
    assert_eq!(
        (kept.applied[0].before, kept.applied[0].ground.as_str()),
        (Some(0.5), "recorded outcomes")
    );
    assert_eq!(kept.segments, [segment]);
    assert_eq!(kept.no_summary, [(segment, NoSummary::WentOn)]);
    assert_eq!(store.engine.pending_segments().await.unwrap(), [0_i64; 0]);
}

#[tokio::test]
async fn the_same_text_is_held_and_a_changed_number_is_only_observed() {
    let store = Store::new().await;
    let first = store.add("the port is 8080", E2, captured()).await;
    let again = store.add("The  port is\n8080", E2, captured()).await;
    let low = store.add("the limit is 512", E3, captured()).await;
    let high = store.add("the limit is 1024", E3, captured()).await;
    // The older copy is the one valid first, not the one stored first.
    let since = captured_since("2026-02-01T00:00:00Z");
    let late = store.add("use ninja", E4, since).await;
    let since = captured_since("2026-01-01T00:00:00Z");
    let early = store.add("use ninja", E4, since).await;

    let record = store.unit(run(1)).await;
    assert_eq!(record.held, [held(again, first), held(late, early)]);
    assert_eq!(
        observed(&record),
        [(vec![low, high], "similar, not identical")]
    );
    assert!(record.observed[0].similarity.unwrap() > 0.99);
    assert_eq!((record.observed_total, record.pairs_complete), (1, true));
}

/// A unit whose memories have more near pairs than one listing returns says so (#1277).
#[tokio::test]
async fn a_unit_says_when_its_list_of_pairs_was_cut() {
    let store = Store::new().await;
    for i in 0..512 {
        store.add(&format!("memory {i}"), E1, captured()).await;
    }
    // The first 256 have 32,640 pairs among them; the next 256 have as many, and 65,536 with the
    // first: more than the 50,000 of one listing.
    let first = store.unit(run(1)).await;
    let second = store.unit(run(2)).await;
    assert_eq!((first.read.len(), second.read.len()), (256, 256));
    assert_eq!((first.pairs_complete, second.pairs_complete), (true, false));
}

#[tokio::test]
async fn the_users_own_copy_is_never_the_one_retired() {
    let store = Store::new().await;
    let copy = store.add("prefer doctest", E2, captured()).await;
    let theirs = store.add("prefer doctest", E2, remembered()).await;
    let one = store.add("never force push", E3, remembered()).await;
    let two = store.add("Never force push", E3, remembered()).await;
    let third = store.add("never force push", E3, captured()).await;
    let disliked = store.add("always rebase", E4, remembered()).await;
    store.outcomes(disliked, Outcome::Negative, 3).await;

    let record = store.unit(run(1)).await;
    // The three memories of one vector hold one text: copies make no group (#1403), so only
    // the retirements are held here.
    let retirements: Vec<&ReportedDelta> = record
        .held
        .iter()
        .filter(|h| matches!(h.delta, CycleDelta::Supersede { .. }))
        .collect();
    assert_eq!(retirements, [&held(copy, theirs), &held(third, one)]);
    assert_eq!(observed(&record), [(vec![one, two], "identical text")]);
    assert!(
        matches!(
            record.refused.as_slice(),
            [ReportedDelta { delta: CycleDelta::Quarantine { fact_id, .. }, ground, .. }]
                if *fact_id == disliked && ground == "it names a memory the user wrote"
        ),
        "{:?}",
        record.refused
    );
}

#[tokio::test]
async fn a_third_copy_adds_one_proposal() {
    let store = Store::new().await;
    let first = store.add("the port is 8080", E2, captured()).await;
    let second = store.add("the port is 8080", E2, captured()).await;
    assert_eq!(store.unit(run(1)).await.held, [held(second, first)]);

    let third = store.add("the port is 8080", E2, captured()).await;
    let record = store.unit(run(2)).await;
    assert_eq!(record.read, [third]);
    assert_eq!(record.held, [held(third, first)]);
    assert_eq!(observed(&record), []);
}

#[tokio::test]
async fn a_second_unit_proposes_nothing_again() {
    let store = Store::new().await;
    store.add("the port is 8080", E2, captured()).await;
    store.add("the port is 8080", E2, captured()).await;
    store.add("the limit is 512", E3, captured()).await;
    store.add("the limit is 1024", E3, captured()).await;
    let first = store.unit(run(1)).await;
    assert_eq!((first.held.len(), first.observed.len()), (1, 1));

    let new = store.add("something else", E4, captured()).await;
    for read in [vec![new], Vec::new()] {
        let record = store.unit(run(2)).await;
        assert_eq!(record.read, read);
        assert_eq!(record.held, []);
        assert_eq!((observed(&record), record.observed_total), (Vec::new(), 0));
    }
}

#[tokio::test]
async fn a_backlog_over_the_bound_is_taken_run_after_run() {
    let store = Store::new().await;
    assert_eq!(read_last_nightly(&store.db).unwrap(), None);
    let home = store.class().await.home();
    // One unit's share in one direction, then 4 a little off it: near all of them, nearer
    // each other.
    for i in 0..256 {
        store.add(&format!("memory {i}"), E1, captured()).await;
    }
    for i in 0..4 {
        let off = [0.95, 0.312_25, 0.0, 0.0];
        store.add(&format!("later {i}"), off, captured()).await;
    }

    let first = store.unit(run(1)).await;
    assert_eq!((first.read.len(), first.more), (256, true));
    // Among those read: a pair with a memory left for later is that unit's.
    let among_first = 256 * 255 / 2;
    assert_eq!(
        (first.observed.len(), first.observed_total),
        (200, among_first)
    );
    assert_eq!(store.engine.nightly_backlog().await.unwrap(), [home]);
    store
        .engine
        .keep_nightly_run(&nightly_run(run(1)))
        .await
        .unwrap();

    let second = store.unit(run(2)).await;
    assert_eq!((second.read.len(), second.more), (4, false));
    assert_eq!(second.observed_total, 260 * 259 / 2 - among_first);
    // The most similar pairs are the ones kept, first.
    let near: Vec<bool> = second
        .observed
        .iter()
        .map(|o| o.similarity.unwrap() > 0.99)
        .collect();
    assert_eq!(near, [vec![true; 6], vec![false; 194]].concat());
    assert_eq!(store.engine.nightly_backlog().await.unwrap(), [0_i64; 0]);

    // The last run's units alone.
    let kept = nightly_run(run(2));
    store.engine.keep_nightly_run(&kept).await.unwrap();
    let last = read_last_nightly(&store.db).unwrap().unwrap();
    let second = RunUnit {
        id: Some(2),
        record: second,
    };
    assert_eq!((last.run, last.units), (kept, vec![second]));

    // A failed unit puts its Home back on the backlog.
    let failed = store
        .engine
        .fail_unit(home, run(3), "storage")
        .await
        .unwrap();
    assert_eq!(failed.record.failed.as_deref(), Some("storage"));
    assert_eq!(store.engine.nightly_backlog().await.unwrap(), [home]);
    store
        .engine
        .keep_nightly_run(&nightly_run(run(3)))
        .await
        .unwrap();
    let units = read_last_nightly(&store.db).unwrap().unwrap().units;
    assert_eq!(units, [failed], "kept as it is returned");
}

#[tokio::test]
async fn a_memory_moved_between_prepare_and_commit_fails_the_unit() {
    let store = Store::new().await;
    let id = store.add("p memory", E1, captured()).await;
    store.outcomes(id, Outcome::Positive, 1).await;
    let segment = store.ended_segment().await;
    let unit = store.prepare(run(1)).await;
    assert_eq!(unit.record().applied.len(), 1);

    let record = NewEvent {
        timestamp: Timestamp::now(),
        event_type: EventType::MemoryOp,
        payload: json!({}),
        source: "test".into(),
        session_id: None,
        scope_id: 1,
        origin_node_id: "test".into(),
        sequence_id: 0,
        created_at: None,
    };
    let home = store.class().await.home();
    store
        .engine
        .move_fact(id, home, USER, USER, &record)
        .await
        .unwrap();
    let before = store.engine.get_fact(id).await.unwrap();

    let err = store
        .engine
        .commit_unit(&unit, &[(segment, None)])
        .await
        .unwrap_err();
    assert!(
        matches!(err, MemoryError::Cycle(CycleError::OutsideClass { fact_id }) if fact_id == Some(id)),
        "{err:?}"
    );
    assert_eq!(store.engine.get_fact(id).await.unwrap(), before);
    assert_eq!(store.rows("SELECT id FROM nightly_units").len(), 0);
    assert_eq!(store.engine.pending_segments().await.unwrap(), [segment]);
}

#[tokio::test]
async fn no_memory_text_reaches_a_kept_report() {
    let store = Store::new().await;
    corpus(&store).await;
    let segment = store.ended_segment().await;
    let unit = store.prepare(run(1)).await;
    let record = store
        .engine
        .commit_unit(&unit, &[(segment, Some(NoSummary::WentOn))])
        .await
        .unwrap()
        .record;
    store
        .engine
        .keep_nightly_run(&nightly_run(run(1)))
        .await
        .unwrap();
    // Every list a record can quote a memory in has an entry.
    assert!(!record.applied.is_empty() && !record.held.is_empty());
    assert!(!record.refused.is_empty() && !record.observed.is_empty());
    assert_eq!(record.no_summary, [(segment, NoSummary::WentOn)]);

    // Nor the names a report gives its Home and segment: those are read when it is shown.
    for sql in ["SELECT * FROM nightly_units", "SELECT * FROM config"] {
        let rows = format!("{:?}", store.rows(sql));
        for text in [SENTINEL, SESSION, "laptop", P] {
            assert!(!rows.contains(text), "{sql} holds {text}: {rows}");
        }
    }
    // The search can find them: the memories and the segment hold them.
    let facts = format!("{:?}", store.rows("SELECT content FROM facts"));
    assert!(facts.contains(SENTINEL));
    let segments = "SELECT machine, session_id FROM lifecycle_segments";
    let segments = format!("{:?}", store.rows(segments));
    assert!(segments.contains(SESSION) && segments.contains("laptop"));
}

#[tokio::test]
async fn the_last_run_is_read_with_the_names_of_its_homes_and_segments() {
    let store = Store::new().await;
    let segment = store.ended_segment().await;
    let home = store.class().await.home();
    store
        .engine
        .keep_nightly_run(&nightly_run(run(1)))
        .await
        .unwrap();
    let unit = store.prepare(run(1)).await;
    store
        .engine
        .commit_unit(&unit, &[(segment, Some(NoSummary::WentOn))])
        .await
        .unwrap();
    // A Home whose scope is gone has no name; the root, scope 1, reads as the engine writes it.
    for home in [999, 1] {
        store
            .engine
            .fail_unit(home, run(1), "storage")
            .await
            .unwrap();
    }
    let last = read_last_nightly(&store.db).unwrap().unwrap();
    let laptop = SegmentName {
        machine: "laptop".into(),
        session_id: SESSION.into(),
        number: 1,
    };
    assert_eq!(last.units.len(), 3);
    assert_eq!(
        last.names,
        RunNames {
            homes: BTreeMap::from([(1, "/".to_owned()), (home, P.to_owned())]),
            segments: BTreeMap::from([(segment, laptop)]),
        }
    );
}

/// #1365: every kept run is listed, the last one also before its first unit; an older run is read
/// without its own record; a proposal is read with the memories it names, an erased one named
/// and not found.
#[tokio::test]
async fn the_kept_runs_and_a_proposal_are_read_without_an_engine() {
    use memory_engine::types::nightly::{FoundMemory, ProposalMemory, RunLine};

    let store = Store::new().await;
    assert_eq!(read_nightly_runs(&store.db).unwrap(), []);
    let first = store.add("the port is 8080", E2, remembered()).await;
    let again = store.add("The  port is\n8080", E2, captured()).await;
    let record = store.unit(run(1)).await;
    assert_eq!(record.held, [held(again, first)]);
    // The last run has started and kept no unit yet.
    store
        .engine
        .keep_nightly_run(&nightly_run(run(2)))
        .await
        .unwrap();

    let line = |run: &str, units, held| RunLine {
        run: run.to_owned(),
        units,
        failed: 0,
        held,
        observed: 0,
        decided: Vec::new(),
    };
    let (older, last) = ("2026-12-26T01:15:00.000000Z", "2026-12-26T02:15:00.000000Z");
    assert_eq!(
        read_nightly_runs(&store.db).unwrap(),
        [line(last, 0, 0), line(older, 1, 1)]
    );

    let kept = read_nightly_run(&store.db, older).unwrap().unwrap();
    assert_eq!((kept.run.as_str(), kept.last.as_ref()), (older, None));
    assert_eq!(kept.units.len(), 1);
    assert_eq!(kept.names.homes.values().collect::<Vec<_>>(), [P]);
    let started = read_nightly_run(&store.db, last).unwrap().unwrap();
    assert_eq!(started.last, Some(nightly_run(run(2))));
    assert_eq!(started.units.len(), 0);
    assert_eq!(
        read_nightly_run(&store.db, "2026-12-26T03:15:00.000000Z").unwrap(),
        None
    );

    let unit = kept.units[0].id.unwrap();
    let found = |content: &str, kind: &str| {
        Some(FoundMemory {
            content: content.to_owned(),
            kind: kind.to_owned(),
            home: P.to_owned(),
            active: true,
        })
    };
    let proposal = read_nightly_proposal(&store.db, unit, 0).unwrap().unwrap();
    assert_eq!((proposal.unit, proposal.position), (unit, 0));
    assert_eq!(proposal.held, held(again, first));
    // The copy to retire, then the one it is retired for.
    assert_eq!(
        proposal.memories,
        [
            ProposalMemory {
                id: again,
                found: found("The  port is\n8080", "final message"),
            },
            ProposalMemory {
                id: first,
                found: found("the port is 8080", "remembered"),
            },
        ]
    );
    assert_eq!(read_nightly_proposal(&store.db, unit, 1).unwrap(), None);
    assert_eq!(read_nightly_proposal(&store.db, unit + 9, 0).unwrap(), None);

    // An expired memory is still found, and no longer active; an erased one is only named.
    Connection::open(&store.db)
        .unwrap()
        .execute(
            "UPDATE facts SET t_expired = '2026-12-27T00:00:00Z' WHERE id = ?1",
            [first],
        )
        .unwrap();
    store
        .engine
        .erase(&memory_engine::types::EraseTarget::Fact(again))
        .await
        .unwrap();
    let proposal = read_nightly_proposal(&store.db, unit, 0).unwrap().unwrap();
    assert_eq!(proposal.memories[0].found, None);
    assert!(!proposal.memories[1].found.as_ref().unwrap().active);
}

/// #1365: a held promotion is read with its one memory.
#[tokio::test]
async fn a_promotion_is_read_with_its_one_memory() {
    let store = Store::new().await;
    corpus(&store).await;
    let record = store.unit(run(1)).await;
    let CycleDelta::Promote { fact_id, .. } = record.held[0].delta else {
        panic!("{:?}", record.held);
    };
    let kept = read_nightly_run(&store.db, "2026-12-26T01:15:00.000000Z")
        .unwrap()
        .unwrap();
    let unit = kept.units[0].id.unwrap();
    let proposal = read_nightly_proposal(&store.db, unit, 0).unwrap().unwrap();
    assert_eq!(proposal.held, record.held[0]);
    let [memory] = &proposal.memories[..] else {
        panic!("{:?}", proposal.memories);
    };
    assert_eq!(memory.id, fact_id);
    assert!(memory.found.as_ref().unwrap().active);
}

// ── How-to notes (#1366) ─────────────────────────────────────────────────────

/// `opts`, with an imported how-to tag among its concepts.
fn how_to(opts: AddFactOptions) -> AddFactOptions {
    let mut metadata = opts.metadata.unwrap_or_else(|| json!({}));
    metadata["concepts"] = json!(["what-changed", "gotcha"]);
    AddFactOptions {
        metadata: Some(metadata),
        ..opts
    }
}

/// The promotions a record holds: the memory and the ground.
fn promotions(record: &UnitRecord) -> Vec<(i64, &str)> {
    record
        .held
        .iter()
        .filter_map(|held| match held.delta {
            CycleDelta::Promote { fact_id, .. } => Some((fact_id, held.ground.as_str())),
            _ => None,
        })
        .collect()
}

/// #1429: a how-to tag alone proposes nothing. The note is proposed when it leads a group of
/// similar memories, on the group's ground.
#[tokio::test]
async fn a_how_to_note_is_held_only_when_it_leads_a_group() {
    let store = Store::new().await;
    let alone = how_to(captured());
    store.add("flush before the fork", E2, alone).await;
    let dry = store.prepare(run(1)).await;
    assert_eq!(dry.record().held, []);
    let record = store.engine.commit_unit(&dry, &[]).await.unwrap().record;
    assert_eq!((record.held, record.read.len()), (Vec::new(), 1));

    let note = store.add("squash the merge", E3, how_to(captured())).await;
    store.add("one commit a merge", E3, captured()).await;
    store.add("merge by squash", E3, captured()).await;
    let record = store.unit(run(2)).await;
    assert_eq!(
        promotions(&record),
        [(note, "the most important of 3 similar memories")]
    );
}

/// The tag changes nothing for the retirement rule: a memory the user wrote is never the copy
/// retired.
#[tokio::test]
async fn a_tagged_user_memory_is_not_treated_otherwise() {
    let store = Store::new().await;
    let copy = store.add("flush before the fork", E2, captured()).await;
    let theirs = store
        .add("flush before the fork", E2, how_to(remembered()))
        .await;

    let record = store.unit(run(1)).await;
    assert_eq!(record.held, [held(copy, theirs)]);
    assert_eq!(record.refused, []);
}

// ── The owner's decisions (#1396) ────────────────────────────────────────────

impl Store {
    /// Run a statement behind the engine's back: what another writer did since the report.
    fn sql(&self, statement: &str) {
        Connection::open(&self.db)
            .unwrap()
            .execute_batch(statement)
            .unwrap();
    }

    /// What a decision may change, row by row: nothing here moves on a refusal.
    fn state(&self) -> Vec<Vec<Vec<Value>>> {
        [
            "SELECT id, t_expired, t_invalid, is_pinned, scope_id FROM facts ORDER BY id",
            "SELECT id, source_fact_id, target_fact_id, t_expired FROM edges ORDER BY id",
            "SELECT * FROM nightly_decisions ORDER BY unit, position",
            "SELECT COUNT(*) FROM events",
        ]
        .map(|sql| self.rows(sql))
        .to_vec()
    }

    /// Two captured copies of one text, and the kept unit that holds "retire `copy` for
    /// `first`" at position 0. Returns `(unit, copy, first)`.
    async fn held_retirement(&self) -> (i64, i64, i64) {
        let first = self.add("the port is 8080", E2, captured()).await;
        let copy = self.add("The  port is\n8080", E2, captured()).await;
        let unit = self.prepare(run(1)).await;
        let kept = self.engine.commit_unit(&unit, &[]).await.unwrap();
        assert_eq!(kept.record.held, [held(copy, first)]);
        (kept.id.unwrap(), copy, first)
    }

    async fn decide(
        &self,
        unit: i64,
        position: usize,
        act: ProposalAct,
    ) -> Result<Decision, MemoryError> {
        self.engine.decide_proposal(unit, position, act).await
    }

    fn expired(&self, id: i64) -> bool {
        self.rows(&format!("SELECT t_expired FROM facts WHERE id = {id}"))[0][0] != Value::Null
    }
}

/// The refusal a decision ended with.
fn refusal(result: Result<Decision, MemoryError>) -> ProposalRefusal {
    match result {
        Err(MemoryError::Cycle(CycleError::Proposal(refusal))) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

#[tokio::test]
async fn an_applied_retirement_expires_the_copy_with_its_edge() {
    let store = Store::new().await;
    let (unit, copy, first) = store.held_retirement().await;
    let facts = store.rows("SELECT COUNT(*) FROM facts");

    let decision = store.decide(unit, 0, ProposalAct::Apply).await.unwrap();

    assert_eq!(
        (decision.change, decision.fact_id, decision.decision),
        (ProposalChange::Retire, copy, Verdict::Applied)
    );
    assert_eq!((decision.state(), decision.reverted_at), ("applied", None));
    assert_eq!(decision.trace["ground"], "identical text");
    assert!(store.expired(copy) && !store.expired(first));
    // Expired in transaction time: its validity is not ended, and no row is gone.
    let copy_row = store.rows(&format!("SELECT t_invalid FROM facts WHERE id = {copy}"));
    assert_eq!(copy_row[0][0], Value::Null);
    assert_eq!(store.rows("SELECT COUNT(*) FROM facts"), facts);
    let edge = store
        .rows("SELECT id, source_fact_id, target_fact_id, relation_type, t_expired FROM edges");
    assert_eq!(
        edge,
        [vec![
            Value::Integer(decision.made.unwrap()),
            Value::Integer(first),
            Value::Integer(copy),
            Value::Text("supersedes".into()),
            Value::Null,
        ]]
    );
    // The effect and its record are one: the kept row says what was made, and when.
    let kept = store.rows("SELECT decision, made, decided_at, reverted_at FROM nightly_decisions");
    assert_eq!(kept[0][0], Value::Text("applied".into()));
    assert_eq!(kept[0][1], Value::Integer(decision.made.unwrap()));
    let expired_at = store.rows(&format!("SELECT t_expired FROM facts WHERE id = {copy}"));
    assert_eq!(kept[0][2], expired_at[0][0]);

    // Decided once: every further act but a revert is refused, and writes nothing.
    let after = store.state();
    for act in [ProposalAct::Apply, ProposalAct::Reject] {
        let again = refusal(store.decide(unit, 0, act).await);
        assert_eq!(again, ProposalRefusal::Decided("applied"));
    }
    assert_eq!(store.state(), after);
}

#[tokio::test]
async fn apply_refuses_what_changed_and_writes_nothing() {
    // What another writer did to the copy (2) or the memory kept (1) since the report.
    let changes = [
        (
            "UPDATE facts SET t_expired = '2026-12-27T00:00:00Z' WHERE id = 2",
            2,
        ),
        (
            "UPDATE facts SET t_expired = '2026-12-27T00:00:00Z' WHERE id = 1",
            1,
        ),
        (
            "UPDATE facts SET t_invalid = '2026-12-27T00:00:00Z' WHERE id = 1",
            1,
        ),
        (
            "UPDATE facts SET scope_id = (SELECT MIN(id) FROM scopes WHERE id > 1) WHERE id = 2",
            2,
        ),
        ("UPDATE facts SET is_pinned = 1 WHERE id = 2", 2),
        ("UPDATE facts SET metadata = '{}' WHERE id = 2", 2),
        (
            "UPDATE facts SET content = 'the port is 9090' WHERE id = 1",
            2,
        ),
        ("DELETE FROM facts WHERE id = 1", 1),
    ];
    for (change, named) in changes {
        let store = Store::new().await;
        let (unit, copy, first) = store.held_retirement().await;
        assert_eq!((first, copy), (1, 2), "the statements name the rows");
        store.sql(change);
        let before = store.state();
        let refused = refusal(store.decide(unit, 0, ProposalAct::Apply).await);
        assert_eq!(refused, ProposalRefusal::Changed(named), "{change}");
        assert_eq!(store.state(), before, "{change}");
        // To refuse it, the owner needs nothing of it to stand.
        let rejected = store.decide(unit, 0, ProposalAct::Reject).await;
        assert_eq!(rejected.unwrap().state(), "rejected", "{change}");
    }

    // An address that is none: not a unit, not a position of it.
    let store = Store::new().await;
    let (unit, ..) = store.held_retirement().await;
    let before = store.state();
    for (unit, position) in [(unit + 1, 0), (unit, 1)] {
        for act in [ProposalAct::Apply, ProposalAct::Reject, ProposalAct::Revert] {
            let missing = store.decide(unit, position, act).await;
            assert!(
                matches!(missing, Err(MemoryError::NotFound(_))),
                "{missing:?}"
            );
        }
    }
    assert_eq!(store.state(), before);
}

#[tokio::test]
async fn reject_records_and_changes_nothing_else() {
    let store = Store::new().await;
    let (unit, copy, _) = store.held_retirement().await;
    let before = store.state();

    let decision = store.decide(unit, 0, ProposalAct::Reject).await.unwrap();

    assert_eq!(
        (decision.decision, decision.made),
        (Verdict::Rejected, None)
    );
    assert_eq!((decision.state(), decision.fact_id), ("rejected", copy));
    let mut after = store.state();
    assert_eq!(after[2].len(), 1, "the decision's row");
    after[2].clear();
    assert_eq!(after, {
        let mut before = before;
        before[2].clear();
        before
    });

    let kept = store.state();
    for act in [ProposalAct::Apply, ProposalAct::Reject] {
        let again = refusal(store.decide(unit, 0, act).await);
        assert_eq!(again, ProposalRefusal::Decided("rejected"));
    }
    let revert = refusal(store.decide(unit, 0, ProposalAct::Revert).await);
    assert_eq!(revert, ProposalRefusal::NotApplied("rejected"));
    assert_eq!(store.state(), kept);
}

impl Store {
    /// A captured note, two similar ones, and the kept unit that holds its promotion at
    /// position 0. Returns `(unit, note)`.
    async fn held_promotion(&self) -> (i64, i64) {
        let note = self.add("how to rebase: fetch first", E1, captured()).await;
        for similar in ["fetch, then rebase", "rebase after a fetch"] {
            self.add(similar, E1, captured()).await;
        }
        let unit = self.prepare(run(1)).await;
        let kept = self.engine.commit_unit(&unit, &[]).await.unwrap();
        assert_eq!(promotions(&kept.record).len(), 1);
        (kept.id.unwrap(), note)
    }
}

/// ADR-0022 §7 as amended (the owner, 2026-12-30): their `apply` is the gate of a promotion.
#[tokio::test]
async fn an_applied_promotion_pins_one_copy_with_its_lineage() {
    let store = Store::new().await;
    let (unit, note) = store.held_promotion().await;

    let decision = store.decide(unit, 0, ProposalAct::Apply).await.unwrap();

    assert_eq!(
        (decision.change, decision.fact_id, decision.state()),
        (ProposalChange::Promote, note, "applied")
    );
    let copy = decision.made.unwrap();
    assert_ne!(copy, note);
    // One pinned copy at the note's Home, with its text, the provenance and the lineage; the
    // note itself is untouched.
    let rows = store.rows(&format!(
        "SELECT f.is_pinned, f.t_expired IS NULL, f.scope_id = n.scope_id, f.content = n.content,
                json_extract(f.metadata, '$.promotion_provenance.method_version')
           FROM facts f, facts n WHERE f.id = {copy} AND n.id = {note}"
    ));
    assert_eq!(
        rows,
        [vec![
            Value::Integer(1),
            Value::Integer(1),
            Value::Integer(1),
            Value::Integer(1),
            Value::Text("dbscan-v1".into()),
        ]]
    );
    let lineage = store.rows(&format!(
        "SELECT COUNT(*) FROM lineage WHERE wisdom_fact_id = {copy}"
    ));
    assert_eq!(lineage, [vec![Value::Integer(1)]]);
    let source = store.rows(&format!(
        "SELECT is_pinned, t_expired IS NULL FROM facts WHERE id = {note}"
    ));
    assert_eq!(source, [vec![Value::Integer(0), Value::Integer(1)]]);
    assert!(
        decision.trace["checks"]
            .as_array()
            .is_some_and(|c| !c.is_empty())
    );

    // Once: a second apply is refused and pins nothing more.
    let after = store.state();
    let again = refusal(store.decide(unit, 0, ProposalAct::Apply).await);
    assert_eq!(again, ProposalRefusal::Decided("applied"));
    assert_eq!(store.state(), after);
    // And no later unit proposes the copy in its turn.
    let next = store.unit(run(2)).await;
    assert!(next.held.is_empty(), "{:?}", next.held);
}

#[tokio::test]
async fn a_reverted_promotion_expires_its_copy_and_leaves_the_source() {
    let store = Store::new().await;
    let (unit, note) = store.held_promotion().await;
    let copy = store
        .decide(unit, 0, ProposalAct::Apply)
        .await
        .unwrap()
        .made
        .unwrap();

    let reverted = store.decide(unit, 0, ProposalAct::Revert).await.unwrap();

    assert_eq!(reverted.state(), "reverted");
    assert!(store.expired(copy) && !store.expired(note));
    let kept = store.rows(&format!(
        "SELECT COUNT(*) FROM lineage WHERE wisdom_fact_id = {copy}"
    ));
    assert_eq!(kept, [vec![Value::Integer(1)]], "its row and lineage stay");
    let again = refusal(store.decide(unit, 0, ProposalAct::Apply).await);
    assert_eq!(again, ProposalRefusal::Decided("reverted"));
}

#[tokio::test]
async fn a_promotion_refuses_what_changed_and_writes_nothing() {
    // What happened to the note (1) since the report.
    let changes = [
        "UPDATE facts SET t_expired = '2026-12-27T00:00:00Z' WHERE id = 1",
        "UPDATE facts SET t_invalid = '2026-12-27T00:00:00Z' WHERE id = 1",
        "UPDATE facts SET scope_id = (SELECT MIN(id) FROM scopes WHERE id > 1) WHERE id = 1",
        "UPDATE facts SET is_pinned = 1 WHERE id = 1",
        "INSERT INTO fact_tombstones (content_hash, forgotten_at)
         SELECT content_hash, '2026-12-27T00:00:00Z' FROM facts WHERE id = 1",
        "DELETE FROM facts WHERE id = 1",
    ];
    for change in changes {
        let store = Store::new().await;
        let (unit, note) = store.held_promotion().await;
        assert_eq!(note, 1, "the statements name the row");
        store.sql(change);
        let before = store.state();
        let refused = refusal(store.decide(unit, 0, ProposalAct::Apply).await);
        assert_eq!(refused, ProposalRefusal::Changed(note), "{change}");
        assert_eq!(store.state(), before, "{change}");
    }

    // After an apply: the copy unpinned or expired, or its source gone, and no revert.
    let later = [
        (
            "UPDATE facts SET is_pinned = 0 WHERE id = 4",
            ProposalRefusal::AppliedChanged("memory", 4),
        ),
        (
            "UPDATE facts SET t_expired = '2027-01-01T00:00:00Z' WHERE id = 4",
            ProposalRefusal::AppliedChanged("memory", 4),
        ),
        (
            "UPDATE facts SET t_expired = '2027-01-01T00:00:00Z' WHERE id = 1",
            ProposalRefusal::Changed(1),
        ),
    ];
    for (change, expected) in later {
        let store = Store::new().await;
        let (unit, _) = store.held_promotion().await;
        let applied = store.decide(unit, 0, ProposalAct::Apply).await.unwrap();
        assert_eq!(applied.made, Some(4), "the statements name the rows");
        store.sql(change);
        let before = store.state();
        let refused = refusal(store.decide(unit, 0, ProposalAct::Revert).await);
        assert_eq!(refused, expected, "{change}");
        assert_eq!(store.state(), before, "{change}");
    }
}

/// A promotion copies its source's text: what today's redaction would change is refused,
/// with nothing rewritten on the way.
#[tokio::test]
async fn a_promotion_whose_text_redaction_now_changes_is_refused() {
    let store = Store::new().await;
    let (unit, note) = store.held_promotion().await;
    // The denylist grew after the capture: the same store, opened with it.
    let Store {
        _dir: dir,
        db,
        engine,
    } = store;
    drop(engine);
    let engine = MemoryEngine::builder(DIM)
        .path(&db)
        .denylist(vec!["rebase".into()])
        .build()
        .unwrap();
    let store = Store {
        _dir: dir,
        db,
        engine,
    };
    let before = store.state();

    let refused = refusal(store.decide(unit, 0, ProposalAct::Apply).await);

    assert_eq!(refused, ProposalRefusal::NotClean(note));
    assert_eq!(store.state(), before);
    // Rejecting it needs no clean text.
    let rejected = store.decide(unit, 0, ProposalAct::Reject).await.unwrap();
    assert_eq!(
        (rejected.change, rejected.fact_id),
        (ProposalChange::Promote, note)
    );
}

#[tokio::test]
async fn a_reverted_retirement_is_active_again_and_its_edge_expired() {
    let store = Store::new().await;
    let (unit, copy, first) = store.held_retirement().await;
    let held_state = store.state();
    // Held, then rejected elsewhere: only an applied proposal is reverted.
    let not_applied = refusal(store.decide(unit, 0, ProposalAct::Revert).await);
    assert_eq!(not_applied, ProposalRefusal::NotApplied("held"));
    assert_eq!(store.state(), held_state);

    let applied = store.decide(unit, 0, ProposalAct::Apply).await.unwrap();
    let reverted = store.decide(unit, 0, ProposalAct::Revert).await.unwrap();

    assert_eq!(reverted.state(), "reverted");
    assert_eq!(
        (reverted.made, reverted.decided_at),
        (applied.made, applied.decided_at)
    );
    assert!(reverted.reverted_at.is_some());
    assert!(!store.expired(copy) && !store.expired(first));
    let edges = store.rows("SELECT COUNT(*), COUNT(t_expired) FROM edges");
    assert_eq!(
        edges,
        [vec![Value::Integer(1), Value::Integer(1)]],
        "kept, and expired"
    );
    // The same after a reopen: the store, not a mirror, holds it.
    drop(store.engine);
    let engine = MemoryEngine::builder(DIM).path(&store.db).build().unwrap();
    let active: bool = Connection::open(&store.db)
        .unwrap()
        .query_row(
            "SELECT t_expired IS NULL FROM facts WHERE id = ?1",
            [copy],
            |r| r.get(0),
        )
        .unwrap();
    assert!(active);

    // A reverted proposal is closed.
    for (act, state) in [
        (ProposalAct::Revert, ProposalRefusal::NotApplied("reverted")),
        (ProposalAct::Apply, ProposalRefusal::Decided("reverted")),
        (ProposalAct::Reject, ProposalRefusal::Decided("reverted")),
    ] {
        let again = engine.decide_proposal(unit, 0, act).await;
        assert_eq!(refusal(again), state);
    }
}

/// A revert undoes its own decision, whatever else is applied: beside it in its unit, or at the
/// same position of another.
#[tokio::test]
async fn a_revert_leaves_the_other_applied_decisions() {
    let store = Store::new().await;
    let mut applied = Vec::new();
    for (hour, pairs) in [(1, vec![E2, E4]), (2, vec![E3])] {
        for vector in &pairs {
            for _ in 0..2 {
                let text = format!("a memory along {vector:?}");
                store.add(&text, *vector, captured()).await;
            }
        }
        let unit = store.prepare(run(hour)).await;
        let unit = store.engine.commit_unit(&unit, &[]).await.unwrap();
        assert_eq!(unit.record.held.len(), pairs.len(), "{:?}", unit.record);
        for position in 0..pairs.len() {
            let decision = store.decide(unit.id.unwrap(), position, ProposalAct::Apply);
            applied.push(decision.await.unwrap());
        }
    }

    for n in 0..applied.len() {
        let Decision { unit, position, .. } = applied[n];
        let reverted = store.decide(unit, position, ProposalAct::Revert).await;
        assert_eq!(reverted.unwrap().state(), "reverted");
        for (m, decision) in applied.iter().enumerate() {
            let stands = m > n;
            let (unit, position) = (decision.unit, decision.position);
            let kept = store.rows(&format!(
                "SELECT reverted_at IS NULL FROM nightly_decisions
                  WHERE unit = {unit} AND position = {position}"
            ));
            assert_eq!(
                kept,
                [vec![Value::Integer(stands.into())]],
                "{unit}/{position}"
            );
            assert_eq!(store.expired(decision.fact_id), stands, "{unit}/{position}");
        }
    }
}

/// What a consolidation asks for its summaries, which these tests never reach.
struct NoSummaries;
impl SummaryGenerator for NoSummaries {
    fn summarize(&self, _: &[SummarizableContent<'_>]) -> Result<String, MemoryError> {
        unreachable!("no cluster is that large")
    }
}
impl EmbeddingProvider for NoSummaries {
    fn embed(&self, _: &str) -> Result<Vec<f32>, MemoryError> {
        unreachable!("no summary to embed")
    }
    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", DIM)
    }
}

/// A retired memory that comes back lies below what the last consolidation compared: the next one
/// compares it again (#1080).
#[tokio::test]
async fn a_reverted_retirement_is_compared_again() {
    let store = Store::new().await;
    let consolidated = async || {
        let config = ConsolidationConfig::builder().min_cluster_size(100).build();
        let (generator, embedder) = (Arc::new(NoSummaries), Arc::new(NoSummaries));
        let stats = store.engine.consolidate(generator, embedder, &config).await;
        stats.unwrap().duplicates_removed
    };
    // Below and above the pair, so that what was compared neither begins nor ends with it.
    store.add("never force push", E3, captured()).await;
    let (unit, copy, first) = store.held_retirement().await;
    store.add("use ninja", E4, captured()).await;
    store.decide(unit, 0, ProposalAct::Apply).await.unwrap();
    assert_eq!(consolidated().await, 0, "the copy is retired");

    store.decide(unit, 0, ProposalAct::Revert).await.unwrap();
    assert_eq!(consolidated().await, 1);
    assert_ne!(store.expired(copy), store.expired(first));
    assert_eq!(consolidated().await, 0);
}

#[tokio::test]
async fn revert_refuses_what_changed_since_and_writes_nothing() {
    // After the apply: what happened to the retired copy (2), the kept memory (1) or the edge.
    let changes = [
        (
            "UPDATE facts SET t_expired = '2027-01-01T00:00:00Z' WHERE id = 2",
            "memory",
            2,
        ),
        (
            "UPDATE facts SET scope_id = (SELECT MIN(id) FROM scopes WHERE id > 1) WHERE id = 2",
            "memory",
            2,
        ),
        (
            "DELETE FROM edges; DELETE FROM facts WHERE id = 2",
            "memory",
            2,
        ),
        (
            "UPDATE edges SET t_expired = '2027-01-01T00:00:00Z'",
            "edge",
            0,
        ),
        (
            "UPDATE facts SET t_expired = '2027-01-01T00:00:00Z' WHERE id = 1",
            "memory",
            1,
        ),
        (
            "UPDATE facts SET scope_id = (SELECT MIN(id) FROM scopes WHERE id > 1) WHERE id = 1",
            "memory",
            1,
        ),
        // A forget of the kept memory since then: its copy, whose case differs, stays out.
        (
            "INSERT INTO fact_tombstones (content_hash, forgotten_at)
          SELECT content_hash, '2027-01-01T00:00:00Z' FROM facts WHERE id = 1",
            "memory",
            2,
        ),
    ];
    for (change, what, named) in changes {
        let store = Store::new().await;
        let (unit, copy, first) = store.held_retirement().await;
        assert_eq!((first, copy), (1, 2), "the statements name the rows");
        let applied = store.decide(unit, 0, ProposalAct::Apply).await.unwrap();
        store.sql(change);
        let before = store.state();
        let refused = refusal(store.decide(unit, 0, ProposalAct::Revert).await);
        let named = if what == "edge" {
            applied.made.unwrap()
        } else {
            named
        };
        assert_eq!(
            refused,
            ProposalRefusal::AppliedChanged(what, named),
            "{change}"
        );
        assert_eq!(store.state(), before, "{change}");
    }
}

/// A promotion looks for a pinned memory with its text, active and in its own Home: no other
/// pinned memory stands in its way.
#[tokio::test]
async fn a_promotion_is_refused_for_a_pinned_copy_in_its_home_alone() {
    let pinned = || AddFactOptions {
        pinned: Some(true),
        ..remembered()
    };
    let text = "how to rebase: fetch first";
    let store = Store::new().await;
    let (unit, note) = store.held_promotion().await;
    store.add_at(USER, text, E1, pinned()).await;
    store.add("another pinned text", E2, pinned()).await;
    let gone = store.add(text, E1, pinned()).await;
    let twin = store.add(text, E1, pinned()).await;
    let expire = |id| format!("UPDATE facts SET t_expired = t_created WHERE id = {id}");
    store.sql(&expire(gone));

    let before = store.state();
    let refused = refusal(store.decide(unit, 0, ProposalAct::Apply).await);
    assert_eq!(refused, ProposalRefusal::Changed(note));
    assert_eq!(store.state(), before);

    store.sql(&expire(twin));
    let decision = store.decide(unit, 0, ProposalAct::Apply).await.unwrap();
    assert_eq!(decision.state(), "applied");
}

/// Two asks at once decide once: one is done, the other is refused, and one copy is pinned.
#[tokio::test]
async fn two_applies_at_once_pin_one_copy() {
    let store = Store::new().await;
    let (unit, _note) = store.held_promotion().await;

    let (one, other) = tokio::join!(
        store.decide(unit, 0, ProposalAct::Apply),
        store.decide(unit, 0, ProposalAct::Apply)
    );

    let (done, late) = if one.is_ok() {
        (one, other)
    } else {
        (other, one)
    };
    assert_eq!(done.unwrap().state(), "applied");
    assert_eq!(refusal(late), ProposalRefusal::Decided("applied"));
    let pinned = store.rows("SELECT COUNT(*) FROM facts WHERE is_pinned = 1");
    assert_eq!(pinned, [vec![Value::Integer(1)]]);
}

/// No effect without its record: when the decision cannot be kept, what it changed is undone.
#[tokio::test]
async fn a_decision_that_cannot_be_kept_undoes_its_effect() {
    for promotion in [false, true] {
        let store = Store::new().await;
        let unit = if promotion {
            store.held_promotion().await.0
        } else {
            store.held_retirement().await.0
        };
        let before = store.state();
        store.sql(
            "CREATE TRIGGER no_decision BEFORE INSERT ON nightly_decisions
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        );

        let failed = store.decide(unit, 0, ProposalAct::Apply).await;

        assert!(matches!(failed, Err(MemoryError::Storage(_))), "{failed:?}");
        assert_eq!(store.state(), before, "promotion: {promotion}");
        let edges = store.rows("SELECT COUNT(*) FROM edges");
        assert_eq!(edges, [vec![Value::Integer(0)]]);
    }
}

/// The graph and the vector index say what the store says after an apply and after its revert,
/// as a reopened store does.
#[tokio::test]
async fn the_graph_and_the_index_follow_an_apply_and_its_revert() {
    use memory_engine::MemoryQuery;

    async fn found(engine: &MemoryEngine) -> Vec<i64> {
        let query = MemoryQuery::new().embedding(E2.to_vec());
        let response = engine.execute_query(&query).await.unwrap();
        let mut ids: Vec<i64> = response.results.iter().map(|r| r.fact.id).collect();
        ids.sort_unstable();
        ids
    }
    let store = Store::new().await;
    let (unit, copy, first) = store.held_retirement().await;
    assert_eq!(found(&store.engine).await, [first, copy]);

    store.decide(unit, 0, ProposalAct::Apply).await.unwrap();
    assert_eq!(store.engine.graph_degree(copy), 1);
    assert_eq!(found(&store.engine).await, [first]);

    store.decide(unit, 0, ProposalAct::Revert).await.unwrap();
    assert_eq!(store.engine.graph_degree(copy), 0);
    let live = store.engine.graph_stats();
    assert!(!store.engine.graph_has_node(copy) && !store.engine.graph_has_node(first));
    assert_eq!(found(&store.engine).await, [first, copy], "found again");

    drop(store.engine);
    let reopened = MemoryEngine::builder(DIM).path(&store.db).build().unwrap();
    assert_eq!(reopened.graph_stats(), live);
    assert_eq!(found(&reopened).await, [first, copy]);
}

/// A pinned copy whose validity ended since the apply no longer stands as written.
#[tokio::test]
async fn a_promotion_whose_copy_no_longer_stands_is_not_reverted() {
    let store = Store::new().await;
    let (unit, _note) = store.held_promotion().await;
    let applied = store.decide(unit, 0, ProposalAct::Apply).await.unwrap();
    let copy = applied.made.unwrap();
    store.sql(&format!(
        "UPDATE facts SET t_invalid = '2000-01-01T00:00:00Z' WHERE id = {copy}"
    ));
    let before = store.state();

    let refused = refusal(store.decide(unit, 0, ProposalAct::Revert).await);

    assert_eq!(refused, ProposalRefusal::AppliedChanged("memory", copy));
    assert_eq!(store.state(), before);
}

/// The way back keeps the decisions (schema 24 to 19, then up again): a memory erased meanwhile
/// makes its decision history, and a revert of it is refused.
#[tokio::test]
async fn a_decision_kept_through_the_way_back_is_not_reverted_once_its_memory_is_erased() {
    let store = Store::new().await;
    let (unit, copy, _first) = store.held_retirement().await;
    store.decide(unit, 0, ProposalAct::Apply).await.unwrap();
    let Store {
        _dir: dir,
        db,
        engine,
    } = store;
    drop(engine);
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(include_str!(
        "../crates/me-backend-sqlite/src/store/schema/downgrade_v25_to_v19.sql"
    ))
    .unwrap();
    let version: String = conn
        .query_row(
            "SELECT value FROM config WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, "19");
    conn.execute_batch(&format!(
        "DELETE FROM edges; DELETE FROM facts WHERE id = {copy}"
    ))
    .unwrap();
    drop(conn);

    let engine = MemoryEngine::builder(DIM).path(&db).build().unwrap();
    let refused = refusal(engine.decide_proposal(unit, 0, ProposalAct::Revert).await);

    assert_eq!(refused, ProposalRefusal::AppliedChanged("memory", copy));
    let kept: (String, Option<String>) = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT decision, reverted_at FROM nightly_decisions",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(kept, ("applied".to_owned(), None));
    drop(dir);
}

#[tokio::test]
async fn a_decided_proposal_is_not_held_again() {
    let store = Store::new().await;
    let (unit, copy, first) = store.held_retirement().await;
    store.decide(unit, 0, ProposalAct::Reject).await.unwrap();
    // The user writes the same text: the unit would propose every captured copy again.
    let own = store.add("the port is 8080", E2, remembered()).await;

    // A dry run says it as a kept unit does.
    let dry = store.prepare(run(2)).await;
    assert_eq!(dry.record().held, [held(first, own)]);
    let again = ReportedDelta {
        ground: "the owner has already decided this change".into(),
        ..held(copy, own)
    };
    assert_eq!(dry.record().refused, std::slice::from_ref(&again));
    let kept = store.engine.commit_unit(&dry, &[]).await.unwrap();
    assert_eq!(kept.record.refused, [again]);

    // The undecided one is applied, then reverted: closed, and not held again either.
    let second = kept.id.unwrap();
    store.decide(second, 0, ProposalAct::Apply).await.unwrap();
    store.decide(second, 0, ProposalAct::Revert).await.unwrap();
    let third = store.add("the port  is 8080", E2, remembered()).await;
    let record = store.unit(run(3)).await;
    assert_eq!(record.held, []);
    assert_ne!(record.refused, []);
    for refused in &record.refused {
        let CycleDelta::Supersede { old_id, .. } = refused.delta else {
            panic!("{refused:?}");
        };
        assert!([first, copy].contains(&old_id), "{refused:?}");
        assert_eq!(refused.ground, "the owner has already decided this change");
    }
    let _ = third;
}

/// What is not embedded is copied too: a memory whose metadata today's redaction would
/// change is refused as one whose text would.
#[tokio::test]
async fn a_promotion_whose_metadata_redaction_now_changes_is_refused() {
    let store = Store::new().await;
    let mut opts = captured();
    opts.metadata.as_mut().unwrap()["tool"] = json!("kestrel");
    let note = store.add("how to merge: fetch first", E1, opts).await;
    for similar in ["fetch, then merge", "merge after a fetch"] {
        store.add(similar, E1, captured()).await;
    }
    let prepared = store.prepare(run(1)).await;
    let kept = store.engine.commit_unit(&prepared, &[]).await.unwrap();
    assert_eq!(promotions(&kept.record).len(), 1);
    let Store {
        _dir: dir,
        db,
        engine,
    } = store;
    drop(engine);
    let engine = MemoryEngine::builder(DIM)
        .path(&db)
        .denylist(vec!["kestrel".into()])
        .build()
        .unwrap();

    let refused = refusal(
        engine
            .decide_proposal(kept.id.unwrap(), 0, ProposalAct::Apply)
            .await,
    );

    assert_eq!(refused, ProposalRefusal::NotClean(note));
    drop(dir);
}

/// A unit prepared before a decision may hold the same change at another address: the decision
/// is checked again inside the apply's transaction.
#[tokio::test]
async fn a_change_rejected_at_one_address_is_not_applied_at_another() {
    for promotion in [false, true] {
        let store = Store::new().await;
        let (unit, named) = if promotion {
            store.held_promotion().await
        } else {
            let (unit, copy, _) = store.held_retirement().await;
            (unit, copy)
        };
        // A second kept unit with the same proposal: what a unit prepared before the decision
        // keeps.
        store.sql(&format!(
            "INSERT INTO nightly_units (run, home, report)
             SELECT '2026-12-26T02:15:00Z', home, report FROM nightly_units WHERE id = {unit}"
        ));
        let late = unit + 1;
        store.decide(unit, 0, ProposalAct::Reject).await.unwrap();
        let before = store.state();
        let refused = refusal(store.decide(late, 0, ProposalAct::Apply).await);
        assert_eq!(refused, ProposalRefusal::SameChange(named));
        assert_eq!(store.state(), before);
    }
}

/// The decision keeps an ID and nothing of the text, so an erasure ends it: the text captured
/// again is a new memory.
#[tokio::test]
async fn an_erased_memory_takes_its_refusal_with_it() {
    let store = Store::new().await;
    let (unit, copy, first) = store.held_retirement().await;
    store.decide(unit, 0, ProposalAct::Reject).await.unwrap();
    store.sql(&format!("DELETE FROM facts WHERE id = {copy}"));

    let again = store.add("The  port is\n8080", E2, captured()).await;
    let record = store.unit(run(2)).await;
    assert_eq!(record.held, [held(again, first)]);
    assert_eq!(record.refused, []);
}

/// A rejected promotion speaks for its text in its Home: a copy of that text is not held there
/// again. Another text there, the same text in another Home, and a text of which only a retirement
/// was rejected still are.
#[tokio::test]
async fn a_decided_promotion_counts_for_its_text_in_its_home_alone() {
    const OTHER: &str = "user:alice/project:other";
    let store = Store::new().await;
    store.engine.ensure_scope_path(OTHER).await.unwrap();
    // Three similar memories, of which the first is the most important: a unit proposes it.
    let group = async |home: &str, vector, texts: [&str; 3]| {
        let mut first = None;
        for (text, importance) in texts.into_iter().zip([0.9, 0.5, 0.5]) {
            let opts = AddFactOptions {
                base_importance: Some(importance),
                ..captured()
            };
            let id = store.add_at(home, text, vector, opts).await;
            first.get_or_insert(id);
        }
        first.unwrap()
    };
    let unit_of = async |home: &str, hour| {
        let class = store.class_of(home).await;
        let unit = store.engine.prepare_unit(class, run(hour)).await.unwrap();
        store.engine.commit_unit(&unit, &[]).await.unwrap()
    };
    let promoted = |deltas: &[ReportedDelta]| -> BTreeMap<i64, usize> {
        let at = deltas.iter().enumerate();
        at.filter_map(|(position, reported)| match reported.delta {
            CycleDelta::Promote { fact_id, .. } => Some((fact_id, position)),
            _ => None,
        })
        .collect()
    };

    let ninja = group(
        P,
        E1,
        ["use ninja", "ninja builds it", "we build with ninja"],
    )
    .await;
    let port = group(
        P,
        E3,
        ["the port is 8080", "it serves on 8080", "8080 is its port"],
    )
    .await;
    for _ in 0..2 {
        store.add("run the linter", E4, captured()).await;
    }
    let first = unit_of(P, 1).await;
    let (unit, at) = (first.id.unwrap(), promoted(&first.record.held));
    assert_eq!(at.keys().collect::<Vec<_>>(), [&ninja, &port]);
    let is_retirement = |held: &ReportedDelta| matches!(held.delta, CycleDelta::Supersede { .. });
    let copy = first.record.held.iter().position(is_retirement).unwrap();
    for position in [at[&ninja], copy] {
        store
            .decide(unit, position, ProposalAct::Reject)
            .await
            .unwrap();
    }

    let again = group(P, E1, ["use ninja", "ninja it is", "ninja, never make"]).await;
    let new = group(
        P,
        E2,
        ["squash the merge", "one commit a merge", "merge by squash"],
    )
    .await;
    let linter = group(P, E4, ["run the linter", "lint first", "the linter runs"]).await;
    let second = unit_of(P, 2).await.record;
    let held = promoted(&second.held);
    assert_eq!(held.keys().collect::<Vec<_>>(), [&new, &linter]);
    let refused = promoted(&second.refused);
    assert_eq!(refused.keys().collect::<Vec<_>>(), [&again]);
    let elsewhere = group(OTHER, E1, ["use ninja", "ninja it is", "ninja, never make"]).await;
    let other = promoted(&unit_of(OTHER, 3).await.record.held);
    assert_eq!(other.keys().collect::<Vec<_>>(), [&elsewhere]);

    let applied = store
        .decide(unit, at[&port], ProposalAct::Apply)
        .await
        .unwrap();
    assert_eq!((applied.fact_id, applied.state()), (port, "applied"));
}

// ── What waits, ten at a time (#1429) ────────────────────────────────────────

impl Store {
    /// A session start at `at` was shown `facts`.
    fn shown(&self, at: &str, facts: &[i64]) {
        let items: Vec<_> = facts.iter().map(|fact| json!({ "fact": fact })).collect();
        self.sql(&format!(
            "INSERT INTO recall_injections
                 (machine, event_id, session_id, start_key, read_at, duration_ms, settings,
                  candidates, items, block_bytes, status)
             VALUES ('laptop', '{at}', '{SESSION}', '{at}', '{at}', 1, '{{}}', '[]', '{}', 1, 'ok')",
            json!(items)
        ));
    }

    /// Five similar memories along each of `vectors`, the first of each the most important, in
    /// one kept unit. Returns the unit and the first ones.
    async fn groups(&self, hour: u8, vectors: &[([f32; DIM], f64)]) -> (i64, Vec<i64>) {
        let mut leads = Vec::new();
        for (vector, importance) in vectors {
            for n in 0..5 {
                let opts = AddFactOptions {
                    base_importance: Some(if n == 0 { *importance } else { 0.1 }),
                    ..captured()
                };
                let text = format!("text {n} of {vector:?}");
                let id = self.add(&text, *vector, opts).await;
                if n == 0 {
                    leads.push(id);
                }
            }
        }
        let unit = self.prepare(run(hour)).await;
        let unit = self.engine.commit_unit(&unit, &[]).await.unwrap();
        assert_eq!(promotions(&unit.record).len(), vectors.len());
        (unit.id.unwrap(), leads)
    }
}

/// Ten at a time from every kept run: what a session was shown last comes first, then the most
/// important. What is decided or no longer stands neither shows nor counts.
#[tokio::test]
async fn the_next_ten_proposals_come_in_order_and_the_rest_is_counted() {
    let store = Store::new().await;
    assert_eq!(read_nightly_next(&store.db).unwrap(), Waiting::default());
    let minus = |vector: [f32; DIM]| vector.map(|x| -x);
    let half = |signs: [f32; DIM]| signs.map(|x| x * 0.5);
    let old = [(E1, 0.3), (E2, 0.9), (E3, 0.5), (E4, 0.4), (minus(E1), 0.6)];
    let new = [
        (minus(E2), 0.7),
        (minus(E3), 0.8),
        (minus(E4), 0.35),
        (half([1.0, 1.0, 1.0, 1.0]), 0.55),
        (half([1.0, 1.0, -1.0, -1.0]), 0.45),
        (half([-1.0, 1.0, -1.0, 1.0]), 0.65),
        (half([1.0, -1.0, -1.0, 1.0]), 0.5),
    ];
    let (first, a) = store.groups(1, &old).await;
    let (second, b) = store.groups(2, &new).await;
    store.shown("2026-12-01T00:00:00Z", &[b[2], a[3]]);
    store.shown("2026-12-02T00:00:00Z", &[a[0], a[0] + 1]);
    store.shown("2026-11-01T00:00:00Z", &[b[2]]);

    let waiting = read_nightly_next(&store.db).unwrap();
    assert_eq!((waiting.promotions, waiting.copies.len()), (12, 0));
    let ids = |waiting: &Waiting| -> Vec<i64> {
        let lead = |next: &NextProposal| next.proposal.memories[0].id;
        waiting.next.iter().map(lead).collect()
    };
    // The two of one importance come by address.
    let order = [
        a[0], a[3], b[2], a[1], b[1], b[0], b[5], a[4], b[3], a[2], b[6], b[4],
    ];
    assert_eq!(ids(&waiting), order[..10]);
    let top = &waiting.next[0];
    assert_eq!(top.proposal.unit, first);
    let held = read_nightly_proposal(&store.db, first, top.proposal.position).unwrap();
    assert_eq!(held.as_ref(), Some(&top.proposal), "as `show` reads it");
    let shown: Vec<_> = waiting.next.iter().map(|next| next.shown_at).collect();
    let day = |day| Timestamp::from_ymd_hms(2026, 12, day, 0, 0, 0);
    assert_eq!(shown[..4], [day(2), day(1), day(1), None]);

    // One rejected, one applied, and since the run one expired, one pinned and one whose text
    // was forgotten elsewhere: the next ones move up.
    let position = |id: i64| {
        let mut all = waiting.next.iter().map(|next| &next.proposal);
        all.find(|p| p.memories[0].id == id).unwrap().position
    };
    let reject = store.decide(first, position(a[0]), ProposalAct::Reject);
    reject.await.unwrap();
    let apply = store.decide(second, position(b[2]), ProposalAct::Apply);
    apply.await.unwrap();
    store.sql(&format!(
        "UPDATE facts SET t_expired = '2026-12-27T00:00:00Z' WHERE id = {};
         UPDATE facts SET is_pinned = 1 WHERE id = {};
         INSERT INTO fact_tombstones (content_hash, forgotten_at)
         SELECT content_hash, '2026-12-27T00:00:00Z' FROM facts WHERE id = {}",
        a[1], b[1], b[0]
    ));
    let waiting = read_nightly_next(&store.db).unwrap();
    assert_eq!(waiting.promotions, 7);
    let rest = [a[3], b[5], a[4], b[3], a[2], b[6], b[4]];
    assert_eq!(ids(&waiting), rest);
}

/// An identical copy waits once, at its latest address, while the two texts are still the same.
#[tokio::test]
async fn an_identical_copy_waits_until_it_is_retired_or_changed() {
    let store = Store::new().await;
    let (_, copy, first) = store.held_retirement().await;
    // The user writes the text too: both captured ones are proposed again, for theirs.
    let own = store.add("the port is 8080", E2, remembered()).await;
    let unit = store.prepare(run(2)).await;
    let unit = store.engine.commit_unit(&unit, &[]).await.unwrap();
    assert_eq!(unit.record.held, [held(first, own), held(copy, own)]);
    let unit = unit.id.unwrap();

    let copies = || read_nightly_next(&store.db).unwrap().copies;
    assert_eq!(copies(), [(unit, 0), (unit, 1)]);
    for position in [0, 1] {
        let applied = store.decide(unit, position, ProposalAct::Apply).await;
        assert_eq!(applied.unwrap().state(), "applied");
    }
    assert_eq!(copies(), []);
    // Each comes back alone, while the other stays retired.
    store.decide(unit, 0, ProposalAct::Revert).await.unwrap();
    assert!(!store.expired(first) && store.expired(copy));
    assert_eq!(copies(), [], "a reverted one is closed");

    let store = Store::new().await;
    let (unit, copy, _first) = store.held_retirement().await;
    assert_eq!(read_nightly_next(&store.db).unwrap().copies, [(unit, 0)]);
    store.sql(&format!(
        "UPDATE facts SET content = 'the port is 9090' WHERE id = {copy}"
    ));
    assert_eq!(read_nightly_next(&store.db).unwrap(), Waiting::default());
}

/// A copy that leads a waiting promotion is not offered for retirement: retired, it would take
/// the promotion with it. Once that is decided, the copy waits like any other.
#[tokio::test]
async fn a_copy_that_leads_a_waiting_promotion_is_held_back() {
    let store = Store::new().await;
    store.add("use ninja", E1, captured()).await;
    let lead = AddFactOptions {
        base_importance: Some(0.9),
        ..captured()
    };
    let lead = store.add("Use  ninja", E1, lead).await;
    for similar in ["ninja builds it", "we build with ninja"] {
        store.add(similar, E1, captured()).await;
    }
    let unit = store.prepare(run(1)).await;
    let unit = store.engine.commit_unit(&unit, &[]).await.unwrap();
    assert_eq!(promotions(&unit.record).len(), 1);
    assert_eq!(unit.record.held.len(), 2, "{:?}", unit.record.held);
    let unit = unit.id.unwrap();

    let waiting = read_nightly_next(&store.db).unwrap();
    assert_eq!(waiting.next[0].proposal.memories[0].id, lead);
    assert_eq!(waiting.copies, []);

    store.decide(unit, 0, ProposalAct::Reject).await.unwrap();
    let waiting = read_nightly_next(&store.db).unwrap();
    assert_eq!((waiting.promotions, waiting.copies), (0, vec![(unit, 1)]));
}

/// A copy comes back alone also when the memory it was retired for was itself retired since, for
/// a third one: the text still has a memory at the end of the chain.
#[tokio::test]
async fn a_revert_reaches_through_a_chain_of_copies() {
    // What happened since to the memory in the middle (1) or at the end (3), and whether the
    // revert still goes through.
    let forgotten = |id: i64| {
        format!(
            "INSERT INTO fact_tombstones (content_hash, forgotten_at)
             SELECT content_hash, '2026-12-27T00:00:00Z' FROM facts WHERE id = {id}"
        )
    };
    let later =
        |id: i64| format!("UPDATE facts SET t_expired = '2027-01-01T00:00:00Z' WHERE id = {id}");
    let cases = [
        (String::new(), None),
        (later(1), Some(ProposalRefusal::AppliedChanged("memory", 1))),
        (later(3), Some(ProposalRefusal::AppliedChanged("memory", 1))),
        (
            forgotten(1),
            Some(ProposalRefusal::AppliedChanged("memory", 2)),
        ),
        (
            forgotten(3),
            Some(ProposalRefusal::AppliedChanged("memory", 2)),
        ),
    ];
    for (change, refused) in cases {
        let store = Store::new().await;
        let (unit, copy, first) = store.held_retirement().await;
        store.decide(unit, 0, ProposalAct::Apply).await.unwrap();
        let own = store.add("The port is 8080", E2, remembered()).await;
        assert_eq!(
            (first, copy, own),
            (1, 2, 3),
            "the statements name the rows"
        );
        let next = store.prepare(run(2)).await;
        let next = store.engine.commit_unit(&next, &[]).await.unwrap();
        assert_eq!(next.record.held, [held(first, own)]);
        let next = next.id.unwrap();
        store.decide(next, 0, ProposalAct::Apply).await.unwrap();
        store.sql(&change);

        let reverted = store.decide(unit, 0, ProposalAct::Revert).await;
        if let Some(refused) = refused {
            assert_eq!(refusal(reverted), refused, "{change}");
            continue;
        }
        assert_eq!(reverted.unwrap().state(), "reverted");
        assert!(!store.expired(copy) && store.expired(first));
        store.decide(next, 0, ProposalAct::Revert).await.unwrap();
        assert!(!store.expired(first));
    }
}

/// A promotion is reverted also after its source was retired as a copy: the text keeps the
/// memory the source was retired for. Not once that memory's text was forgotten elsewhere.
#[tokio::test]
async fn a_promotion_is_reverted_after_its_source_was_retired_as_a_copy() {
    for forgotten in [false, true] {
        let store = Store::new().await;
        let (unit, note) = store.held_promotion().await;
        let applied = store.decide(unit, 0, ProposalAct::Apply).await.unwrap();
        let copy = applied.made.unwrap();
        let own = store
            .add("How to rebase: fetch first", E1, remembered())
            .await;
        let next = store.prepare(run(2)).await;
        let next = store.engine.commit_unit(&next, &[]).await.unwrap();
        let retire = held(note, own);
        let position = next.record.held.iter().position(|held| *held == retire);
        let retire = store.decide(next.id.unwrap(), position.unwrap(), ProposalAct::Apply);
        retire.await.unwrap();
        if forgotten {
            store.sql(&format!(
                "INSERT INTO fact_tombstones (content_hash, forgotten_at)
                 SELECT content_hash, '2026-12-27T00:00:00Z' FROM facts WHERE id = {own}"
            ));
        }

        let reverted = store.decide(unit, 0, ProposalAct::Revert).await;

        if forgotten {
            let refused = refusal(reverted);
            assert_eq!(refused, ProposalRefusal::AppliedChanged("memory", copy));
            continue;
        }
        assert_eq!(reverted.unwrap().state(), "reverted");
        assert!(store.expired(copy) && store.expired(note));
        assert!(!store.expired(own));
    }
}

/// A text that two runs propose for one Home takes one place: a decision on either closes both.
#[tokio::test]
async fn a_text_proposed_twice_is_shown_once() {
    let store = Store::new().await;
    let lead = async |hour, vector, importance, similar: [&str; 2]| {
        let opts = AddFactOptions {
            base_importance: Some(importance),
            ..captured()
        };
        let lead = store.add("use ninja", vector, opts).await;
        for text in similar {
            store.add(text, vector, captured()).await;
        }
        let unit = store.prepare(run(hour)).await;
        let unit = store.engine.commit_unit(&unit, &[]).await.unwrap();
        assert_eq!(promotions(&unit.record)[0].0, lead);
        lead
    };
    lead(1, E1, 0.8, ["ninja builds it", "we build with ninja"]).await;
    let second = lead(2, E2, 0.9, ["ninja, never make", "build by ninja"]).await;

    let waiting = read_nightly_next(&store.db).unwrap();

    assert_eq!((waiting.promotions, waiting.next.len()), (1, 1));
    let shown = &waiting.next[0].proposal;
    assert_eq!(shown.memories[0].id, second, "the one that comes first");
    let (unit, position) = (shown.unit, shown.position);
    store
        .decide(unit, position, ProposalAct::Reject)
        .await
        .unwrap();
    assert_eq!(read_nightly_next(&store.db).unwrap().promotions, 0);
}

/// The copy the owner promotes of an imported note is their choice, no import any more: it carries
/// no `source`, by which a session start leaves imports out (#1431). Its lineage names the note.
#[tokio::test]
async fn a_promoted_import_is_no_import_any_more() {
    let store = Store::new().await;
    let import = || AddFactOptions {
        metadata: Some(json!({ "source": "memory-dir", "file": "merge.md" })),
        ..AddFactOptions::default()
    };
    let note = store.add("squash the merge", E1, import()).await;
    for similar in ["one commit a merge", "merge by squash"] {
        store.add(similar, E1, import()).await;
    }
    let unit = store.prepare(run(1)).await;
    let unit = store.engine.commit_unit(&unit, &[]).await.unwrap();
    assert_eq!(promotions(&unit.record)[0].0, note);

    let applied = store.decide(unit.id.unwrap(), 0, ProposalAct::Apply).await;

    let copy = applied.unwrap().made.unwrap();
    let metadata = |id| {
        let sql = "SELECT json_extract(metadata, '$.source'), json_extract(metadata, '$.file')
                     FROM facts WHERE id = ";
        store.rows(&format!("{sql}{id}")).remove(0)
    };
    let file = Value::Text("merge.md".into());
    assert_eq!(metadata(copy), [Value::Null, file.clone()]);
    assert_eq!(metadata(note), [Value::Text("memory-dir".into()), file]);
}

/// No message a session said is retired for an identical import: no session start offers the
/// import, so the text would leave every start (#1431). Of two such messages one still goes.
#[tokio::test]
async fn no_message_is_retired_for_an_identical_import() {
    let store = Store::new().await;
    let imported = |source: &str| AddFactOptions {
        metadata: Some(json!({ "source": source })),
        t_valid: captured_since("2025-01-01T00:00:00Z").t_valid,
        ..AddFactOptions::default()
    };
    // Older than the messages, and first in the store.
    let file = store.add("use ninja", E2, imported("memory-dir")).await;
    let message = store.add("use ninja", E2, captured()).await;
    let record = store.unit(run(1)).await;
    assert_eq!(record.held, []);
    let alone = [(vec![file, message], "identical text")];
    assert_eq!(observed(&record), alone);

    let again = store.add("Use  ninja", E2, captured()).await;
    let other = store.add("use Ninja", E2, imported("claude-mem")).await;
    let record = store.unit(run(2)).await;
    assert_eq!(record.held, [held(again, message)]);
    assert!([file, message].iter().all(|id| *id < other));

    // A memory somebody wrote, with a `source` of its own, is no import: it stays the one kept.
    let store = Store::new().await;
    let theirs = store.add("use ninja", E2, imported("a wiki")).await;
    let message = store.add("use ninja", E2, captured()).await;
    let record = store.unit(run(1)).await;
    assert_eq!(record.held, [held(message, theirs)]);
}
