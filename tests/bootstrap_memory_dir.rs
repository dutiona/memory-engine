//! #551 — native `.md` memory-directory import.
//!
//! Exercises `MemoryEngine::bootstrap_memory_directory` end-to-end against a
//! temp tree of native memory files, asserting the four properties the
//! acceptance criteria call out:
//!   1. parse + type-routing — frontmatter `type:` maps to the right `FactType`;
//!   2. backdating — `t_created` comes from the frontmatter date (or mtime),
//!      never `Timestamp::now()`;
//!   3. redaction-before-write — a planted secret never reaches the store;
//!   4. idempotency — a re-run creates 0 facts and reinforces instead;
//!   5. sources read-only — every `.md` byte is unchanged after a run.
//!
//! Hermetic: in-memory engine + zero-vector embedder. No network, no Ollama.

#![allow(clippy::unwrap_used)] // test/bench code: panic-on-unwrap is the intended failure signal (#725)

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use memory_engine::types::FactType;
use memory_engine::{
    BootstrapConfig, EmbeddingFingerprint, EmbeddingProvider, MemoryEngine, MemoryError,
};

/// Zero-vector embedder (dim 4) — retrieval is irrelevant here.
struct TestEmbedder;
impl EmbeddingProvider for TestEmbedder {
    fn embed(&self, _text: &str) -> Result<Vec<f32>, MemoryError> {
        Ok(vec![0.0; 4])
    }
    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", 4)
    }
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
    let config = BootstrapConfig::default(); // redact = true

    // --- First pass ---
    let report = engine
        .bootstrap_memory_directory(
            root,
            std::sync::Arc::new(TestEmbedder) as std::sync::Arc<dyn EmbeddingProvider>,
            &config,
            None,
        )
        .await
        .unwrap();

    assert_eq!(
        report.memory_files_parsed, 5,
        "5 fact files (the stub and both MEMORY.md indexes skipped), got {}",
        report.memory_files_parsed
    );
    assert_eq!(
        report.memory_files_skipped, 3,
        "the frontmatter-only stub and both indexes are skipped"
    );
    assert_eq!(report.facts_created, 5, "one fact per parsed file");
    assert_eq!(
        report.facts_reinforced, 0,
        "first pass creates, never reinforces"
    );
    assert!(
        report.secrets_redacted >= 1,
        "the planted AWS key must be counted as redacted, got {}",
        report.secrets_redacted
    );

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

    // --- Idempotency: re-run creates nothing, reinforces everything ---
    let report2 = engine
        .bootstrap_memory_directory(
            root,
            std::sync::Arc::new(TestEmbedder) as std::sync::Arc<dyn EmbeddingProvider>,
            &config,
            None,
        )
        .await
        .unwrap();
    assert_eq!(report2.facts_created, 0, "re-run must create 0 facts");
    assert_eq!(report2.facts_reinforced, 5, "re-run reinforces all 5");
    assert_eq!(report2.memory_files_parsed, 5);
    assert_eq!(
        report2.secrets_redacted, 0,
        "secrets_redacted is create-gated: a reinforced re-run re-scrubs but re-counts nothing"
    );
    assert_eq!(
        engine.list_active_facts(None).await.unwrap().len(),
        5,
        "store still holds exactly 5 facts after re-run"
    );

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
    let config = BootstrapConfig::default();
    engine
        .bootstrap_memory_directory(
            root,
            std::sync::Arc::new(TestEmbedder) as std::sync::Arc<dyn EmbeddingProvider>,
            &config,
            None,
        )
        .await
        .unwrap();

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
    let config = BootstrapConfig::default();
    let report = engine
        .bootstrap_memory_directory(
            root,
            std::sync::Arc::new(TestEmbedder) as std::sync::Arc<dyn EmbeddingProvider>,
            &config,
            None,
        )
        .await
        .unwrap();

    assert_eq!(report.facts_created, 1);
    assert!(
        report.secrets_redacted >= 1,
        "the description secret must be counted as redacted, got {}",
        report.secrets_redacted
    );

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

