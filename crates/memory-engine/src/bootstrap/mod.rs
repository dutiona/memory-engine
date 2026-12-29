//! Importing a person's own Claude Code files (#1172): session transcripts and native memory files.
//!
//! The readers here turn one file into neutral records, for
//! [`MemoryEngine::bootstrap_directory`](crate::MemoryEngine::bootstrap_directory) and
//! [`bootstrap_memory_directory`](crate::MemoryEngine::bootstrap_memory_directory) as for the server's
//! backfill route, so that one file gives one set of facts whichever imports it.

pub(crate) mod denylist;
pub(crate) mod memory_dir;
pub(crate) mod parse;
pub(crate) mod records;
pub(crate) mod report;
pub(crate) mod tool_call;
pub mod transcript;

use std::path::{Path, PathBuf};

pub use denylist::{DENYLIST_ENV_VAR, load_secret_denylist};
pub use memory_dir::{
    MEMORY_INDEX, ParsedMemory, memory_item, parse_memory_file, read_memory_file,
};
pub use parse::{
    INTERRUPTED, MAX_ENTRIES, each_json_line, parse_timestamp, read_json_lines,
    records_an_interrupt,
};
pub use records::{Keyer, Mapped, Raw, each_json_object, is_event_id};
pub use report::{BootstrapConfig, BootstrapReport, BootstrapTotals, FileOutcome, FileReport};
pub use tool_call::{result_text, tool_content};

/// The machine name an import into a store file is filed under (#1172): an erasure of that machine
/// takes the import back.
pub const MACHINE: &str = "bootstrap";

/// What the `client_version` of every event such an import stores starts with, before the version of
/// this crate.
///
/// It tells a store that was only bootstrapped from one the memory service writes: no request to a
/// server can carry a `/` there.
pub const CLIENT: &str = "bootstrap/";

/// The files of `dir` and its folders whose extension is `extension`, in path order, but those under a
/// `subagents/` folder.
///
/// Claude Code keeps `<project>/<session>.jsonl`, so a scan of the top level would find nothing in
/// `~/.claude/projects`. A symbolic link is not followed: a circular one would never end.
///
/// # Errors
///
/// The first directory that cannot be read.
pub fn collect_files(dir: &Path, extension: &str) -> std::io::Result<Vec<PathBuf>> {
    fn walk(dir: &Path, extension: &str, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_dir() {
                if path.file_name().is_some_and(|name| name != "subagents") {
                    walk(&path, extension, out)?;
                }
            } else if file_type.is_file() && path.extension().is_some_and(|e| e == extension) {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(dir, extension, &mut files)?;
    files.sort();
    Ok(files)
}

/// The `sessionId` of the first entry of a transcript that has one, of any type: the name under which
/// the releases that bootstrapped by keywords marked the file.
pub(crate) fn first_session(body: &[u8]) -> Option<String> {
    let mut first = None;
    each_json_line(body, 0, MAX_ENTRIES, |_, entry| {
        if first.is_none() {
            first = entry
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
        }
    });
    first
}
