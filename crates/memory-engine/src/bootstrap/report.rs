//! The bootstrap's settings and what it answers (#1172).

use serde::Serialize;
use serde_json::Value;

use crate::types::lifecycle::{BackfillEventSample, FactPreview};

/// How [`MemoryEngine::bootstrap_directory`](crate::MemoryEngine::bootstrap_directory) and
/// [`MemoryEngine::bootstrap_memory_directory`](crate::MemoryEngine::bootstrap_memory_directory)
/// import. Redaction is not a setting: it always runs.
///
/// # Examples
///
/// ```
/// use memory_engine::BootstrapConfig;
///
/// let preview = BootstrapConfig { dry_run: true, ..BootstrapConfig::default() };
/// assert!(!preview.reprocess && preview.scope.is_none());
/// ```
#[derive(Debug, Clone, Default)]
pub struct BootstrapConfig {
    /// The scope path every memory is filed under, such as `project:my-app`. `None` is the root.
    pub scope: Option<String>,
    /// The author's literals to redact beside the built-in rules, such as names and hosts: see
    /// [`load_secret_denylist`](crate::bootstrap::load_secret_denylist).
    pub denylist: Vec<String>,
    /// Import a transcript that a release before 0.2.0-rc.18 bootstrapped by its keyword extractor
    /// and marked. Its old facts stay, beside the new ones. No effect on what this import wrote:
    /// that is never written twice.
    pub reprocess: bool,
    /// Report what the import would store, and store nothing.
    pub dry_run: bool,
}

/// What became of one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOutcome {
    /// Read whole, and imported; on a dry run, what an import would do. It may hold nothing new.
    Imported,
    /// Left out: an older release bootstrapped its session (`reprocess` imports it).
    OlderImport,
    /// Not imported at all, for the reason given.
    Refused(&'static str),
}

/// What the import made of one file, or would make of it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileReport {
    /// Its path under the directory given, redacted.
    pub file: String,
    /// What became of it. The counts below are zero unless it is
    /// [`Imported`](FileOutcome::Imported).
    pub outcome: FileOutcome,
    /// The reader's counts: lines, malformed lines, what it does not import by reason, tool calls
    /// with no result yet, and turns with no completed message.
    pub census: Value,
    /// The events stored: prompts, tool calls, final messages, compactions, memory files.
    pub events: usize,
    /// The events an earlier import stored already.
    pub known: usize,
    /// The events the engine cannot store.
    pub refused: usize,
    /// The secrets redaction took out of what is stored.
    pub redacted: u64,
    /// The memories, each with the start of its text as stored.
    pub memories: Vec<FactPreview>,
    /// Up to four prompts and four tool calls as they would be stored; only on a dry run.
    pub sample: Vec<BackfillEventSample>,
}

impl FileReport {
    /// A file with nothing imported.
    pub(crate) const fn untouched(file: String, outcome: FileOutcome) -> Self {
        Self {
            file,
            outcome,
            census: Value::Null,
            events: 0,
            known: 0,
            refused: 0,
            redacted: 0,
            memories: Vec::new(),
            sample: Vec::new(),
        }
    }

    /// The memories whose outcome is `outcome`: `created`, `reinforced` or `blocked`.
    fn made(&self, outcome: &str) -> usize {
        self.memories
            .iter()
            .filter(|memory| memory.outcome == outcome)
            .count()
    }
}

/// What a bootstrap did, file by file, or what it would do on a dry run.
///
/// A dry run looks at each file on its own: an entry two files hold, as a forked session's do, counts
/// in both, and the import stores it once.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BootstrapReport {
    /// One report per file, in path order.
    pub files: Vec<FileReport>,
}

/// The sums of a [`BootstrapReport`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct BootstrapTotals {
    /// The files read whole.
    pub files: usize,
    /// Those with nothing new to store.
    pub unchanged: usize,
    /// The files an older release imported, left out.
    pub older_imports: usize,
    /// The files refused.
    pub refused_files: usize,
    /// The events stored.
    pub events: usize,
    /// The events the engine cannot store.
    pub refused_events: usize,
    /// The memories created.
    pub created: usize,
    /// The memories already there, reinforced.
    pub reinforced: usize,
    /// The memories a forget keeps out.
    pub blocked: usize,
    /// The secrets redacted.
    pub redacted: u64,
}

impl BootstrapReport {
    /// The sums over the files.
    #[must_use]
    pub fn totals(&self) -> BootstrapTotals {
        let mut sums = BootstrapTotals::default();
        for file in &self.files {
            match file.outcome {
                FileOutcome::Imported => {
                    sums.files += 1;
                    sums.unchanged += usize::from(file.events == 0);
                }
                FileOutcome::OlderImport => sums.older_imports += 1,
                FileOutcome::Refused(_) => sums.refused_files += 1,
            }
            sums.events += file.events;
            sums.refused_events += file.refused;
            sums.created += file.made("created");
            sums.reinforced += file.made("reinforced");
            sums.blocked += file.made("blocked");
            sums.redacted += file.redacted;
        }
        sums
    }
}
