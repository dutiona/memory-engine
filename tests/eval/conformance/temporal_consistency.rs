//! B2: Temporal consistency conformance tests.
//!
//! Verifies bi-temporal invariants: future-dated facts are hidden by default,
//! past-invalidated facts are excluded, period overlap semantics are correct,
//! and event sequence IDs are monotonically increasing.

use memory_engine::types::{Duration, Timestamp};

use memory_engine::traits::EmbeddingProvider;
use memory_engine::types::{AddFactOptions, EventType, FactType, NewEvent};
use memory_engine::{ConflictError, MatchType, MemoryError, MemoryQuery, SearchMode, SearchQuery};

use crate::helpers::{TestEmbedder, add_fact_with_opts, days_ago, eval_engine};

#[tokio::test]
async fn future_t_valid_fact_invisible_at_now() {
    let engine = eval_engine();

    let future = Timestamp::now() + Duration::days(30);
    let _future_id = add_fact_with_opts(
        &engine,
        "future deployment schedule",
        FactType::Semantic,
        None,
        AddFactOptions {
            t_valid: Some(future),
            ..Default::default()
        },
    )
    .await;

    // Default store-path query hides future-dated facts (temporal safety invariant).
    let response = engine
        .execute_query(&MemoryQuery::new())
        .await
        .expect("query failed");

    assert!(
        response.results.is_empty(),
        "future t_valid fact should be invisible at now; got {} results",
        response.results.len()
    );
}

#[tokio::test]
async fn future_t_valid_fact_visible_with_valid_at() {
    let engine = eval_engine();

    let future = Timestamp::now() + Duration::days(30);
    let future_id = add_fact_with_opts(
        &engine,
        "future deployment schedule visible",
        FactType::Semantic,
        None,
        AddFactOptions {
            t_valid: Some(future),
            ..Default::default()
        },
    )
    .await;

    // valid_at set to a point after t_valid should reveal the fact.
    let at = future + Duration::hours(1);
    let response = engine
        .execute_query(&MemoryQuery::new().valid_at(at))
        .await
        .expect("query failed");

    assert!(
        response.results.iter().any(|r| r.fact.id == future_id),
        "future fact should be visible when valid_at is after t_valid"
    );
}

#[tokio::test]
async fn past_t_invalid_fact_invisible() {
    let engine = eval_engine();

    let past_invalid = days_ago(5);
    let past_valid = days_ago(30);
    let _expired_id = add_fact_with_opts(
        &engine,
        "deprecated API endpoint configuration",
        FactType::Semantic,
        None,
        AddFactOptions {
            t_valid: Some(past_valid),
            t_invalid: Some(past_invalid),
            ..Default::default()
        },
    )
    .await;

    // Default query (effective cutoff = now) should exclude facts with t_invalid in the past.
    let response = engine
        .execute_query(&MemoryQuery::new())
        .await
        .expect("query failed");

    assert!(
        response.results.is_empty(),
        "fact with past t_invalid should be invisible"
    );
}

#[tokio::test]
async fn period_overlap_includes_overlapping_facts() {
    let engine = eval_engine();

    // Fact valid from 20 days ago to 5 days ago.
    let id_past = add_fact_with_opts(
        &engine,
        "past sprint review completed",
        FactType::Episodic,
        None,
        AddFactOptions {
            t_valid: Some(days_ago(20)),
            t_invalid: Some(days_ago(5)),
            ..Default::default()
        },
    )
    .await;

    // Fact valid from 3 days ago, still valid (no t_invalid).
    let id_current = add_fact_with_opts(
        &engine,
        "current sprint review started",
        FactType::Episodic,
        None,
        AddFactOptions {
            t_valid: Some(days_ago(3)),
            ..Default::default()
        },
    )
    .await;

    // Store-path period query: 10 days ago to now — should overlap with both facts.
    let response = engine
        .execute_query(&MemoryQuery::new().period(days_ago(10), Timestamp::now()))
        .await
        .expect("query failed");

    let ids: Vec<i64> = response.results.iter().map(|r| r.fact.id).collect();
    assert!(
        ids.contains(&id_past),
        "past fact overlapping period should be included"
    );
    assert!(
        ids.contains(&id_current),
        "current fact overlapping period should be included"
    );
}

#[tokio::test]
async fn period_excludes_non_overlapping_facts() {
    let engine = eval_engine();

    // Fact valid from 30 days ago to 20 days ago.
    let _old_id = add_fact_with_opts(
        &engine,
        "ancient sprint planning archived",
        FactType::Episodic,
        None,
        AddFactOptions {
            t_valid: Some(days_ago(30)),
            t_invalid: Some(days_ago(20)),
            ..Default::default()
        },
    )
    .await;

    // Store-path period query: last 5 days — should NOT overlap with the old fact.
    let response = engine
        .execute_query(&MemoryQuery::new().period(days_ago(5), Timestamp::now()))
        .await
        .expect("query failed");

    assert!(
        response.results.is_empty(),
        "non-overlapping fact should be excluded by period filter"
    );
}

