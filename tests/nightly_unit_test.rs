//! One unit of the nightly job (#1289, ADR-0022 §4-§6): what it applies, holds, refuses and
//! observes, and what its commit keeps.
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)

use std::collections::BTreeMap;
use std::path::PathBuf;

use memory_engine::error::{CycleError, MemoryError};
use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord};
use memory_engine::types::nightly::{
    NightlyRun, NightlyTrigger, NoSummary, ReportedDelta, RunNames, RunUnit, SegmentName,
    UnitRecord,
};
use memory_engine::types::{Duration, Timestamp};
use memory_engine::{
    AddFactOptions, AddFactRequest, CycleDelta, EmbeddingFingerprint, EventType, FactType,
    MemoryEngine, NewEvent, Outcome, PreparedUnit, VisibilityClass, read_last_nightly,
    read_nightly_proposal, read_nightly_run, read_nightly_runs,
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
        let request = AddFactRequest {
            content: content.into(),
            fact_type: FactType::Semantic,
            source_event_id: None,
            scope: Some(P.into()),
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
        let id = |path| self.engine.resolve_scope_path(path).unwrap();
        self.engine.visibility_class(id(P), id(USER)).await.unwrap()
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

/// ADR-0022 §7: an imported how-to note is held for promotion by itself, with its own ground.
#[tokio::test]
async fn a_how_to_note_is_held_with_its_ground() {
    let store = Store::new().await;
    let note = store
        .add("flush before the fork", E2, how_to(captured()))
        .await;
    store.add("the port is 8080", E3, captured()).await;

    let record = store.unit(run(1)).await;
    assert_eq!(promotions(&record), [(note, "an imported how-to note")]);
    assert_eq!(record.held.len(), 1, "{:?}", record.held);
}

/// The tag is read on any memory: one the user wrote is proposed too, and is still never the
/// copy retired.
#[tokio::test]
async fn a_tagged_user_memory_is_not_treated_otherwise() {
    let store = Store::new().await;
    let copy = store.add("flush before the fork", E2, captured()).await;
    let theirs = store
        .add("flush before the fork", E2, how_to(remembered()))
        .await;

    let record = store.unit(run(1)).await;
    assert_eq!(promotions(&record), [(theirs, "an imported how-to note")]);
    let retirements: Vec<&ReportedDelta> = record
        .held
        .iter()
        .filter(|h| matches!(h.delta, CycleDelta::Supersede { .. }))
        .collect();
    assert_eq!(retirements, [&held(copy, theirs)]);
    assert_eq!(record.refused, []);
}
