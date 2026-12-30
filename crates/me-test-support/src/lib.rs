//! Cross-backend storage conformance battery (#632).
//!
//! Asserts the [`StorageBackend`](me_storage::StorageBackend) trait CONTRACT
//! (behavior, not SQL) directly against `Arc<dyn StorageBackend>` /
//! `Arc<dyn ColdStorage>` — storage-PORT level, BELOW the engine facade.
//!
//! **Not** the engine-facade `tests/eval/conformance/` (which drives the
//! `memory-engine` facade's `MemoryEngine` via `eval_engine()`): that suite pins
//! engine behavior; this one pins the *port* contract so every backend proves the
//! same semantics. Do not conflate them.
//!
//! ## Adding a backend
//!
//! One [`ConformanceBackend`](factory::ConformanceBackend) impl in `factory.rs` +
//! one `mod` block below. Behaviors are written ONCE (generic over the factory) and
//! run against every backend; seed ONLY through the port (`fixtures.rs`), never via
//! the SQLite-private `FactStore` / `pool.write()`. #635 fills the `PgFactory`
//! `todo!()`s and deletes the `[#[ignore]]` token once `PgBackend` is a full
//! `StorageBackend` (#633 added only its `SchemaManager` + pool + migrations) —
//! **zero behavior edits**.
//!
//! ## Excluded (per-backend golden, NOT cross-backend)
//!
//! Lexical/vector score & order parity (tokenizers/rankers differ), HNSW dispatch,
//! `convert.rs` filter→SQL translation, and the `capabilities()` tier VALUES stay in
//! `me-backend-sqlite`'s own `src/sqlite/*.rs`. This battery asserts only what the
//! contract guarantees identically across backends.
#![cfg_attr(test, allow(clippy::unwrap_used))]

pub mod doubles;
pub mod factory;
pub mod fixtures;

// --- The behavior battery: me-test-support's OWN tests. ---
#[cfg(all(test, feature = "test-util"))]
mod atomic;
#[cfg(all(test, feature = "test-util", feature = "archive"))]
mod cold;
#[cfg(all(test, feature = "test-util"))]
mod consolidation;
#[cfg(all(test, feature = "test-util"))]
mod event;
#[cfg(all(test, feature = "test-util"))]
mod graph;
#[cfg(all(test, feature = "test-util"))]
mod lifecycle;
#[cfg(all(test, feature = "test-util"))]
mod read_only;
#[cfg(all(test, feature = "test-util"))]
mod retraction;
#[cfg(all(test, feature = "test-util"))]
mod schema;
#[cfg(all(test, feature = "test-util"))]
mod search;
#[cfg(all(test, feature = "test-util"))]
mod session;