#[tokio::test]
async fn event_sequence_ids_increase_monotonically() {
    let engine = eval_engine();

    let mut event_ids = Vec::new();
    for i in 0..3 {
        let event = NewEvent {
            timestamp: Timestamp::now(),
            event_type: EventType::Interaction,
            payload: serde_json::json!({"step": i}),
            source: "test".to_string(),
            session_id: Some("session-1".to_string()),
            scope_id: 1,
            origin_node_id: "node-1".to_string(),
            sequence_id: i64::from(i),
            created_at: None,
        };
        let id = engine.ingest(&event).await.expect("ingest failed");
        event_ids.push(id);
    }

    // Verify strict monotonic increase.
    for w in event_ids.windows(2) {
        assert!(
            w[1] > w[0],
            "event IDs must be strictly increasing: {} should be > {}",
            w[1],
            w[0]
        );
    }
}

#[tokio::test]
async fn system_time_independent_of_real_world_time() {
    let engine = eval_engine();

    // Create a fact with system t_created = now, but real-world t_valid = 10 days ago.
    let real_world_past = days_ago(10);
    let id = add_fact_with_opts(
        &engine,
        "historical observation recorded today",
        FactType::Semantic,
        None,
        AddFactOptions {
            t_valid: Some(real_world_past),
            ..Default::default()
        },
    )
    .await;

    let fact = engine.get_fact(id).await.expect("get_fact failed");

    // System time (t_created) should be recent (within last minute).
    let age = Timestamp::now() - fact.t_created;
    assert!(
        age < Duration::minutes(1),
        "t_created should be near now, not backdated to t_valid"
    );

    // Real-world time (t_valid) should be the value we set.
    assert_eq!(
        fact.t_valid,
        Some(real_world_past),
        "t_valid should reflect the real-world time we set"
    );
}

/// Assert `result` is the `QueryValidation` conflict carrying exactly `message`.
fn assert_validation<T: std::fmt::Debug>(
    result: memory_engine::error::Result<T>,
    message: &str,
    case: &str,
) {
    match result {
        Err(MemoryError::Conflict(ConflictError::QueryValidation(m))) => {
            assert_eq!(m, message, "{case}: wrong validation message");
        }
        other => panic!(
            "{case}: expected QueryValidation({message:?}), got {:?}",
            other.map(|_| "Ok(..)")
        ),
    }
}

#[tokio::test]
async fn reversed_or_empty_period_is_a_validation_error() {
    let engine = eval_engine();
    let (start, end) = (days_ago(10), days_ago(5));
    for (case, query) in [
        ("reversed", MemoryQuery::new().period(end, start)),
        ("empty", MemoryQuery::new().period(start, start)),
        (
            "reversed with text",
            MemoryQuery::new().text("kestrel").period(end, start),
        ),
    ] {
        assert_validation(
            engine.execute_query(&query).await,
            "period_start must be before period_end",
            case,
        );
    }
}

/// Store a "kestrel" fact valid over `[t_valid, t_invalid)` and return its id.
async fn valid_fact(
    engine: &memory_engine::engine::MemoryEngine,
    content: &str,
    t_valid: Option<Timestamp>,
    t_invalid: Option<Timestamp>,
) -> i64 {
    add_fact_with_opts(
        engine,
        content,
        FactType::Semantic,
        None,
        AddFactOptions {
            t_valid,
            t_invalid,
            ..Default::default()
        },
    )
    .await
}

fn at(s: &str) -> Timestamp {
    s.parse().expect("instant")
}

/// The issue's fixture (#1242): one set of facts, four query modes, the same answer, the
/// half-open boundaries included.
#[tokio::test]
async fn period_answers_alike_in_all_four_modes() {
    let engine = eval_engine();
    let (start, end) = (at("2026-02-01T00:00:00Z"), at("2026-04-01T00:00:00Z"));
    let finite = valid_fact(
        &engine,
        "kestrel finite window",
        Some(at("2026-01-01T00:00:00Z")),
        Some(at("2026-03-01T00:00:00Z")),
    )
    .await;
    let _ends_at_start = valid_fact(&engine, "kestrel ends at the start", None, Some(start)).await;
    let _starts_at_end = valid_fact(&engine, "kestrel starts at the end", Some(end), None).await;
    let unbounded = valid_fact(&engine, "kestrel unbounded", None, None).await;
    let kestrel = TestEmbedder.embed("kestrel").expect("embed");

    let period = MemoryQuery::new().period(start, end);
    for (mode, query) in [
        ("listing", period.clone()),
        ("lexical", period.clone().text("kestrel")),
        (
            "vector",
            period
                .clone()
                .embedding(kestrel.clone())
                .search_mode(SearchMode::Vector),
        ),
        (
            "hybrid",
            period.clone().text("kestrel").embedding(kestrel.clone()),
        ),
    ] {
        let response = engine.execute_query(&query).await.expect("query");
        let mut ids: Vec<i64> = response.results.iter().map(|r| r.fact.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [finite, unbounded], "mode {mode}");
        if mode != "listing" {
            assert!(
                response
                    .results
                    .iter()
                    .all(|r| r.match_type != MatchType::ImportanceRank),
                "mode {mode} answered from the store path"
            );
        }
    }
}