/// #1024 (decision 6): a bootstrap run adds its reported `secrets_redacted` to the store's
/// redaction total, once: a re-run that creates nothing adds nothing.
#[tokio::test]
async fn a_bootstrap_run_adds_its_redactions_to_the_store_total() {
    let tmp = tempfile::tempdir().unwrap();
    let notes = tmp.path().join("notes");
    fs::create_dir(&notes).unwrap();
    write_file(
        &notes,
        "incident.md",
        &format!(
            "---\nname: incident-note\ndescription: \"leaked key {PLANTED_SECRET}\"\nmetadata:\n  type: project\n---\nThe key {PLANTED_SECRET} is rotated.\n"
        ),
    );
    let db = tmp.path().join("memory.db");
    let mut engine = MemoryEngine::builder(4).path(&db).build().unwrap();
    let embedder = || std::sync::Arc::new(TestEmbedder) as std::sync::Arc<dyn EmbeddingProvider>;
    let config = BootstrapConfig::default();
    let first = engine
        .bootstrap_memory_directory(&notes, embedder(), &config, None)
        .await
        .unwrap();
    assert_eq!(first.secrets_redacted, 2);
    let again = engine
        .bootstrap_memory_directory(&notes, embedder(), &config, None)
        .await
        .unwrap();
    assert_eq!(again.secrets_redacted, 0);
    engine.close().await.unwrap();
    assert_eq!(
        memory_engine::read_redaction_counts(&db).unwrap().redacted,
        2
    );
}

/// Fails every embed after the first.
struct FailsAfterOne(std::sync::atomic::AtomicUsize);
impl EmbeddingProvider for FailsAfterOne {
    fn embed(&self, _text: &str) -> Result<Vec<f32>, MemoryError> {
        if self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
            Ok(vec![0.0; 4])
        } else {
            Err(MemoryError::Internal("embedder down".into()))
        }
    }
    fn fingerprint(&self) -> EmbeddingFingerprint {
        EmbeddingFingerprint::new("mock", "test", 4)
    }
}

/// #1024 (decision 6): each memory file commits on its own, so its redactions count when it
/// commits, even when a later file fails the run.
#[tokio::test]
async fn a_failed_run_still_counts_the_files_it_committed() {
    let tmp = tempfile::tempdir().unwrap();
    let notes = tmp.path().join("notes");
    fs::create_dir(&notes).unwrap();
    write_file(
        &notes,
        "a.md",
        &format!("---\nname: a\n---\nThe key {PLANTED_SECRET} is rotated.\n"),
    );
    write_file(&notes, "b.md", "---\nname: b\n---\nA plain note.\n");
    let db = tmp.path().join("memory.db");
    let mut engine = MemoryEngine::builder(4).path(&db).build().unwrap();
    let embedder = std::sync::Arc::new(FailsAfterOne(std::sync::atomic::AtomicUsize::new(0)));
    let err = engine
        .bootstrap_memory_directory(&notes, embedder, &BootstrapConfig::default(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("embedder down"), "{err}");
    assert_eq!(engine.list_active_facts(None).await.unwrap().len(), 1);
    engine.close().await.unwrap();
    assert_eq!(
        memory_engine::read_redaction_counts(&db).unwrap().redacted,
        1
    );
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
    let engine = MemoryEngine::builder(4).build().unwrap();
    let config = BootstrapConfig {
        denylist: vec!["memory_type".to_owned()],
        ..BootstrapConfig::default()
    };
    engine
        .bootstrap_memory_directory(
            root,
            std::sync::Arc::new(TestEmbedder) as std::sync::Arc<dyn EmbeddingProvider>,
            &config,
            None,
        )
        .await
        .unwrap();

    let fact = &engine.list_active_facts(None).await.unwrap()[0];
    assert_eq!(fact.metadata["memory_type"], "feedback");
    assert_eq!(
        fact.metadata["description"],
        "a rule for the [REDACTED:denylist] field"
    );
}
