//! A project's memory files kept in step with the store (#1432): one sending of a whole folder,
//! applied in one transaction, and what the store knows of each machine's folders.

use std::collections::BTreeMap;

use me_types::error::{Result, StorageError};
use me_types::types::lifecycle::{FolderApplied, FolderInStep, FolderWrite, MachineFolders};
use me_types::types::{MEMORY_DIR, MEMORY_FILE, NewEdge, NewFact, RelationType};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};

use super::edges::EdgeStore;
use super::events::EventStore;
use super::facts::{FactStore, fact_type_to_str};
use super::schema::{get_config, set_config};
use super::scopes::ScopeStore;
use super::upcaster::UpcasterRegistry;
use super::{classify, embed_queue, tombstones};

/// The `config` key of a machine's [`MachineFolders`] is this and the machine's name.
const PREFIX: &str = "memory_folders.";

/// A current memory of a file: what the store holds of it.
struct Held {
    id: i64,
    text: String,
    kind: String,
    metadata: Value,
}

/// What one file name has on both sides: the memories its files make, and those the store holds.
#[derive(Default)]
struct Named<'a> {
    sent: Vec<(&'a NewFact, u64)>,
    held: Vec<Held>,
    /// A file of this name could not be stored, so what the store holds of it stays.
    refused: bool,
}

/// What a sending asks of the store, before anything is written.
#[derive(Default)]
struct Changes<'a> {
    /// Memories to store.
    new: Vec<&'a NewFact>,
    /// The secrets that redaction took out of `new`.
    redacted: u64,
    /// Memories that one of `new` takes the place of, each with that one's position.
    replaced: Vec<(usize, i64)>,
    /// Memories that no file accounts for.
    gone: Vec<i64>,
    /// Memories of the one-time import that a file still says, which get its marks.
    marked: Vec<(i64, &'a NewFact)>,
}

/// See [`me_storage::lifecycle::Lifecycle::sync_memory_folder`].
pub(crate) fn sync(
    conn: &Connection,
    registry: &UpcasterRegistry,
    embed_dim: usize,
    folder: &FolderWrite,
) -> Result<FolderApplied> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(classify)?;
    let mut known = read_machine(&tx, &folder.machine)?;
    let scopes = ScopeStore::new(&tx);
    let home = scopes.ensure_path(&folder.home)?;
    // A client's clock that runs ahead would hold back every later sending.
    let sent_at = folder.sent_at.min(folder.received_at);
    let last = known.folders.get(&folder.folder);
    if last.is_some_and(|last| sent_at < last.sent_at) {
        return Ok(FolderApplied {
            stale: true,
            ..FolderApplied::default()
        });
    }
    let moved = match last {
        Some(last) if last.home != home => bring_along(&tx, last.home, home, folder)?,
        _ => 0,
    };
    let Some(files) = &folder.files else {
        known.too_large += 1;
        let mut applied = FolderApplied {
            moved,
            chain: scopes.chain(home)?,
            ..FolderApplied::default()
        };
        let entry = known.folders.entry(folder.folder.clone());
        let in_step = entry.or_insert(FolderInStep {
            home,
            sent_at,
            files: 0,
            refused: 0,
        });
        (in_step.home, in_step.sent_at) = (home, sent_at);
        let none = Changes::default();
        write(&tx, registry, embed_dim, folder, home, &none, &mut applied)?;
        write_machine(&tx, &folder.machine, &known)?;
        tx.commit().map_err(classify)?;
        return Ok(applied);
    };

    let mut names: BTreeMap<String, Named<'_>> = BTreeMap::new();
    let (mut in_step, mut refused) = (0, 0);
    for file in files {
        let name = names.entry(file.file.clone()).or_default();
        match &file.memory {
            Some(fact) if !tombstones::blocks(&tx, &fact.content)? => {
                name.sent.push((fact, file.redacted));
                in_step += 1;
            }
            _ => {
                name.refused = true;
                refused += 1;
            }
        }
    }
    for (name, memory) in held(&tx, home, folder)? {
        names.entry(name).or_default().held.push(memory);
    }
    let changes = compare(names, folder.names);
    let mut applied = FolderApplied {
        stale: false,
        stored: changes.new.len(),
        replaced: changes.replaced.len(),
        set_aside: changes.gone.len(),
        refused,
        moved,
        redacted: changes.redacted,
        expired: Vec::new(),
        chain: scopes.chain(home)?,
    };
    write(
        &tx,
        registry,
        embed_dim,
        folder,
        home,
        &changes,
        &mut applied,
    )?;
    known.replaced += applied.replaced as u64;
    known.set_aside += applied.set_aside as u64;
    let in_step = FolderInStep {
        home,
        sent_at,
        files: in_step,
        refused,
    };
    known.folders.insert(folder.folder.clone(), in_step);
    write_machine(&tx, &folder.machine, &known)?;
    tx.commit().map_err(classify)?;
    Ok(applied)
}

