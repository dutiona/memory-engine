//! The import of native `.md` memory files (#551, #1172), end to end over a directory: a file's type
//! and date, redaction, a second run, twins, and the files themselves left as they are.

#![allow(clippy::unwrap_used)] // test/bench code: panic-on-unwrap is the intended failure signal (#725)

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use memory_engine::bootstrap::BootstrapTotals;
use memory_engine::types::FactType;
use memory_engine::{BootstrapConfig, MemoryEngine};

fn config() -> BootstrapConfig {
    BootstrapConfig {
        scope: Some("project:demo".into()),
        ..BootstrapConfig::default()
    }
}

/// Import `dir` with `config`: the sums of its report.
async fn import(engine: &MemoryEngine, dir: &Path, config: &BootstrapConfig) -> BootstrapTotals {
    let report = engine.bootstrap_memory_directory(dir, config).await;
    report.unwrap().totals()
}

/// A planted AWS-access-key literal (matches the `aws-access-key` detector).
const PLANTED_SECRET: &str = "AKIAIOSFODNN7EXAMPLE";

/// Write `name` under `dir` with `contents`; create parent dirs as needed.
fn write_file(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, contents).unwrap();
    path
}

/// Recursively read every file's bytes under `dir` into `out`.
fn walk_bytes(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk_bytes(&path, out);
        } else {
            out.insert(path.clone(), fs::read(&path).unwrap());
        }
    }
}

/// Snapshot every file's raw bytes under `dir` (recursive) for a read-only proof.
fn snapshot_bytes(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    walk_bytes(dir, &mut out);
    out
}

fn build_corpus(root: &Path) {
    write_file(
        root,
        "user_pref.md",
        "---\nname: user-pref\ndescription: editor preference\nmetadata:\n  type: user\n---\nThe user prefers tabs over spaces.\n",
    );
    write_file(
        root,
        "feedback_tdd.md",
        "---\nname: tdd\nmetadata:\n  type: feedback\n---\nAlways write a failing test first.\n",
    );
    // project type + explicit backdate + a planted secret in the body.
    write_file(
        root,
        "project_handoff.md",
        &format!(
            "---\nname: handoff\nvalid_from: 2024-05-01\nmetadata:\n  type: project\n---\nStream B resumes at issue 551. Leaked token {PLANTED_SECRET} must be scrubbed.\n"
        ),
    );
    write_file(
        root,
        "reference_spec.md",
        "---\nname: spec\nmetadata:\n  type: reference\n---\nThe four-layer architecture spec lives in the wiki.\n",
    );
    // The memory directory's index: skipped, never a fact (#1119).
    write_file(root, "MEMORY.md", "# Memory Index\n- pointer to a fact\n");
    // Recursion: a memory in a nested project subdir.
    write_file(
        root,
        "sub/nested.md",
        "---\nmetadata:\n  type: user\n---\nA nested memory fact.\n",
    );
    // A second index at a deeper level: skipped by name, not by location.
    write_file(root, "sub/MEMORY.md", "# Sub index\n- pointer\n");
    // Frontmatter-only stub → empty body → skipped.
    write_file(root, "empty.md", "---\nname: stub\n---\n");
}

