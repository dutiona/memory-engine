//! Cross-cutting read-only-rejection contract.

use me_types::error::MemoryError;
use me_types::types::lifecycle::{BatchMode, DeliveryWrite};
use me_types::types::{EraseTarget, Timestamp};

use super::factory::ConformanceBackend;
use super::fixtures::{checkpoint, new_event, new_fact, new_summary};

/// A write of EACH trait family is rejected with `ReadOnly`; a representative read
/// still succeeds. A non-conforming backend fails this by accepting any write or
/// erroring the read.
pub async fn write_rejected_reads_succeed<F: ConformanceBackend>(f: &F) {
    let be = f.make_read_only().await;

    macro_rules! assert_ro {
        ($call:expr, $label:literal) => {{
            let err = $call
                .await
                .expect_err(concat!($label, " on a read-only backend must be rejected"));
            assert!(
                matches!(err, MemoryError::ReadOnly),
                "[{}] {} must be ReadOnly, got {err:?}",
                f.name(),
                $label
            );
        }};
    }

    assert_ro!(be.insert_fact(&new_fact("nope")), "FactGraph::insert_fact");
    assert_ro!(be.insert_event(&new_event("ro")), "EventLog::insert_event");
    assert_ro!(
        be.insert_summary(&new_summary("ro")),
        "ConsolidationStore::insert_summary"
    );
    assert_ro!(
        be.upsert_checkpoint(&checkpoint("ro")),
        "SessionStore::upsert_checkpoint"
    );
    assert_ro!(be.set_config("k", "v"), "SchemaManager::set_config");
    assert_ro!(
        be.forget_fact(1, &[1], "r", Timestamp::now(), "rec", &new_event("ro")),
        "Retraction::forget_fact"
    );
    assert_ro!(
        be.unforget_fact(1, Timestamp::now()),
        "Retraction::unforget_fact"
    );
    assert_ro!(
        be.erase(&EraseTarget::Fact(1), Timestamp::now()),
        "Retraction::erase"
    );
    assert_ro!(
        be.erase_dry_run(&EraseTarget::Fact(1), Timestamp::now()),
        "Retraction::erase_dry_run"
    );

    assert_ro!(
        be.record_delivery(
            "laptop",
            "e1",
            &[0; 32],
            Timestamp::now(),
            DeliveryWrite::Check
        ),
        "Lifecycle::record_delivery"
    );
    assert_ro!(
        be.end_idle_segments(Timestamp::now(), Timestamp::now()),
        "Lifecycle::end_idle_segments"
    );
    assert_ro!(
        be.record_injection(&super::lifecycle::injection(
            "laptop",
            "e1",
            "s",
            super::lifecycle::key(0, 1, "e1")
        )),
        "Lifecycle::record_injection"
    );
    assert_ro!(
        be.record_injection_or(
            &super::lifecycle::injection("laptop", "e1", "s", super::lifecycle::key(0, 1, "e1")),
            me_storage::lifecycle::Otherwise {
                row: super::lifecycle::injection(
                    "laptop",
                    "e1",
                    "s",
                    super::lifecycle::key(0, 1, "e1")
                ),
                serve: Box::new(|| true),
                locked: Box::new(|_| {}),
                facts: Vec::new(),
            },
        ),
        "Lifecycle::record_injection_or"
    );
    assert_ro!(
        be.record_deliveries(
            "laptop",
            Timestamp::now(),
            Vec::new(),
            [0; 32],
            BatchMode::DryRun
        ),
        "Lifecycle::record_deliveries"
    );

    // A representative read still works on a read-only backend.
    be.list_active_facts(None)
        .await
        .expect("read must still work on a read-only backend");
}