/// A memory that one of its files still says stays; what is left on both sides is a change.
fn compare<'a>(names: BTreeMap<String, Named<'a>>, own: &[&str]) -> Changes<'a> {
    let mut changes = Changes::default();
    for mut name in names.into_values() {
        let first = changes.new.len();
        for (fact, redacted) in name.sent {
            let Some(at) = name.held.iter().position(|held| says(held, fact, own)) else {
                changes.new.push(fact);
                changes.redacted += redacted;
                continue;
            };
            let kept = name.held.swap_remove(at);
            if kept.metadata["source"] != fact.metadata["source"] {
                changes.marked.push((kept.id, fact));
            }
        }
        let left = name.held.iter().map(|held| held.id);
        if name.refused {
            continue;
        }
        if changes.new.len() > first {
            changes.replaced.extend(left.map(|id| (first, id)));
        } else {
            changes.gone.extend(left);
        }
    }
    changes
}

/// Write `changes` and the event that records them; nothing when there is none to record.
fn write(
    tx: &Transaction<'_>,
    registry: &UpcasterRegistry,
    embed_dim: usize,
    folder: &FolderWrite,
    home: i64,
    changes: &Changes<'_>,
    applied: &mut FolderApplied,
) -> Result<()> {
    let store = FactStore::new(tx, embed_dim);
    let now = folder.received_at;
    for (id, fact) in &changes.marked {
        let marks = json!({ "source": fact.metadata["source"], "folder": folder.folder });
        store.merge_metadata(*id, &marks)?;
    }
    if applied.stored + applied.replaced + applied.set_aside + applied.moved == 0 {
        return Ok(());
    }
    let mut event = folder.event.clone();
    event.scope_id = home;
    if let Some(payload) = event.payload.as_object_mut() {
        payload.insert("stored".into(), applied.stored.into());
        payload.insert("replaced".into(), applied.replaced.into());
        payload.insert("set_aside".into(), applied.set_aside.into());
        payload.insert("moved".into(), applied.moved.into());
        payload.insert("refused".into(), applied.refused.into());
    }
    let event = EventStore::new(tx, registry).insert(&event)?;
    let replaced = changes.replaced.iter().map(|&(_, id)| id);
    for id in replaced.chain(changes.gone.iter().copied()) {
        store.expire(id, now)?;
        applied.expired.push(id);
    }
    let mut stored = Vec::with_capacity(changes.new.len());
    for &fact in &changes.new {
        let mut fact = fact.clone();
        fact.scope_id = home;
        fact.source_event_id = Some(event);
        stored.push(embed_queue::queue(tx, &fact, embed_dim, now)?);
    }
    for &(at, old) in &changes.replaced {
        EdgeStore::new(tx).insert(&NewEdge {
            source_fact_id: stored[at],
            target_fact_id: old,
            relation_type: RelationType::Supersedes,
            weight: 1.0,
            t_created: now,
            t_expired: None,
            scope_id: home,
        })?;
    }
    Ok(())
}

/// Whether `held` is what the file of `fact` says: the same text, type and description. Marks that
/// others left on the memory do not count.
fn says(held: &Held, fact: &NewFact, names: &[&str]) -> bool {
    held.text == fact.content
        && held.kind == fact_type_to_str(&fact.fact_type)
        && names
            .iter()
            .all(|&name| name == "source" || held.metadata.get(name) == fact.metadata.get(name))
}

