//! The import of a person's own Claude Code files into an embedded store (#1172): each file through
//! the reader and the import the backfill route uses, so one file gives one set of facts.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::bootstrap::{
    BootstrapConfig, BootstrapReport, CLIENT, FileOutcome, FileReport, MACHINE, collect_files,
    first_session, read_memory_file, transcript,
};
use crate::error::{ConflictError, MemoryError, Result};
use crate::limits::{BACKFILL_BODY_BYTES, BACKFILL_TRANSCRIPT_BYTES};
use crate::redact;
use crate::types::lifecycle::{
    BackfillEventSample, BatchMode, ImportItem, ImportOutcome, Imported, Upload,
};
use crate::types::{EventFilter, Timestamp};

use super::{MemoryEngine, spawn_join_err};

/// Redaction does not settle on a file's path, which is stored with its events.
const UNSETTLED_PATH: &str = "its path does not settle under redaction";

/// The two kinds of file, named as the backfill route names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Transcript,
    MemoryFile,
}

impl Kind {
    const fn name(self) -> &'static str {
        match self {
            Self::Transcript => "transcript",
            Self::MemoryFile => "memory-file",
        }
    }

    const fn extension(self) -> &'static str {
        match self {
            Self::Transcript => "jsonl",
            Self::MemoryFile => "md",
        }
    }

    /// The route's limit, and why a larger file is refused.
    const fn limit(self) -> (usize, &'static str) {
        match self {
            Self::Transcript => (BACKFILL_TRANSCRIPT_BYTES, "over 512 MiB"),
            Self::MemoryFile => (BACKFILL_BODY_BYTES, "over 256 MiB"),
        }
    }
}

/// A file, read once: the import walks it more than once, and a log can grow meanwhile.
struct Body {
    bytes: Vec<u8>,
    /// To the second, as an upload states it.
    modified: Timestamp,
}

/// Read at most `limit` bytes of `path` and one more, which says that there are more.
fn read_file(path: &Path, limit: usize) -> std::io::Result<Body> {
    let file = std::fs::File::open(path)?;
    let modified = Timestamp::from(file.metadata()?.modified()?).truncate_to_second();
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    Ok(Body { bytes, modified })
}

impl MemoryEngine {
    /// Import every Claude Code session log under `dir`, such as `~/.claude/projects`: the `*.jsonl`
    /// files at any depth, but for `subagents/` folders.
    ///
    /// Each file goes through [`transcript::read_each`] and
    /// [`import_backfill_from`](Self::import_backfill_from), as an upload to the backfill route does,
    /// in one transaction of its own. A completed turn's final message and a compaction summary are
    /// each one memory, whole; every prompt and tool call goes to the event log, a tool's texts cut to
    /// 512 bytes. All of it is redacted first, with the built-in rules and `config.denylist`.
    ///
    /// The memories are queued for their vectors: full-text search finds them at once, and
    /// [`next_embedding`](Self::next_embedding) hands them out. A second run stores only what is new.
    /// Everything is filed under the machine name [`MACHINE`], so an erasure of that machine takes the
    /// whole import back.
    ///
    /// With `config.dry_run` nothing is stored, and the report says what would be.
    ///
    /// # Errors
    ///
    /// `MemoryError::ReadOnly` on a read-only engine, a dry run included; `MemoryError::Io` when the
    /// directory cannot be walked; a store error, which ends the run: the files before it stay
    /// imported. A file that cannot be imported is no error: its report says why.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio::runtime::Runtime::new().unwrap().block_on(async {
    /// use memory_engine::{BootstrapConfig, MemoryEngine};
    ///
    /// let logs = tempfile::tempdir()?;
    /// let log = r#"{"type":"user","uuid":"u1","sessionId":"s1","timestamp":"2026-03-19T10:00:00Z","message":{"content":"Add a flag."}}
    /// {"type":"assistant","uuid":"a1","sessionId":"s1","timestamp":"2026-03-19T10:00:09Z","message":{"id":"m1","stop_reason":"end_turn","content":[{"type":"text","text":"Added --verbose."}]}}
    /// "#;
    /// std::fs::write(logs.path().join("s1.jsonl"), log)?;
    /// let engine = MemoryEngine::builder(4).build()?;
    ///
    /// let mut config = BootstrapConfig { scope: Some("history".into()), dry_run: true, ..Default::default() };
    /// let preview = engine.bootstrap_directory(logs.path(), &config).await?;
    /// assert_eq!(preview.files[0].memories[0].preview, "Added --verbose.");
    /// assert!(engine.list_active_facts(None).await?.is_empty());
    ///
    /// config.dry_run = false;
    /// let report = engine.bootstrap_directory(logs.path(), &config).await?;
    /// assert_eq!((report.totals().events, report.totals().created), (2, 1));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// # }).unwrap();
    /// ```
    pub async fn bootstrap_directory(
        &self,
        dir: &Path,
        config: &BootstrapConfig,
    ) -> Result<BootstrapReport> {
        self.bootstrap_files(dir, config, Kind::Transcript).await
    }

    /// Import every native memory file under `dir`: the `*.md` files at any depth, each `MEMORY.md`
    /// index, empty stub and activity log left out
    /// ([`memory_item`](crate::bootstrap::memory_item)).
    ///
    /// As [`bootstrap_directory`](Self::bootstrap_directory), with one memory per file: its body, typed
    /// by its frontmatter and dated by it, else by its name, else by its modification time. A memory
    /// whose text its scope holds already reinforces that one.
    ///
    /// # Errors
    ///
    /// As [`bootstrap_directory`](Self::bootstrap_directory).
    pub async fn bootstrap_memory_directory(
        &self,
        dir: &Path,
        config: &BootstrapConfig,
    ) -> Result<BootstrapReport> {
        self.bootstrap_files(dir, config, Kind::MemoryFile).await
    }

