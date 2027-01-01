//! A project's memory files kept in step with the store (#1432): one sending of a whole folder,
//! read and redacted here, and applied by the store in one transaction.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};

use crate::bootstrap::memory_dir::METADATA_NAMES;
use crate::bootstrap::memory_item;
use crate::error::{ConflictError, MemoryError, Result, StorageError};
use crate::redact;
use crate::types::lifecycle::{FileWrite, FolderApplied, FolderWrite, MachineFolders};
use crate::types::{EventType, MEMORY_FILE, NewEvent, Timestamp};

use super::backfill::memory_fact;
use super::embed_queue::open_status_connection;
use super::{MemoryEngine, spawn_join_err};

/// One machine's memory folder of one project, as its client read it.
#[derive(Debug, Clone)]
pub struct MemoryFolder {
    /// The machine's name.
    pub machine: String,
    /// What tells the folder from another of the same project on that machine, such as a second
    /// checkout's: a hash of its path.
    pub folder: String,
    /// The scope path of the project.
    pub home: String,
    /// The harness that keeps the folder.
    pub harness: String,
    /// The client's version, stored as sent.
    pub client_version: String,
    /// The project facts as decoded, with the resolved key and the rules version.
    pub provenance: Value,
    /// When the client began to read the folder.
    pub sent_at: Timestamp,
    /// When the server received it.
    pub received_at: Timestamp,
    /// Every file of the folder; `None` when it was too large to send.
    pub files: Option<Vec<MemoryFile>>,
}

/// One file of a [`MemoryFolder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFile {
    /// Its name in the folder.
    pub name: String,
    /// When it was last modified.
    pub mtime: Timestamp,
    /// What it holds; `None` for a file whose name no memory can hold, which is refused.
    pub bytes: Option<Vec<u8>>,
}

impl MemoryEngine {
    /// Bring the store in step with a project's memory folder on one machine (#1432).
    ///
    /// `folder` names every file that the folder holds now. Each is read as the one-time import
    /// reads it ([`memory_item`]) and redacted with every rule and the author `denylist`, which
    /// adds to the engine's own; its memory carries the `source`
    /// [`MEMORY_FILE`], so no session start offers it. Then, in one transaction:
    ///
    /// - a file whose text, type and description the store already holds writes nothing;
    /// - any other file's memory is stored and queued for its vector, and the earlier memory of
    ///   that file on that machine expires, with a `supersedes` edge to it;
    /// - the memory of a file that is gone, or that holds no memory any more (an empty body, an
    ///   activity log, the index), expires;
    /// - a file that is not UTF-8, is over the write limit, does not settle under redaction or
    ///   whose text a forget blocks is refused, and its earlier memory stays.
    ///
    /// Memories of the one-time import (`memory-dir`) are such earlier memories; no other
    /// memory, machine or folder is touched. A folder that was in another project takes its
    /// memories along, as when its repository gets another remote. One read before the last sending
    /// applied for it changes nothing. A folder too large to send is
    /// counted, and nothing else happens but for a change of project.
    ///
    /// # Errors
    ///
    /// `MemoryError::ReadOnly` on a read-only engine; `Conflict(Redaction)` when the project's
    /// facts do not settle; `Storage(Unavailable)` when the store cannot take the write now and
    /// the same call can work later; any other storage failure. Nothing is written on these.
    /// `MemoryError::IndexInconsistent` comes after the commit, when the in-memory graph could
    /// not follow: reopening the engine loads it again.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::types::{Duration, Timestamp};
    /// use memory_engine::{MemoryFile, MemoryFolder};
    ///
    /// let engine = memory_engine::MemoryEngine::builder(4).build()?;
    /// let now = Timestamp::now();
    /// let mut folder = MemoryFolder {
    ///     machine: "laptop".into(),
    ///     folder: "0a1b2c".into(),
    ///     home: "user:alice/project:demo".into(),
    ///     harness: "claude-code".into(),
    ///     client_version: "0.6.0".into(),
    ///     provenance: serde_json::json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
    ///     sent_at: now - Duration::seconds(2),
    ///     received_at: now,
    ///     files: Some(vec![MemoryFile {
    ///         name: "tests.md".into(),
    ///         mtime: now,
    ///         bytes: Some(b"Write the test first.".to_vec()),
    ///     }]),
    /// };
    /// assert_eq!(engine.sync_memory_folder(folder.clone(), &[]).await?.stored, 1);
    /// folder.sent_at = now;
    /// folder.files = Some(Vec::new());
    /// assert_eq!(engine.sync_memory_folder(folder, &[]).await?.set_aside, 1);
    /// # Ok::<(), memory_engine::MemoryError>(())
    /// # }).unwrap();
    /// ```
    pub async fn sync_memory_folder(
        &self,
        folder: MemoryFolder,
        denylist: &[String],
    ) -> Result<FolderApplied> {
        self.ensure_open()?;
        self.ensure_writable()?;
        let denylist = self.literals(denylist).into_owned();
        // Redacting a folder of up to 16 MiB is blocking work.
        let (write, found) = tokio::task::spawn_blocking(move || prepare(folder, &denylist))
            .await
            .map_err(spawn_join_err)??;
        // The graph follows one change at a time, as it does for the owner's decisions.
        let _one_at_a_time = self.deciding.lock().await;
        let applied = self.storage.sync_memory_folder(write).await?;
        if applied.stored > 0 {
            self.embed_work.notify_one();
        }
        if applied.stored + applied.expired.len() + applied.moved > 0 {
            self.tally(applied.redacted + found, 0).await;
        }
        me_index::insert_scope_chain(&self.scope_tree, applied.chain.clone());
        for &id in &applied.expired {
            self.reread_edges(id)
                .await
                .map_err(|_| MemoryError::IndexInconsistent {
                    fact_id: id,
                    detail: "the folder is in step; the graph was not read again".into(),
                })?;
        }
        Ok(applied)
    }
}