#[tokio::test]
async fn memory_dir_import_routes_backdates_redacts_and_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    build_corpus(root);

    let before = snapshot_bytes(root);

    let engine = MemoryEngine::builder(4).build().unwrap();
    // --- First pass ---
    let sums = import(&engine, root, &config()).await;
    assert_eq!(sums.files, 8, "every file is read");
    assert_eq!(
        sums.created, 5,
        "one memory per file with a body, but the indexes"
    );
    assert_eq!(
        sums.unchanged, 3,
        "the frontmatter-only stub and both indexes"
    );
    assert_eq!(sums.reinforced, 0);
    assert_eq!(sums.redacted, 1, "the planted key");

    // --- Redaction: the secret is nowhere in the store ---
    let stored = engine.list_active_facts(None).await.unwrap();
    assert_eq!(stored.len(), 5);
    assert!(
        stored
            .iter()
            .all(|f| f.metadata.get("file").and_then(|v| v.as_str()) != Some("MEMORY.md")),
        "no fact is the index"
    );
    for f in &stored {
        assert!(
            !f.content.contains(PLANTED_SECRET),
            "planted secret leaked into stored fact: {:?}",
            f.content
        );
    }

    // --- Type routing ---
    let count_type = |t: FactType| stored.iter().filter(|f| f.fact_type == t).count();
    assert_eq!(count_type(FactType::Procedural), 1, "feedback → Procedural");
    assert_eq!(count_type(FactType::Episodic), 1, "project → Episodic");
    // user(2) + reference(1) = 3 Semantic.
    assert_eq!(count_type(FactType::Semantic), 3);

    // reference fact carries the KB routing tag.
    let reference = stored
        .iter()
        .find(|f| f.metadata.get("memory_type").and_then(|v| v.as_str()) == Some("reference"))
        .expect("reference fact present");
    assert_eq!(
        reference.metadata.get("route").and_then(|v| v.as_str()),
        Some("knowledge-base"),
        "reference-typed memory tagged for KB relocation"
    );

    // --- Backdating: the project fact uses its frontmatter date (2024) ---
    let project = stored
        .iter()
        .find(|f| f.metadata.get("memory_type").and_then(|v| v.as_str()) == Some("project"))
        .expect("project fact present");
    assert_eq!(
        project.t_created.year(),
        2024,
        "project t_created backdated to valid_from 2024, got {}",
        project.t_created.year()
    );
    // No fact is stamped with a wall-clock (current-year) t_created via mtime:
    // the temp files' mtime IS the current year, so mtime-dated facts
    // legitimately carry the current year — assert only that the
    // explicitly-dated project fact is historical.
    assert!(project.t_created < memory_engine::types::Timestamp::now());

    // --- A second run writes nothing ---
    let again = import(&engine, root, &config()).await;
    assert_eq!((again.events, again.unchanged), (0, 8));
    assert_eq!(again.redacted, 0, "nothing stored, nothing counted");
    assert_eq!(engine.list_active_facts(None).await.unwrap(), stored);

    // --- Sources read-only: every byte unchanged ---
    let after = snapshot_bytes(root);
    assert_eq!(
        before, after,
        "source .md files must be byte-identical after import"
    );
}

#[tokio::test]
async fn filename_encoded_date_backdates_when_no_frontmatter_date() {
    // The real native corpus encodes the authored date in the filename and
    // carries no frontmatter date. Without filename parsing this would fall to
    // mtime (≈ current import time); assert it backdates to the filename's year.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_file(
        root,
        "project_decision_2024_05_01.md",
        "---\nname: decision\nmetadata:\n  type: project\n---\nWe chose option A.\n",
    );

    let engine = MemoryEngine::builder(4).build().unwrap();
    import(&engine, root, &config()).await;

    let stored = engine.list_active_facts(None).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].t_created.year(),
        2024,
        "t_created must come from the filename date (2024), not mtime, got {}",
        stored[0].t_created.year()
    );
}

#[tokio::test]
async fn frontmatter_secret_in_description_is_redacted() {
    // Regression (review BLOCKER): a secret in a frontmatter `description:` must
    // not reach the stored `metadata` column — redaction covers the whole row,
    // not just the body content.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_file(
        root,
        "incident.md",
        &format!(
            "---\nname: incident-note\ndescription: \"leaked key {PLANTED_SECRET}\"\nmetadata:\n  type: project\n---\nThe incident is resolved.\n"
        ),
    );

    let engine = MemoryEngine::builder(4).build().unwrap();
    let sums = import(&engine, root, &config()).await;

    assert_eq!((sums.created, sums.redacted), (1, 1));

    let stored = engine.list_active_facts(None).await.unwrap();
    assert_eq!(stored.len(), 1);
    let meta = &stored[0].metadata;
    assert!(
        !meta.to_string().contains(PLANTED_SECRET),
        "secret leaked into stored metadata: {meta}"
    );
    let desc = meta
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    assert!(
        desc.contains("[REDACTED:"),
        "description value should be scrubbed, got {desc:?}"
    );
}