    async fn bootstrap_files(
        &self,
        dir: &Path,
        config: &BootstrapConfig,
        kind: Kind,
    ) -> Result<BootstrapReport> {
        self.ensure_open()?;
        self.ensure_writable()?;
        let root = dir.to_path_buf();
        let files = tokio::task::spawn_blocking(move || collect_files(&root, kind.extension()))
            .await
            .map_err(spawn_join_err)??;
        // Only a store an older release bootstrapped holds a marker to look for.
        let marked = kind == Kind::Transcript
            && !config.reprocess
            && self.storage.count_events(&marker(None)).await? > 0;
        let mut report = BootstrapReport::default();
        for path in files {
            let source = source_of(dir, &path);
            report.files.push(
                self.bootstrap_file(path, source, config, kind, marked)
                    .await?,
            );
        }
        Ok(report)
    }

    /// Import one file, or say why not. Only a store error is an error.
    async fn bootstrap_file(
        &self,
        path: PathBuf,
        source: String,
        config: &BootstrapConfig,
        kind: Kind,
        marked: bool,
    ) -> Result<FileReport> {
        let Ok((shown, _)) = redact::scrub_with(&source, &self.literals(&config.denylist)) else {
            let outcome = FileOutcome::Refused(UNSETTLED_PATH);
            return Ok(FileReport::untouched("[not shown]".to_owned(), outcome));
        };
        let refused = |why| {
            Ok(FileReport::untouched(
                shown.clone(),
                FileOutcome::Refused(why),
            ))
        };
        let (limit, over) = kind.limit();
        let body = tokio::task::spawn_blocking(move || read_file(&path, limit))
            .await
            .map_err(spawn_join_err)?;
        let Ok(body) = body else {
            return refused("unreadable");
        };
        if body.bytes.len() > limit {
            return refused(over);
        }
        if marked
            && let Some(session) = first_session(&body.bytes)
            && self.storage.count_events(&marker(Some(session))).await? > 0
        {
            return Ok(FileReport::untouched(shown, FileOutcome::OlderImport));
        }

        let upload = Upload {
            machine: MACHINE.to_owned(),
            harness: "claude-code".to_owned(),
            client_version: format!("{CLIENT}{}", env!("CARGO_PKG_VERSION")),
            kind: kind.name().to_owned(),
            source,
            received_at: Timestamp::now(),
            home: config.scope.clone().unwrap_or_default(),
            provenance: json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
            body_sha256: Sha256::digest(&body.bytes).into(),
            census: Value::Null,
            copy: false,
        };
        let body = Arc::new(body);
        let import = |mode| {
            let (body, home) = (Arc::clone(&body), upload.home.clone());
            let name = upload
                .source
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned();
            let reader = move |sink: &mut dyn FnMut(ImportItem)| {
                let read = match kind {
                    Kind::Transcript => transcript::read_each(&body.bytes, sink),
                    Kind::MemoryFile => read_memory_file(&name, &home, &body.bytes, body.modified)
                        .map(|mut read| {
                            std::mem::take(&mut read.items).into_iter().for_each(sink);
                            read
                        }),
                };
                read.map(|read| read.census())
            };
            self.import_backfill_from(&upload, reader, &config.denylist, mode)
        };
        let previewed = match import(BatchMode::DryRun).await {
            Ok(Ok(previewed)) => previewed,
            Ok(Err(why)) => return refused(why),
            Err(MemoryError::Conflict(ConflictError::Redaction(_))) => {
                return refused(UNSETTLED_PATH);
            }
            Err(e) => return Err(e),
        };
        if collided(&previewed.0) {
            return refused("an entry changed since it was imported");
        }
        if config.dry_run {
            return Ok(reported(shown, previewed));
        }
        let preview = previewed.0.preview;
        match import(BatchMode::Write { preview }).await? {
            Ok(written) if written.0.committed => Ok(reported(shown, written)),
            Ok(_) => refused("the store changed during its import"),
            Err(why) => refused(why),
        }
    }
}

/// The marker events of the releases that bootstrapped by keywords: of `session`, or of any.
fn marker(session: Option<String>) -> EventFilter {
    EventFilter {
        session_id: session,
        source: Some("bootstrap".into()),
        ..EventFilter::default()
    }
}

/// The path of a file under the directory given, with `/` between its parts.
fn source_of(dir: &Path, path: &Path) -> String {
    let parts: Vec<_> = path
        .strip_prefix(dir)
        .unwrap_or(path)
        .iter()
        .map(|part| part.to_string_lossy())
        .collect();
    parts.join("/")
}

fn collided(imported: &Imported) -> bool {
    imported
        .items
        .iter()
        .any(|(outcome, _)| *outcome == ImportOutcome::Collision)
}

fn reported(file: String, (imported, sample): (Imported, Vec<BackfillEventSample>)) -> FileReport {
    let count = |wanted: fn(&ImportOutcome) -> bool| {
        imported.items.iter().filter(|(o, _)| wanted(o)).count()
    };
    FileReport {
        file,
        outcome: FileOutcome::Imported,
        events: count(|o| *o == ImportOutcome::Stored),
        known: count(|o| *o == ImportOutcome::Duplicate),
        refused: count(|o| matches!(o, ImportOutcome::Refused(_))),
        redacted: imported.found,
        census: imported.census,
        memories: imported.facts,
        sample,
    }
}