/// What the store is asked to write, and how many secrets redaction took out of its event.
fn prepare(folder: MemoryFolder, denylist: &[String]) -> Result<(FolderWrite, u64)> {
    let (machine, name, at) = (&folder.machine, &folder.folder, folder.received_at);
    let files = folder
        .files
        .map(|files| {
            let mut writes = Vec::with_capacity(files.len());
            for file in files {
                let Some(mut write) = read(&file, machine, at, denylist)? else {
                    continue;
                };
                if let Some(fact) = &mut write.memory {
                    fact.metadata["folder"] = json!(name);
                }
                writes.push(write);
            }
            Ok::<_, MemoryError>(writes)
        })
        .transpose()?;
    let mut payload = json!({
        "machine": folder.machine,
        "kind": "memory-folder",
        "harness": folder.harness,
        "client_version": folder.client_version,
        redact::PROVENANCE_KEY: folder.provenance,
    });
    let found = redact::scrub_capture_payload(&mut payload, denylist)?;
    let event = NewEvent {
        timestamp: folder.sent_at.min(folder.received_at),
        event_type: EventType::SystemEvent,
        payload,
        source: MEMORY_FILE.to_owned(),
        session_id: None,
        scope_id: 1,
        origin_node_id: "lifecycle".to_owned(),
        sequence_id: 0,
        created_at: Some(folder.received_at),
    };
    let write = FolderWrite {
        machine: folder.machine,
        folder: folder.folder,
        home: folder.home,
        sent_at: folder.sent_at,
        received_at: folder.received_at,
        event,
        names: METADATA_NAMES,
        files,
    };
    Ok((write, found))
}

/// One file as the store takes it; `None` for a file that holds no
/// memory.
fn read(
    file: &MemoryFile,
    machine: &str,
    received_at: Timestamp,
    denylist: &[String],
) -> Result<Option<FileWrite>> {
    // The name as its memory holds it: redacted, like every value of the metadata.
    let mut name = json!({ "file": file.name });
    match redact::scrub_metadata(&mut name, denylist, METADATA_NAMES) {
        Ok(_) | Err(MemoryError::Conflict(ConflictError::Redaction(_))) => {}
        Err(e) => return Err(e),
    }
    let name = name["file"].as_str().unwrap_or_default().to_owned();
    let refused = |why: &'static str| {
        tracing::warn!(
            machine,
            why,
            "a memory file is refused; its earlier memory stays"
        );
        Ok(Some(FileWrite {
            file: name.clone(),
            memory: None,
            redacted: 0,
        }))
    };
    let Some(bytes) = &file.bytes else {
        return refused("a name that is not UTF-8 or holds a control character");
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return refused("not UTF-8");
    };
    let Some(mut item) = memory_item(&file.name, text, file.mtime) else {
        return Ok(None);
    };
    item.metadata["source"] = json!(MEMORY_FILE);
    match memory_fact(item, machine, received_at, denylist)? {
        Ok((fact, redacted)) => Ok(Some(FileWrite {
            file: name.clone(),
            memory: Some(fact),
            redacted,
        })),
        Err(why) => refused(why),
    }
}

/// What the store knows of every machine's memory folders, by machine, read beside a live server.
///
/// # Errors
///
/// Returns `MemoryError::Storage` if the file cannot be opened read-only or a record cannot be
/// read, and `MemoryError::Migration` if its schema version is not this binary's.
///
/// # Examples
///
/// ```
/// # tokio::runtime::Runtime::new().unwrap().block_on(async {
/// let dir = tempfile::tempdir().unwrap();
/// let db = dir.path().join("memory.db");
/// let mut engine = memory_engine::MemoryEngine::builder(4).path(&db).build()?;
/// engine.close().await?;
///
/// assert!(memory_engine::read_memory_folders(&db)?.is_empty());
/// # Ok::<(), memory_engine::MemoryError>(())
/// # }).unwrap();
/// ```
pub fn read_memory_folders(db: &Path) -> Result<BTreeMap<String, MachineFolders>> {
    let conn = open_status_connection(db)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(StorageError::backend)?;
    crate::store::schema::validate_schema_version(&tx)?;
    crate::store::memory_folder::read(&tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Duration;

    fn folder(secs: i64, text: &str) -> MemoryFolder {
        let now = Timestamp::from_ymd_hms(2027, 1, 2, 9, 0, 0).unwrap() + Duration::seconds(secs);
        MemoryFolder {
            machine: "laptop".into(),
            folder: "a1".into(),
            home: "user:alice/project:p".into(),
            harness: "claude-code".into(),
            client_version: "0.6.0".into(),
            provenance: json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
            sent_at: now,
            received_at: now,
            files: Some(vec![MemoryFile {
                name: "a.md".into(),
                mtime: now,
                bytes: Some(text.as_bytes().to_vec()),
            }]),
        }
    }

    /// The graph in memory holds after a sending what a reopened store would load.
    #[tokio::test]
    async fn the_graph_follows_a_replaced_memory() {
        let engine = MemoryEngine::builder(4).build().unwrap();
        for (secs, text) in [(0, "one"), (1, "one, now")] {
            engine
                .sync_memory_folder(folder(secs, text), &[])
                .await
                .unwrap();
        }
        let active = engine.storage.list_active_edges_by_target(1).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(engine.graph.read().neighbors_undirected(1), [2]);
    }
}