/// The current memories of `folder`'s files in the scope `home`, by file name, in ID order.
fn held(tx: &Transaction<'_>, home: i64, folder: &FolderWrite) -> Result<Vec<(String, Held)>> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT json_extract(metadata, '$.file'), id, content, fact_type, metadata
               FROM facts
              WHERE scope_id = ?1 AND t_expired IS NULL
                AND json_extract(metadata, '$.\"source\"') IN (?2, ?3)
                AND json_extract(metadata, '$.machine') = ?4
                AND coalesce(json_extract(metadata, '$.folder'), ?5) = ?5
                AND json_type(metadata, '$.file') = 'text'
              ORDER BY id",
        )
        .map_err(classify)?;
    let rows = stmt
        .query_map(
            params![home, MEMORY_FILE, MEMORY_DIR, folder.machine, folder.folder],
            |r| {
                Ok((
                    r.get(0)?,
                    (r.get(1)?, r.get(2)?, r.get(3)?),
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .map_err(classify)?;
    rows.map(|row| {
        let (name, (id, text, kind), metadata) = row.map_err(classify)?;
        let metadata = serde_json::from_str(&metadata).map_err(StorageError::backend)?;
        Ok((
            name,
            Held {
                id,
                text,
                kind,
                metadata,
            },
        ))
    })
    .collect()
}

/// Move the current memories of `folder` from the scope `from` to the scope `to`; how many.
fn bring_along(tx: &Transaction<'_>, from: i64, to: i64, folder: &FolderWrite) -> Result<usize> {
    Ok(tx
        .execute(
            "UPDATE facts SET scope_id = ?2
              WHERE scope_id = ?1 AND t_expired IS NULL
                AND json_extract(metadata, '$.\"source\"') = ?3
                AND json_extract(metadata, '$.machine') = ?4
                AND json_extract(metadata, '$.folder') = ?5",
            params![from, to, MEMORY_FILE, folder.machine, folder.folder],
        )
        .map_err(classify)?)
}

fn read_machine(conn: &Connection, machine: &str) -> Result<MachineFolders> {
    get_config(conn, &format!("{PREFIX}{machine}"))?
        .map_or_else(|| Ok(MachineFolders::default()), |text| parse(&text))
}

fn parse(text: &str) -> Result<MachineFolders> {
    serde_json::from_str(text).map_err(|e| StorageError::backend(e).into())
}

fn write_machine(tx: &Transaction<'_>, machine: &str, known: &MachineFolders) -> Result<()> {
    let text = serde_json::to_string(known).map_err(StorageError::backend)?;
    set_config(tx, &format!("{PREFIX}{machine}"), &text)
}

/// Count the end of a session of `machine` that had no project, which sends no folder.
///
/// # Errors
///
/// `MemoryError::Storage` on SQL failure.
pub(crate) fn count_end_without_project(tx: &Transaction<'_>, machine: &str) -> Result<()> {
    let mut known = read_machine(tx, machine)?;
    known.ends_without_project += 1;
    write_machine(tx, machine, &known)
}

/// What the store knows of every machine's folders, by machine.
///
/// # Errors
///
/// `MemoryError::Storage` on SQL failure or a record that cannot be read.
pub fn read(conn: &Connection) -> Result<BTreeMap<String, MachineFolders>> {
    let mut stmt = conn
        .prepare("SELECT substr(key, ?2), value FROM config WHERE substr(key, 1, ?2 - 1) = ?1")
        .map_err(classify)?;
    let start = i64::try_from(PREFIX.len() + 1).map_err(StorageError::backend)?;
    let rows = stmt
        .query_map(params![PREFIX, start], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(classify)?;
    rows.map(|row| {
        let (machine, text) = row.map_err(classify)?;
        Ok((machine, parse(&text)?))
    })
    .collect()
}

/// Forget what is known of `machine`'s folders, for an erase of that machine.
///
/// # Errors
///
/// `MemoryError::Storage` on SQL failure.
pub(crate) fn forget_machine(conn: &Connection, machine: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM config WHERE key = ?1",
        params![format!("{PREFIX}{machine}")],
    )
    .map_err(classify)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use me_types::types::{Duration, EventType, FactType, NewEvent, Timestamp};

    use super::*;
    use crate::test_util::{setup_memory_db, tables};
    use me_types::types::lifecycle::FileWrite;

    const HOME: &str = "user:alice/project:p";
    const NAMES: &[&str] = &[
        "source",
        "file",
        "name",
        "description",
        "memory_type",
        "route",
    ];

    fn at(minutes: i64) -> Timestamp {
        Timestamp::from_ymd_hms(2027, 1, 2, 9, 0, 0).unwrap() + Duration::minutes(minutes)
    }

    fn memory(file: &str, text: &str, machine: &str, source: &str) -> NewFact {
        NewFact::builder(text, Vec::new(), FactType::Semantic)
            .t_created(at(0))
            .metadata(json!({ "source": source, "file": file, "machine": machine }))
            .build()
    }

    fn event() -> NewEvent {
        NewEvent {
            timestamp: at(0),
            event_type: EventType::SystemEvent,
            payload: json!({}),
            source: MEMORY_FILE.into(),
            session_id: None,
            scope_id: 1,
            origin_node_id: "lifecycle".into(),
            sequence_id: 0,
            created_at: None,
        }
    }

    /// A file's memory as a sending of the folder `main` holds it.
    fn sent(file: &str, text: &str, machine: &str) -> NewFact {
        let mut fact = memory(file, text, machine, MEMORY_FILE);
        fact.metadata["folder"] = json!("main");
        fact
    }

    /// One sending by `laptop`, read `minutes` after nine; a file without a text is refused.
    fn folder(minutes: i64, files: &[(&str, Option<&str>)]) -> FolderWrite {
        FolderWrite {
            machine: "laptop".into(),
            folder: "main".into(),
            home: HOME.into(),
            sent_at: at(minutes),
            received_at: at(minutes),
            event: event(),
            names: NAMES,
            files: Some(
                files
                    .iter()
                    .map(|(file, text)| FileWrite {
                        file: (*file).into(),
                        memory: text.map(|text| sent(file, text, "laptop")),
                        redacted: 0,
                    })
                    .collect(),
            ),
        }
    }

    fn send(conn: &Connection, folder: &FolderWrite) -> FolderApplied {
        sync(conn, &UpcasterRegistry::new(), 4, folder).unwrap()
    }

    /// Store `fact` in `home` as the one-time import or another writer left it.
    fn seed(conn: &Connection, home: &str, mut fact: NewFact) -> i64 {
        fact.scope_id = ScopeStore::new(conn).ensure_path(home).unwrap();
        embed_queue::insert_deferred(conn, &fact, 4, at(-60)).unwrap()
    }

    /// The active memories as `(file, text, source, machine)`, in ID order.
    fn current(conn: &Connection) -> Vec<(String, String, String, String)> {
        conn.prepare(
            "SELECT metadata ->> '$.file', content, metadata ->> '$.source',
                    metadata ->> '$.machine'
               FROM facts WHERE t_expired IS NULL ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(std::result::Result::unwrap)
        .collect()
    }

    fn texts(conn: &Connection) -> Vec<(String, String)> {
        current(conn).into_iter().map(|(f, t, ..)| (f, t)).collect()
    }

    fn pair(file: &str, text: &str) -> (String, String) {
        (file.into(), text.into())
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn new_files_are_stored_and_wait_for_their_vector() {
        let conn = setup_memory_db();
        let done = send(
            &conn,
            &folder(0, &[("a.md", Some("one")), ("b.md", Some("two"))]),
        );
        assert_eq!((done.stored, done.replaced, done.set_aside), (2, 0, 0));
        assert_eq!(texts(&conn), [pair("a.md", "one"), pair("b.md", "two")]);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM embed_queue"), 2);
        assert_eq!(
            done.chain.len(),
            2,
            "the Home's own nodes: {:?}",
            done.chain
        );
        let recorded = "SELECT COUNT(*) FROM facts f JOIN events e ON e.id = f.source_event_id
                         WHERE e.scope_id = f.scope_id AND e.payload ->> '$.stored' = 2";
        assert_eq!(count(&conn, recorded), 2, "one event records the sending");
    }

    #[test]
    fn a_changed_file_takes_the_place_of_its_earlier_text() {
        let conn = setup_memory_db();
        send(
            &conn,
            &folder(0, &[("a.md", Some("one")), ("b.md", Some("two"))]),
        );
        let done = send(
            &conn,
            &folder(1, &[("a.md", Some("one, now")), ("b.md", Some("two"))]),
        );
        assert_eq!((done.stored, done.replaced, done.set_aside), (1, 1, 0));
        assert_eq!(done.expired, [1]);
        assert_eq!(
            texts(&conn),
            [pair("b.md", "two"), pair("a.md", "one, now")]
        );
        let edge = "SELECT COUNT(*) FROM edges WHERE source_fact_id = 3 AND target_fact_id = 1
                     AND relation_type = 'supersedes' AND t_expired IS NULL";
        assert_eq!(count(&conn, edge), 1);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM facts"),
            3,
            "the earlier text stays"
        );
    }

    #[test]
    fn the_same_folder_again_writes_no_memory_and_no_event() {
        let conn = setup_memory_db();
        send(&conn, &folder(0, &[("a.md", Some("one"))]));
        let before = tables(&conn);
        let done = send(&conn, &folder(1, &[("a.md", Some("one"))]));
        assert_eq!((done.stored, done.replaced, done.set_aside), (0, 0, 0));
        let changed: Vec<String> = tables(&conn)
            .into_iter()
            .zip(before)
            .filter(|(now, then)| now != then && now.0 != "sqlite_sequence")
            .map(|(now, _)| now.0)
            .collect();
        assert_eq!(changed, ["config"], "the time of the last sending");
    }

    #[test]
    fn a_file_that_is_gone_is_set_aside_and_the_last_one_too() {
        let conn = setup_memory_db();
        send(
            &conn,
            &folder(0, &[("a.md", Some("one")), ("b.md", Some("two"))]),
        );
        let done = send(&conn, &folder(1, &[("b.md", Some("two"))]));
        assert_eq!((done.stored, done.replaced, done.set_aside), (0, 0, 1));
        assert_eq!(texts(&conn), [pair("b.md", "two")]);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM edges"), 0);
        send(&conn, &folder(2, &[]));
        assert_eq!(texts(&conn), []);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM facts"),
            2,
            "nothing is deleted"
        );
    }

    #[test]
    fn a_renamed_file_is_one_set_aside_and_one_new() {
        let conn = setup_memory_db();
        send(&conn, &folder(0, &[("a.md", Some("one"))]));
        let done = send(&conn, &folder(1, &[("z.md", Some("one"))]));
        assert_eq!((done.stored, done.replaced, done.set_aside), (1, 0, 1));
        assert_eq!(texts(&conn), [pair("z.md", "one")]);
    }

    #[test]
    fn a_text_that_comes_back_is_a_change_like_any_other() {
        let conn = setup_memory_db();
        for (minute, text) in [(0, "one"), (1, "two"), (2, "one")] {
            send(&conn, &folder(minute, &[("a.md", Some(text))]));
        }
        assert_eq!(texts(&conn), [pair("a.md", "one")]);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM facts"), 3);
    }

    #[test]
    fn an_unchanged_import_gets_the_new_mark_and_keeps_its_row() {
        let conn = setup_memory_db();
        let old = seed(&conn, HOME, memory("a.md", "one", "laptop", MEMORY_DIR));
        FactStore::new(&conn, 4)
            .merge_metadata(old, &json!({ "dream_cycle": "v1" }))
            .unwrap();
        let done = send(&conn, &folder(0, &[("a.md", Some("one"))]));
        assert_eq!((done.stored, done.replaced, done.set_aside), (0, 0, 0));
        let fact = FactStore::new(&conn, 4).get(old).unwrap();
        assert_eq!(fact.metadata["source"], MEMORY_FILE);
        assert_eq!(fact.metadata["dream_cycle"], "v1", "another's mark stays");
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM facts"), 1);
    }

    #[test]
    fn another_description_of_the_same_text_is_a_change() {
        let conn = setup_memory_db();
        send(&conn, &folder(0, &[("a.md", Some("one"))]));
        let mut described = folder(1, &[("a.md", Some("one"))]);
        let files = described.files.as_mut().unwrap();
        files[0].memory.as_mut().unwrap().metadata["description"] = json!("new");
        assert_eq!(send(&conn, &described).replaced, 1);
        // And without it again: a name that is gone is a difference too.
        assert_eq!(
            send(&conn, &folder(2, &[("a.md", Some("one"))])).replaced,
            1
        );
        let mut typed = folder(3, &[("a.md", Some("one"))]);
        typed.files.as_mut().unwrap()[0]
            .memory
            .as_mut()
            .unwrap()
            .fact_type = FactType::Procedural;
        assert_eq!(send(&conn, &typed).replaced, 1);
    }

    #[test]
    fn two_old_imports_of_one_name_leave_one_current_memory() {
        let conn = setup_memory_db();
        seed(&conn, HOME, memory("a.md", "older", "laptop", MEMORY_DIR));
        seed(&conn, HOME, memory("a.md", "one", "laptop", MEMORY_DIR));
        let done = send(&conn, &folder(0, &[("a.md", Some("one"))]));
        assert_eq!((done.stored, done.set_aside), (0, 1));
        assert_eq!(texts(&conn), [pair("a.md", "one")]);

        let conn = setup_memory_db();
        seed(&conn, HOME, memory("a.md", "oldest", "laptop", MEMORY_DIR));
        seed(&conn, HOME, memory("a.md", "older", "laptop", MEMORY_DIR));
        let done = send(&conn, &folder(0, &[("a.md", Some("one"))]));
        assert_eq!((done.stored, done.replaced, done.set_aside), (1, 2, 0));
        assert_eq!(texts(&conn), [pair("a.md", "one")]);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM edges"), 2);
    }

    #[test]
    fn each_machine_keeps_its_own_memory_of_one_text() {
        let conn = setup_memory_db();
        send(&conn, &folder(0, &[("a.md", Some("one"))]));
        let mut other = folder(0, &[("a.md", Some("one"))]);
        other.machine = "desktop".into();
        other.files.as_mut().unwrap()[0].memory = Some(sent("a.md", "one", "desktop"));
        assert_eq!(send(&conn, &other).stored, 1);
        assert_eq!(current(&conn).len(), 2);
        send(&conn, &folder(1, &[]));
        let left = current(&conn);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].3, "desktop");
    }

    /// Two checkouts of one repository on one machine: neither sets the other's files aside.
    #[test]
    fn two_folders_of_one_project_stay_apart() {
        let conn = setup_memory_db();
        seed(&conn, HOME, memory("a.md", "one", "laptop", MEMORY_DIR));
        send(&conn, &folder(5, &[("a.md", Some("one"))]));
        let mut clone = folder(0, &[("a.md", Some("one")), ("b.md", Some("two"))]);
        clone.folder = "clone".into();
        for file in clone.files.as_mut().unwrap() {
            file.memory.as_mut().unwrap().metadata["folder"] = json!("clone");
        }
        let done = send(&conn, &clone);
        assert!(!done.stale, "the order is one folder's");
        assert_eq!((done.stored, done.replaced, done.set_aside), (2, 0, 0));
        clone.sent_at = at(6);
        clone.received_at = at(6);
        clone.files = Some(Vec::new());
        assert_eq!(send(&conn, &clone).set_aside, 2);
        assert_eq!(texts(&conn), [pair("a.md", "one")]);
        assert_eq!(read(&conn).unwrap()["laptop"].folders.len(), 2);
    }

    /// The active memories as `project text`, in ID order.
    fn placed(conn: &Connection) -> Vec<String> {
        conn.prepare(
            "SELECT s.label || ' ' || f.content FROM facts f JOIN scopes s ON s.id = f.scope_id
              WHERE f.t_expired IS NULL ORDER BY f.id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(std::result::Result::unwrap)
        .collect()
    }

    /// A repository that gets a remote is another project: its memories go there with the folder,
    /// those of a file that is refused just then too, and nobody else's.
    #[test]
    fn a_folder_that_changes_its_project_takes_its_memories_along() {
        let conn = setup_memory_db();
        send(
            &conn,
            &folder(0, &[("a.md", Some("one")), ("b.md", Some("two"))]),
        );
        let mut clone = folder(0, &[("a.md", Some("the other checkout's"))]);
        clone.folder = "clone".into();
        clone.files.as_mut().unwrap()[0]
            .memory
            .as_mut()
            .unwrap()
            .metadata["folder"] = json!("clone");
        send(&conn, &clone);
        let mut moved = folder(1, &[("a.md", Some("one")), ("b.md", None)]);
        moved.home = "user:alice/project:q".into();
        let done = send(&conn, &moved);
        assert_eq!((done.stored, done.set_aside, done.moved), (0, 0, 2));
        let all = [
            "project:q one",
            "project:q two",
            "project:p the other checkout's",
        ];
        assert_eq!(placed(&conn), all);
        let recorded = "SELECT COUNT(*) FROM events WHERE payload ->> '$.moved' = 2";
        assert_eq!(count(&conn, recorded), 1);
        // An older sending for the earlier project does not bring them back.
        assert!(send(&conn, &folder(0, &[("a.md", Some("one"))])).stale);
        assert_eq!(placed(&conn), all);
        // A folder that became too large goes along as well.
        let mut large = folder(2, &[]);
        large.files = None;
        assert_eq!(send(&conn, &large).moved, 2);
        assert_eq!(placed(&conn)[0], "project:p one");
        // And it counts in the order: a sending between the two comes too late.
        moved.sent_at = at(1) + Duration::seconds(30);
        assert!(send(&conn, &moved).stale);
        // So does one that is the first of its folder.
        large.folder = "new".into();
        send(&conn, &large);
        moved.folder = "new".into();
        assert!(send(&conn, &moved).stale);
        assert_eq!(read(&conn).unwrap()["laptop"].folders.len(), 3);
    }

    /// Only what is stored counts as redacted, however often the folder is sent.
    #[test]
    fn the_secrets_of_a_stored_file_are_counted_once() {
        let conn = setup_memory_db();
        let mut first = folder(0, &[("a.md", Some("one")), ("b.md", Some("two"))]);
        first.files.as_mut().unwrap()[0].redacted = 3;
        assert_eq!(send(&conn, &first).redacted, 3);
        let mut second = folder(1, &[("a.md", Some("one")), ("b.md", Some("two, now"))]);
        second.files.as_mut().unwrap()[0].redacted = 3;
        assert_eq!(send(&conn, &second).redacted, 0);
    }

    #[test]
    fn nothing_else_of_the_store_is_touched() {
        let conn = setup_memory_db();
        seed(
            &conn,
            "user:alice/project:q",
            memory("a.md", "another project", "laptop", MEMORY_FILE),
        );
        seed(
            &conn,
            "user:alice",
            memory("a.md", "the user level", "laptop", MEMORY_DIR),
        );
        seed(
            &conn,
            HOME,
            memory("a.md", "another machine", "desktop", MEMORY_DIR),
        );
        seed(
            &conn,
            HOME,
            memory("a.md", "an older tool's record", "laptop", "claude-mem"),
        );
        let mut remembered = memory("a.md", "remembered", "laptop", "");
        remembered.metadata = json!({ "machine": "laptop", "file": "a.md" });
        seed(&conn, HOME, remembered);
        let done = send(&conn, &folder(0, &[]));
        assert_eq!(done.set_aside, 0);
        assert_eq!(
            count(&conn, "SELECT COUNT(*) FROM facts WHERE t_expired IS NULL"),
            5
        );
    }

    #[test]
    fn a_refused_file_keeps_its_earlier_memory_and_the_others_go_on() {
        let conn = setup_memory_db();
        send(
            &conn,
            &folder(0, &[("a.md", Some("one")), ("b.md", Some("two"))]),
        );
        let done = send(
            &conn,
            &folder(1, &[("a.md", None), ("b.md", Some("two, now"))]),
        );
        assert_eq!(
            (done.stored, done.replaced, done.set_aside, done.refused),
            (1, 1, 0, 1)
        );
        assert_eq!(
            texts(&conn),
            [pair("a.md", "one"), pair("b.md", "two, now")]
        );
    }

    /// Two names that redaction makes one, the one file refused: the other is no new memory each time.
    #[test]
    fn a_refused_file_beside_one_of_its_name_repeats_nothing() {
        let conn = setup_memory_db();
        for minute in 0..3 {
            send(
                &conn,
                &folder(minute, &[("a.md", None), ("a.md", Some("one"))]),
            );
        }
        assert_eq!(texts(&conn), [pair("a.md", "one")]);
    }

    #[test]
    fn a_forgotten_text_does_not_come_back() {
        let conn = setup_memory_db();
        send(&conn, &folder(0, &[("a.md", Some("one"))]));
        conn.execute(
            "INSERT INTO fact_tombstones (content_hash, reason, forgotten_at)
             VALUES (?1, 'r', ?2)",
            params![super::super::facts::content_hash("two"), at(0).to_rfc3339()],
        )
        .unwrap();
        let done = send(&conn, &folder(1, &[("a.md", Some("two"))]));
        assert_eq!((done.stored, done.refused), (0, 1));
        assert_eq!(texts(&conn), [pair("a.md", "one")]);
    }

    #[test]
    fn an_older_sending_does_nothing() {
        let conn = setup_memory_db();
        send(&conn, &folder(5, &[("a.md", Some("new"))]));
        let before = tables(&conn);
        let done = send(&conn, &folder(4, &[("a.md", Some("old"))]));
        assert!(done.stale);
        assert_eq!(tables(&conn), before);
        let mut other = folder(4, &[("a.md", Some("old"))]);
        other.folder = "clone".into();
        assert!(!send(&conn, &other).stale, "the order is one folder's");
    }

    #[test]
    fn a_clock_running_ahead_holds_nothing_back() {
        let conn = setup_memory_db();
        let mut ahead = folder(0, &[("a.md", Some("one"))]);
        ahead.sent_at = at(600);
        send(&conn, &ahead);
        assert!(!send(&conn, &folder(1, &[("a.md", Some("two"))])).stale);
        assert_eq!(texts(&conn), [pair("a.md", "two")]);
    }

    #[test]
    fn an_error_in_the_middle_writes_nothing() {
        let conn = setup_memory_db();
        send(&conn, &folder(0, &[("a.md", Some("one"))]));
        conn.execute_batch(
            "CREATE TRIGGER no_edge BEFORE INSERT ON edges BEGIN SELECT RAISE(ABORT, 'no'); END",
        )
        .unwrap();
        let before = tables(&conn);
        let sent = folder(1, &[("b.md", Some("two")), ("a.md", Some("one, now"))]);
        assert!(sync(&conn, &UpcasterRegistry::new(), 4, &sent).is_err());
        assert_eq!(tables(&conn), before);
    }

    #[test]
    fn what_the_store_knows_of_a_machine() {
        let conn = setup_memory_db();
        send(
            &conn,
            &folder(0, &[("a.md", Some("one")), ("b.md", Some("two"))]),
        );
        send(
            &conn,
            &folder(1, &[("a.md", Some("one, now")), ("c.md", None)]),
        );
        let mut large = folder(2, &[]);
        large.files = None;
        let done = send(&conn, &large);
        assert_eq!(
            done,
            FolderApplied {
                chain: done.chain.clone(),
                ..Default::default()
            }
        );
        assert_eq!(
            texts(&conn),
            [pair("a.md", "one, now")],
            "nothing is set aside"
        );
        let tx = conn.unchecked_transaction().unwrap();
        count_end_without_project(&tx, "laptop").unwrap();
        count_end_without_project(&tx, "desktop").unwrap();
        tx.commit().unwrap();
        let known = read(&conn).unwrap();
        assert_eq!(known.keys().collect::<Vec<_>>(), ["desktop", "laptop"]);
        let laptop = &known["laptop"];
        let in_step = laptop.folders.values().next().unwrap();
        assert_eq!(
            (in_step.sent_at, in_step.files, in_step.refused),
            (at(2), 1, 1)
        );
        assert_eq!((laptop.replaced, laptop.set_aside), (1, 1));
        assert_eq!((laptop.too_large, laptop.ends_without_project), (1, 1));
        forget_machine(&conn, "laptop").unwrap();
        assert_eq!(read(&conn).unwrap().len(), 1);
    }
}
