use crate::types::Timestamp;

use crate::error::Result;
use crate::types::Fact;

use super::{MemoryEngine, apply_surfaced_stamps};

impl MemoryEngine {
    // --- Public API: Scheduling ---

    /// Returns the active reminders that are due: `t_valid` has come (`t_valid <= now`) and was still
    /// ahead when the fact was recorded (`t_valid > t_created`). A captured or imported memory is
    /// dated by its own past and is none (#1359). Those never surfaced come first, the oldest
    /// `t_valid` first; then the others, the latest first.
    ///
    /// On first return, stamps `surfaced_at` for facts that have not yet been
    /// surfaced. Subsequent calls return the original timestamp. The returned
    /// facts always carry the DB-authoritative `surfaced_at` value.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` if scope resolution, the query, or
    /// surfaced-at stamping fails.
    pub async fn list_due(&self, now: Timestamp, scope: Option<&str>) -> Result<Vec<Fact>> {
        let scope_ids = self.resolve_scope_ids(scope)?;
        // Scheduling contract: ALL due facts, uncapped and unfiltered (#396 made
        // the exclude/limit params optional precisely so this path stays uncapped).
        let mut facts = self
            .storage
            .list_due_facts(now, &scope_ids, &[], None)
            .await?;

        // Stamp surfaced_at for newly-surfaced facts
        let unsurfaced_ids: Vec<i64> = facts
            .iter()
            .filter(|f| f.surfaced_at.is_none())
            .map(|f| f.id)
            .collect();

        if !unsurfaced_ids.is_empty() {
            let stamped = self.stamp_surfaced_facts(&unsurfaced_ids, now).await?;
            apply_surfaced_stamps(facts.iter_mut(), &stamped);
        }

        Ok(facts)
    }

    /// Scheduling hint: when should the consumer next call `list_due()`?
    /// Returns the earliest `t_valid` still ahead among the active facts recorded before it.
    ///
    /// # Errors
    ///
    /// Returns `MemoryError::Storage` if scope resolution or the query fails.
    pub async fn next_due_time(&self, scope: Option<&str>) -> Result<Option<Timestamp>> {
        let scope_ids = self.resolve_scope_ids(scope)?;
        self.storage
            .next_due_time(Timestamp::now(), &scope_ids)
            .await
    }
}