/// A period search still finds its fact when higher-ranked candidates fall outside the
/// period: the widened candidate pool holds them all (#1242, decision 7).
#[tokio::test]
async fn period_search_survives_out_of_period_attrition() {
    let engine = eval_engine();
    let (start, end) = (at("2026-02-01T00:00:00Z"), at("2026-04-01T00:00:00Z"));
    for n in ["one", "two", "three", "four", "five"] {
        valid_fact(
            &engine,
            &format!("kestrel kestrel kestrel nest {n}"),
            Some(at("2025-01-01T00:00:00Z")),
            Some(at("2025-06-01T00:00:00Z")),
        )
        .await;
    }
    let inside = valid_fact(
        &engine,
        "a kestrel was sighted over the long meadow by the old mill",
        Some(at("2026-02-10T00:00:00Z")),
        Some(at("2026-03-10T00:00:00Z")),
    )
    .await;
    let response = engine
        .execute_query(
            &MemoryQuery::new()
                .text("kestrel")
                .period(start, end)
                .limit(1),
        )
        .await
        .expect("query");
    let ids: Vec<i64> = response.results.iter().map(|r| r.fact.id).collect();
    assert_eq!(ids, [inside]);
}

/// "Now" is read at hydration, after the embedding wait, not when the query started (#1242,
/// from #1239): a fact that lapses during the wait is not served.
#[tokio::test]
async fn valid_time_is_judged_at_hydration_not_before_the_embedding_wait() {
    let engine = eval_engine();
    let t_invalid = Timestamp::now() + Duration::seconds(1);
    valid_fact(&engine, "kestrel lapsing", None, Some(t_invalid)).await;
    let gate = async move {
        while Timestamp::now() <= t_invalid {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Some(TestEmbedder.embed("kestrel").expect("embed"))
    };
    let response = engine
        .execute_query_with_pending_embedding(&MemoryQuery::new().text("kestrel"), gate)
        .await
        .expect("query");
    assert!(
        response.results.is_empty(),
        "a fact that lapsed during the embedding wait was served: {:?}",
        response
            .results
            .iter()
            .map(|r| r.fact.id)
            .collect::<Vec<_>>()
    );
}

/// The listing applies valid time before its limit (#1242): high-importance facts that are
/// not valid yet no longer crowd the present one out of the page.
#[tokio::test]
async fn a_listing_is_not_starved_by_future_dated_facts() {
    let engine = eval_engine();
    let future = Timestamp::now() + Duration::days(30);
    for n in ["one", "two", "three", "four"] {
        add_fact_with_opts(
            &engine,
            &format!("scheduled release step {n}"),
            FactType::Semantic,
            None,
            AddFactOptions {
                t_valid: Some(future),
                base_importance: Some(0.9),
                ..Default::default()
            },
        )
        .await;
    }
    let present = add_fact_with_opts(
        &engine,
        "the present fact",
        FactType::Semantic,
        None,
        AddFactOptions {
            base_importance: Some(0.1),
            ..Default::default()
        },
    )
    .await;
    let response = engine
        .execute_query(&MemoryQuery::new().limit(1))
        .await
        .expect("query");
    let ids: Vec<i64> = response.results.iter().map(|r| r.fact.id).collect();
    assert_eq!(ids, [present]);
}

/// A valid-time instant the store's text encoding cannot order is refused on every entry
/// point, the listing, the search and `SearchQuery` (#1242).
#[tokio::test]
async fn instant_outside_years_0000_9999_is_refused_on_every_path() {
    let engine = eval_engine();
    valid_fact(&engine, "kestrel unbounded", None, None).await;
    let start = at("2026-02-01T00:00:00Z");
    let message = "valid-time instant outside years 0000-9999";
    for (case, query) in [
        (
            "listing at MAX",
            MemoryQuery::new().valid_at(Timestamp::MAX),
        ),
        (
            "listing period to MAX",
            MemoryQuery::new().period(start, Timestamp::MAX),
        ),
        (
            "search at MAX",
            MemoryQuery::new().text("kestrel").valid_at(Timestamp::MAX),
        ),
        (
            "search period to MAX",
            MemoryQuery::new()
                .text("kestrel")
                .period(start, Timestamp::MAX),
        ),
    ] {
        assert_validation(engine.execute_query(&query).await, message, case);
    }
    let search = SearchQuery::new(SearchMode::Fts, 10)
        .text("kestrel")
        .valid_at(Timestamp::MAX);
    assert_validation(engine.query(&search).await, message, "SearchQuery at MAX");
}