/// Emit one `#[tokio::test]` per `name => body`, recursively. The shared attribute
/// (e.g. `#[ignore]` for the inert PG arm) rides as a `[ … ]` token group so it can
/// be stamped onto every emitted test.
#[cfg(all(test, feature = "test-util"))]
macro_rules! suite_items {
    ($factory:expr, [$(#[$attr:meta])*]) => {};
    ($factory:expr, [$(#[$attr:meta])*] $name:ident => $body:path $(, $($rest:tt)*)?) => {
        $(#[$attr])*
        #[tokio::test]
        async fn $name() { $body(&$factory).await; }
        suite_items!($factory, [$(#[$attr])*] $($($rest)*)?);
    };
}

/// The ONE canonical behavior registry, referenced by every backend's `mod` block.
/// Each `name => path` is one cross-backend contract test.
#[cfg(all(test, feature = "test-util"))]
macro_rules! all_behaviors_into {
    ($factory:expr, [$(#[$attr:meta])*]) => {
        suite_items!($factory, [$(#[$attr])*]
            insert_get_round_trip => graph::insert_get_round_trip,
            write_rejected_reads_succeed => read_only::write_rejected_reads_succeed,
            insert_fact_atomic_rollback_on_dim_mismatch => atomic::insert_fact_atomic_rollback_on_dim_mismatch,
            insert_facts_batch_atomic_length_mismatch => atomic::insert_facts_batch_atomic_length_mismatch,
            insert_facts_batch_atomic_rollback => atomic::insert_facts_batch_atomic_rollback,
            resolve_conflict_atomic_rollback_leaves_old => atomic::resolve_conflict_atomic_rollback_leaves_old_active,
            prune_atomic_rollback => atomic::prune_atomic_rollback,
            apply_cycle_deltas_atomic_rollback => atomic::apply_cycle_deltas_atomic_rollback,
            apply_cycle_deltas_atomic_stays_in_its_class => atomic::apply_cycle_deltas_atomic_stays_in_its_class,
            apply_cycle_deltas_atomic_files_at_its_home => atomic::apply_cycle_deltas_atomic_files_at_its_home,
            commit_nightly_unit_rolls_back => atomic::commit_nightly_unit_rolls_back,
            as_of_returns_historical_excludes_expired => graph::as_of_returns_historical_excludes_expired,
            active_excludes_expired => graph::active_excludes_expired,
            include_expired_surfaces_soft_deleted => graph::include_expired_surfaces_soft_deleted,
            scope_ids_empty_slice_means_all => graph::scope_ids_empty_slice_means_all,
            scope_ids_empty_slice_means_none => graph::scope_ids_empty_slice_means_none,
            filter_scope_ids_some_empty_matches_nothing => graph::filter_scope_ids_some_empty_matches_nothing,
            filter_ids_some_empty_matches_nothing => graph::filter_ids_some_empty_matches_nothing,
            get_facts_admits_only_what_its_filter_admits => graph::get_facts_admits_only_what_its_filter_admits,
            get_facts_admits_a_period_as_a_half_open_overlap => graph::get_facts_admits_a_period_as_a_half_open_overlap,
            get_facts_refuses_an_instant_it_cannot_order => graph::get_facts_refuses_an_instant_it_cannot_order,
            filtered_by_importance_applies_its_filter_before_the_limit => graph::filtered_by_importance_applies_its_filter_before_the_limit,
            get_missing_yields_not_found => graph::get_missing_yields_not_found,
            metadata_key_recent_rejects_injection => graph::metadata_key_recent_rejects_injection,
            metadata_predicate_present_and_absent => graph::metadata_predicate_present_and_absent,
            pinned_filter_partitions => graph::pinned_filter_partitions,
            edge_insert_get_list_expire => graph::edge_insert_get_list_expire,
            scope_ensure_get_find => graph::scope_ensure_get_find,
            schema_version_and_migrate_idempotent => schema::schema_version_and_migrate_idempotent,
            validate_schema_version_ok_on_fresh => schema::validate_schema_version_ok_on_fresh,
            capabilities_self_consistent => schema::capabilities_self_consistent,
            config_round_trip => schema::config_round_trip,
            set_config_on_read_only_yields_read_only => schema::set_config_on_read_only_yields_read_only,
            redaction_counts_accumulate => schema::redaction_counts_accumulate,
            add_redaction_counts_on_read_only_yields_read_only => schema::add_redaction_counts_on_read_only_yields_read_only,
            fingerprint_record_then_returns_stored => schema::fingerprint_record_if_absent_records_then_returns_stored,
            fingerprint_dim_mismatch_is_embedding_dim => schema::fingerprint_dim_mismatch_is_embedding_dimension,
            fingerprint_model_mismatch_rejected => schema::fingerprint_model_mismatch_rejected,
            require_fingerprint_present_on_fresh_internal => schema::require_present_on_fresh_is_internal,
            event_insert_get_round_trip => event::insert_get_round_trip,
            event_get_missing_yields_not_found => event::get_missing_yields_not_found,
            event_list_count_parity => event::list_count_parity,
            event_for_each_order_and_cb_error => event::for_each_order_and_callback_error,
            event_upcasted_read_is_wired => event::upcasted_read_is_wired,
            event_count_outcome_signals => event::count_outcome_signals_and_batch,
            insert_event_at_files_the_event_and_its_path => event::insert_event_at_files_the_event_and_its_path,
            insert_event_at_rolls_back_its_path => atomic::insert_event_at_rolls_back_its_path,
            move_fact_atomic_moves_and_records => graph::move_fact_atomic_moves_and_records,
            move_fact_atomic_to_its_own_scope_records_only => graph::move_fact_atomic_to_its_own_scope_records_only,
            move_fact_atomic_moves_a_fact_invalid_only_later => graph::move_fact_atomic_moves_a_fact_invalid_only_later,
            move_fact_atomic_refuses_a_stale_source => atomic::move_fact_atomic_refuses_a_stale_source,
            move_fact_atomic_rolls_back_when_its_record_fails => atomic::move_fact_atomic_rolls_back_when_its_record_fails,
            activity_insert_dedup_get_list_count => session::activity_insert_dedup_get_list_count,
            session_scope_empty_slice_means_none => session::list_recent_activities_by_scope_empty_means_none,
            update_activity_status => session::update_activity_status,
            checkpoint_upsert_get_by_session_scope_recent => session::checkpoint_upsert_get_by_session_scope_recent,
            summary_insert_list_get_delete_by_level => consolidation::summary_insert_list_get_delete_by_level,
            for_each_summary_parity_and_early_exit => consolidation::for_each_summary_parity_and_early_exit,
            lineage_insert_get_has_delete => consolidation::lineage_insert_get_has_delete_sources,
            search_malformed_query_yields_empty => search::malformed_query_yields_empty,
            search_vector_wrong_dim_is_embedding_dim => search::vector_wrong_dim_yields_embedding_dimension,
            search_lexical_count_expired_only_expired => search::lexical_count_expired_counts_only_expired,
            search_lexical_returns_matching_fact => search::lexical_returns_matching_fact,
            search_vector_returns_seeded_fact => search::vector_returns_seeded_fact,
            search_channels_fill_k_with_admitted_facts => search::channels_fill_k_with_admitted_facts,
            forget_is_not_found_outside_its_homes => retraction::forget_is_not_found_outside_its_homes,
            forget_ends_validity_and_writes_the_tombstone => retraction::forget_ends_validity_and_writes_the_tombstone,
            forget_retracts_active_copies_in_its_homes_only => retraction::forget_retracts_active_copies_in_its_homes_only,
            forget_retracts_copies_beside_a_block_without_a_fact => retraction::forget_retracts_copies_beside_a_block_without_a_fact,
            forget_twice_is_already_forgotten => retraction::forget_twice_is_already_forgotten,
            forget_of_an_expired_fact_keeps_its_history => retraction::forget_of_an_expired_fact_keeps_its_history,
            a_forgotten_fact_leaves_lexical_and_vector_search => retraction::a_forgotten_fact_leaves_lexical_and_vector_search,
            unforget_restores_the_prior_state_and_records_it => retraction::unforget_restores_the_prior_state_and_records_it,
            unforget_reverses_the_whole_forget => retraction::unforget_reverses_the_whole_forget,
            unforget_reports_active_only_when_recall_would_show_it => retraction::unforget_reports_active_only_when_recall_would_show_it,
            unforget_of_a_live_or_missing_fact => retraction::unforget_of_a_live_or_missing_fact,
            is_forgotten_matches_content_in_any_scope => retraction::is_forgotten_matches_content_in_any_scope,
            erase_fact_clears_every_reference => retraction::erase_fact_clears_every_reference,
            erase_several_facts_in_one_call => retraction::erase_several_facts_in_one_call,
            erase_dry_run_reports_and_keeps_everything => retraction::erase_dry_run_reports_and_keeps_everything,
            erase_fact_keeps_its_source_event_and_links_it => retraction::erase_fact_keeps_its_source_event_and_links_it,
            erase_with_receipts_frees_the_import => retraction::erase_with_receipts_frees_the_import,
            erase_with_receipts_keeps_an_event_another_fact_names => retraction::erase_with_receipts_keeps_an_event_another_fact_names,
            erase_with_receipts_refuses_what_no_upload_would_restore => retraction::erase_with_receipts_refuses_what_no_upload_would_restore,
            erase_reports_orphans_and_copies => retraction::erase_reports_orphans_and_copies,
            erase_machine_takes_what_names_it_or_sits_in_its_bucket => retraction::erase_machine_takes_what_names_it_or_sits_in_its_bucket,
            a_second_machine_erasure_deletes_nothing => retraction::a_second_machine_erasure_deletes_nothing,
            erase_of_a_missing_fact_deletes_nothing => retraction::erase_of_a_missing_fact_deletes_nothing,
            erase_machine_takes_its_lifecycle_rows => retraction::erase_machine_takes_its_lifecycle_rows,
            erase_machine_takes_its_recall_log => retraction::erase_machine_takes_its_recall_log,
            a_key_is_held_once => lifecycle::a_key_is_held_once,
            a_skipped_delivery_holds_no_key => lifecycle::a_skipped_delivery_holds_no_key,
            a_delivery_commits_whole_or_not_at_all => lifecycle::a_delivery_commits_whole_or_not_at_all,
            a_busy_store_is_unavailable => lifecycle::a_busy_store_is_unavailable,
            idle_segments_end_once => lifecycle::idle_segments_end_once,
            an_ended_segment_is_pending_with_its_work => lifecycle::an_ended_segment_is_pending_with_its_work,
            an_injection_is_held_once => lifecycle::an_injection_is_held_once,
            an_injection_standing_sees_the_row => lifecycle::an_injection_standing_sees_the_row,
            a_tombstoned_text_makes_no_fact => lifecycle::a_tombstoned_text_makes_no_fact,
            a_batch_commits_whole_or_not_at_all => lifecycle::a_batch_commits_whole_or_not_at_all,
            a_dry_run_batch_changes_nothing => lifecycle::a_dry_run_batch_changes_nothing,
            a_collision_rolls_the_batch_back => lifecycle::a_collision_rolls_the_batch_back,
            a_write_commits_only_on_its_preview => lifecycle::a_write_commits_only_on_its_preview,
            a_key_written_earlier_in_the_batch_is_a_duplicate => lifecycle::a_key_written_earlier_in_the_batch_is_a_duplicate,
            a_live_event_drops_the_items_at_or_after_it => lifecycle::a_live_event_drops_the_items_at_or_after_it,
            a_copy_yields_to_live_capture_by_time => lifecycle::a_copy_yields_to_live_capture_by_time,
            a_copy_yields_its_session_kind_to_every_other_import => lifecycle::a_copy_yields_its_session_kind_to_every_other_import,
            a_copy_keeps_its_own_rows_and_a_harness_import_never_yields_to_one => lifecycle::a_copy_keeps_its_own_rows_and_a_harness_import_never_yields_to_one,
            a_tombstone_blocks_even_with_an_active_twin => lifecycle::a_tombstone_blocks_even_with_an_active_twin,
            an_imported_memory_reinforces_or_queues => lifecycle::an_imported_memory_reinforces_or_queues,
        );
    };
}

/// The `ColdStorage` registry — a SEPARATE, `archive`-gated suite (its bodies
/// reference `Arc<dyn ColdStorage>`, so they cannot appear in the default-build suite).
#[cfg(all(test, feature = "test-util", feature = "archive"))]
macro_rules! cold_behaviors_into {
    ($factory:expr, [$(#[$attr:meta])*]) => {
        suite_items!($factory, [$(#[$attr])*]
            manifest_insert_list_oldest_first => cold::manifest_insert_list_oldest_first,
            manifest_delete_existing_and_nonexistent => cold::manifest_delete_existing_and_nonexistent,
            manifest_round_trip_fields => cold::manifest_round_trip_fields,
            commit_archive_atomic_rollback => cold::commit_archive_atomic_rollback,
        );
    };
}

// One mod block per backend. Adding a backend = one block; #635 deletes the
// `[#[ignore = …]]` token to turn the postgres arm on (once `PgBackend` is a full
// `StorageBackend` — #633 added only its `SchemaManager` + pool + migrations).
#[cfg(all(test, feature = "test-util"))]
mod sqlite {
    use super::*;
    all_behaviors_into!(factory::SqliteFactory, []);
}

#[cfg(all(test, feature = "test-util", feature = "backend-postgres"))]
mod postgres {
    use super::*;
    all_behaviors_into!(factory::PgFactory, [#[ignore = "#635: PgBackend is not a full StorageBackend until #634 CRUD + #635 SearchIndex"]]);
}

#[cfg(all(test, feature = "test-util", feature = "archive"))]
mod sqlite_cold {
    use super::*;
    cold_behaviors_into!(factory::SqliteFactory, []);
}

#[cfg(all(
    test,
    feature = "test-util",
    feature = "backend-postgres",
    feature = "archive"
))]
mod postgres_cold {
    use super::*;
    cold_behaviors_into!(factory::PgFactory, [#[ignore = "#635: PgBackend is not a full StorageBackend until #634 CRUD + #635 SearchIndex"]]);
}