/// #1024 (decision 6): an import adds what it redacted to the store's total, once.
#[tokio::test]
async fn an_import_adds_its_redactions_to_the_store_total() {
    let tmp = tempfile::tempdir().unwrap();
    let notes = tmp.path().join("notes");
    write_file(
        &notes,
        "incident.md",
        &format!(
            "---\nname: incident-note\ndescription: \"leaked key {PLANTED_SECRET}\"\nmetadata:\n  type: project\n---\nThe key {PLANTED_SECRET} is rotated.\n"
        ),
    );
    let db = tmp.path().join("memory.db");
    let mut engine = MemoryEngine::builder(4).path(&db).build().unwrap();
    assert_eq!(import(&engine, &notes, &config()).await.redacted, 2);
    assert_eq!(import(&engine, &notes, &config()).await.redacted, 0);
    engine.close().await.unwrap();
    let counted = memory_engine::read_redaction_counts(&db).unwrap();
    assert_eq!(counted.redacted, 2);
}

const NOTE: &str = "Keep the public API small.\n";

/// A store that an older release filled holds the file's text without a receipt: it is a twin.
#[tokio::test]
async fn a_memory_file_an_older_release_imported_is_reinforced() {
    use memory_engine::AddFactRequest;
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "rule.md", NOTE);
    let engine = MemoryEngine::builder(4).build().unwrap();
    engine
        .add_fact_deferred(&AddFactRequest {
            content: NOTE.trim().into(),
            fact_type: FactType::Semantic,
            source_event_id: None,
            scope: Some("project:demo".into()),
            opts: None,
        })
        .await
        .unwrap();
    let sums = import(&engine, dir.path(), &config()).await;
    assert_eq!((sums.created, sums.reinforced), (0, 1));
    assert_eq!(engine.list_active_facts(None).await.unwrap().len(), 1);
}

/// A file is known by its name and text: the same one in two folders is one memory. Under another
/// name its text is a twin, and with another text it is another memory.
#[tokio::test]
async fn one_file_in_two_folders_is_one_memory() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "a/rule.md", NOTE);
    write_file(dir.path(), "b/rule.md", NOTE);
    write_file(dir.path(), "b/same_text.md", NOTE);
    let engine = MemoryEngine::builder(4).build().unwrap();
    let sums = import(&engine, dir.path(), &config()).await;
    assert_eq!((sums.created, sums.unchanged, sums.reinforced), (1, 1, 1));

    write_file(dir.path(), "a/rule.md", "Keep the public API tiny.\n");
    let sums = import(&engine, dir.path(), &config()).await;
    assert_eq!((sums.created, sums.unchanged), (1, 2));
    assert_eq!(engine.list_active_facts(None).await.unwrap().len(), 2);
}

/// The metadata names the importer writes are its schema (ADR-0009 D5 queries them): a denylist
/// literal equal to one rewrites its value, never the name.
#[tokio::test]
async fn the_denylist_never_renames_a_metadata_member() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_file(
        root,
        "feedback_rule.md",
        "---\nname: rule\ndescription: a rule for the memory_type field\nmetadata:\n  type: feedback\n---\nKeep the rule.\n",
    );
    let list = vec!["memory_type".to_owned()];
    // The run's own list, then the engine's (#1356).
    for (own, run) in [(vec![], list.clone()), (list, vec![])] {
        let engine = MemoryEngine::builder(4).denylist(own).build().unwrap();
        let config = BootstrapConfig {
            denylist: run,
            ..config()
        };
        import(&engine, root, &config).await;

        let fact = &engine.list_active_facts(None).await.unwrap()[0];
        assert_eq!(fact.metadata["memory_type"], "feedback");
        assert_eq!(
            fact.metadata["description"],
            "a rule for the [REDACTED:denylist] field"
        );
    }
}
