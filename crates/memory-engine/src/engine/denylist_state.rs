//! What became of the author denylist at a server's last start (#1356): `status` reads the store and
//! not the server, so the server leaves this record there. It holds counts and a time, never a
//! name nor the file's path.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Result, StorageError};
use crate::types::Timestamp;

use super::MemoryEngine;
use super::embed_queue::open_status_connection;

/// The config key of the record. A snapshot does not carry it: it is about one store's server.
pub const DENYLIST_KEY: &str = "denylist_at_start";

/// What a list gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DenylistState {
    /// The names in effect, and those ignored because they are shorter than 4 bytes.
    Names { in_effect: usize, ignored: usize },
    /// A list without a name: an explicit "none".
    Empty,
    /// No list was named.
    NotSet,
    /// A list was named and could not be read: the built-in rules apply alone.
    Unreadable,
}

impl DenylistState {
    /// The state of a list that was read.
    ///
    /// # Examples
    ///
    /// ```
    /// use memory_engine::DenylistState;
    ///
    /// let list = ["a-host-name".to_owned(), "Bob".to_owned()];
    /// assert_eq!(DenylistState::of(&list), DenylistState::Names { in_effect: 1, ignored: 1 });
    /// assert_eq!(DenylistState::of(&[]), DenylistState::Empty);
    /// ```
    #[must_use]
    pub fn of(literals: &[String]) -> Self {
        if literals.is_empty() {
            return Self::Empty;
        }
        let in_effect = literals
            .iter()
            .filter(|l| l.len() >= crate::redact::DENYLIST_MIN_LEN)
            .count();
        Self::Names {
            in_effect,
            ignored: literals.len() - in_effect,
        }
    }
}

/// The record: the state and when the server started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DenylistAtStart {
    #[serde(flatten)]
    pub denylist: DenylistState,
    pub started_at: Timestamp,
}

impl MemoryEngine {
    /// Leave `record` in the store, in place of the one of the start before.
    ///
    /// # Errors
    ///
    /// `MemoryError::ReadOnly` on a read-only engine; `MemoryError::Storage` on a write failure.
    pub async fn record_denylist_state(&self, record: &DenylistAtStart) -> Result<()> {
        self.ensure_open()?;
        self.ensure_writable()?;
        let value = serde_json::to_string(record)?;
        self.storage.set_config(DENYLIST_KEY, &value).await
    }
}

/// Read the record through one read-only connection, like
/// [`read_redaction_counts`](crate::read_redaction_counts); `None` when no server has left one.
///
/// # Errors
///
/// Returns `MemoryError::Storage` if the file cannot be opened read-only,
/// `MemoryError::Serialization` if the record is not one, and `MemoryError::Migration` if its schema
/// version is not this binary's.
///
/// # Examples
///
/// ```
/// use memory_engine::{DenylistAtStart, DenylistState, MemoryEngine};
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let dir = tempfile::tempdir().unwrap();
/// let db = dir.path().join("memory.db");
/// let mut engine = MemoryEngine::builder(4).path(&db).build()?;
/// assert_eq!(memory_engine::read_denylist_state(&db)?, None);
/// let record = DenylistAtStart {
///     denylist: DenylistState::NotSet,
///     started_at: memory_engine::types::Timestamp::now(),
/// };
/// engine.record_denylist_state(&record).await?;
/// engine.close().await?;
/// assert_eq!(memory_engine::read_denylist_state(&db)?, Some(record));
/// # Ok::<(), memory_engine::MemoryError>(())
/// # }).unwrap();
/// ```
pub fn read_denylist_state(db: &Path) -> Result<Option<DenylistAtStart>> {
    let conn = open_status_connection(db)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;
    crate::store::schema::validate_schema_version(&tx)?;
    let value = crate::store::schema::get_config(&tx, DENYLIST_KEY)?;
    Ok(value.map(|v| serde_json::from_str(&v)).transpose()?)
}
