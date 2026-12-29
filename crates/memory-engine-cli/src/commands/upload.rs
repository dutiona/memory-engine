//! `bootstrap --server-url` (#1172): send session logs and memory files to a running server, each
//! under the project it came from. The server redacts, files and embeds them, as it does its own
//! machines' live sessions; this is a client of `POST /backfill/uploads` and opens no store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use bytes::Bytes;
use memory_engine::bootstrap::collect_files;
use memory_engine::types::Timestamp;
use reqwest::{Client, StatusCode, redirect};
use serde::Serialize;
use serde_json::Value;

use super::bootstrap::{SKIPPED_LOG, skipped_as_log};
use super::status::escape_controls;
use crate::output::{OutputFormat, print_json};
use crate::project::{Facts, Place, encoded, facts_of};

/// How much of a log is read for its working directory: so many entries, and no more bytes than this,
/// since one line can be as long as the file.
const ENTRIES_FOR_CWD: usize = 200;
const BYTES_FOR_CWD: u64 = 16 << 20;
/// A dry run and its write are repeated when live capture changed the store between them.
const PREVIEWS: u32 = 3;
/// How long a server that is busy is asked again.
const PATIENCE: Duration = Duration::from_secs(60);
/// The longest one request may take, its file sent and imported: a server that says nothing for ever
/// must not hold the run for ever.
const ONE_REQUEST: Duration = Duration::from_secs(1800);

/// The plugin's `dev_root` option, by which the server files a folder without a usable remote.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DevRoot<'a> {
    Is(&'a str),
    /// The plugin has none.
    None,
    NotSaid,
}

/// What the command line gives, checked.
pub struct Request<'a> {
    pub url: &'a str,
    pub token_file: Option<&'a Path>,
    pub jsonl_dir: Option<&'a Path>,
    pub memory_dir: Option<&'a Path>,
    pub dev_root: DevRoot<'a>,
    pub project: Option<&'a Path>,
    pub dry_run: bool,
}

/// What became of one file.
#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Outcome {
    /// Imported, or on a dry run what an import would do: the server's own report.
    Answered { report: Value },
    /// Not sent: nothing says which project it is of.
    LeftOut {
        why: &'static str,
        cwd: Option<String>,
    },
    /// Sent, and not taken; or never written because its dry run showed a mistake.
    Refused { why: String },
}

#[derive(Serialize)]
struct FileReport {
    file: String,
    #[serde(flatten)]
    outcome: Outcome,
}

/// One file to send, with the project it goes to.
struct Upload {
    path: PathBuf,
    source: String,
    kind: &'static str,
    facts: Facts,
    /// The folder that the log itself named, by which it is filed.
    cwd: Option<String>,
}

/// A path as it may be shown: without the secrets that the built-in rules know. The server's list of
/// names is not known here; what it answers has lost them too.
fn shown(path: &str) -> String {
    memory_engine::redact::scrub(path).unwrap_or_else(|_| "[not shown]".to_owned())
}

/// Run the import. What was sent before an error is reported before it.
///
/// # Errors
///
/// The input, the token or the address is wrong; a file needs the dev root and none was given; the
/// server cannot be reached, refuses the token, or has no list of hidden names.
pub async fn run(request: &Request<'_>, format: OutputFormat) -> anyhow::Result<()> {
    let endpoint = endpoint(request.url)?;
    let token = token(request.token_file)?;
    let (uploads, mut files) = plan(request)?;
    let undecided: Vec<&Upload> = uploads.iter().filter(|u| !u.facts.has_remote()).collect();
    if request.dev_root == DevRoot::NotSaid && !undecided.is_empty() {
        let names: Vec<String> = undecided
            .iter()
            .take(5)
            .map(|u| escape_controls(&shown(&u.source)))
            .collect();
        let say = format!(
            "{} files come from a folder without a usable remote, such as {}. The server files \
             these by the plugin's `dev_root` option: pass --dev-root with the same value, or \
             --no-dev-root if the plugin has none",
            undecided.len(),
            names.join(", ")
        );
        anyhow::ensure!(request.dry_run, "nothing was sent. {say}");
        eprintln!("note: {say}, before the import");
    }
    let server = Server {
        client: Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(ONE_REQUEST)
            .build()?,
        endpoint,
        token,
        dev_root: match request.dev_root {
            DevRoot::Is(dir) => Some(dir.to_owned()),
            DevRoot::None | DevRoot::NotSaid => None,
        },
        asked: request.dev_root != DevRoot::NotSaid,
    };
    let mut stopped = None;
    for upload in &uploads {
        match server.import(upload, request.dry_run).await {
            Ok(outcome) => files.push(FileReport {
                file: match &outcome {
                    Outcome::Answered { report } => report["source"].as_str().map(str::to_owned),
                    _ => None,
                }
                .unwrap_or_else(|| shown(&upload.source)),
                outcome,
            }),
            Err(error) => {
                stopped =
                    Some(error.context(format!("at {}", escape_controls(&shown(&upload.source)))));
                break;
            }
        }
    }
    print(&files, uploads.len(), request, format)?;
    stopped.map_or(Ok(()), |error| {
        Err(error.context("stopped; run the command again, what was written is kept"))
    })
}

/// The upload route of the server at `url`.
fn endpoint(url: &str) -> anyhow::Result<reqwest::Url> {
    let base = reqwest::Url::parse(url).context("--server-url is not a URL")?;
    anyhow::ensure!(
        matches!(base.scheme(), "http" | "https") && base.has_host(),
        "--server-url must start with http:// or https://"
    );
    anyhow::ensure!(
        base.username().is_empty() && base.password().is_none(),
        "--server-url must hold no user name or password: the token file names the machine"
    );
    let host = base.host_str().unwrap_or_default();
    let loopback = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if base.scheme() == "http" && !loopback {
        eprintln!(
            "warning: over http:// the token and the logs, not redacted yet, travel in clear unless \
             the network encrypts them"
        );
    }
    let path = format!("{}/backfill/uploads", base.path().trim_end_matches('/'));
    let mut endpoint = base;
    endpoint.set_path(&path);
    endpoint.set_query(None);
    endpoint.set_fragment(None);
    Ok(endpoint)
}

/// The machine's token: the first line of the plugin's token file, or of the one given.
fn token(file: Option<&Path>) -> anyhow::Result<String> {
    let path = match file {
        Some(path) => path.to_owned(),
        None => PathBuf::from(std::env::var_os("HOME").context("no HOME: pass --token-file")?)
            .join(".config/memory-engine/secrets/token"),
    };
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read the token file {}", path.display()))?;
    let token = text.lines().next().unwrap_or_default();
    let shaped = token
        .strip_prefix("me_")
        .is_some_and(|rest| rest.len() == 32 && rest.bytes().all(|b| b.is_ascii_alphanumeric()));
    anyhow::ensure!(shaped, "{} holds no machine token", path.display());
    Ok(token.to_owned())
}

/// The files to send, the transcripts first, and those left out because their folder is gone.
fn plan(request: &Request<'_>) -> anyhow::Result<(Vec<Upload>, Vec<FileReport>)> {
    let named = match request.project {
        Some(dir) => {
            let dir = dir
                .canonicalize()
                .with_context(|| format!("--project is not a directory: {}", dir.display()))?;
            Some(dir.to_str().context("--project is not UTF-8")?.to_owned())
        }
        None => None,
    };
    let mut places: BTreeMap<String, Option<Facts>> = BTreeMap::new();
    let (mut uploads, mut left_out) = (Vec::new(), Vec::new());
    let sources = [
        (request.jsonl_dir, "jsonl", "transcript"),
        (request.memory_dir, "md", "memory-file"),
    ];
    for (dir, extension, kind) in sources {
        let Some(dir) = dir else { continue };
        for path in collect_files(dir, extension)? {
            let source = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let cwd = match &named {
                Some(dir) => Some(dir.clone()),
                None if kind == "transcript" => first_cwd(&path),
                None => cwd_beside(&path),
            };
            let place = match &cwd {
                None => None,
                Some(cwd) => {
                    if !places.contains_key(cwd) {
                        let found = match facts_of(cwd)? {
                            Place::Found(facts) => Some(facts),
                            Place::Gone => None,
                        };
                        places.insert(cwd.clone(), found);
                    }
                    places[cwd].clone()
                }
            };
            match place {
                Some(facts) => uploads.push(Upload {
                    path,
                    source,
                    kind,
                    facts,
                    cwd: cwd.filter(|_| named.is_none() && kind == "transcript"),
                }),
                None => left_out.push(FileReport {
                    file: shown(&source),
                    outcome: Outcome::LeftOut {
                        why: if cwd.is_some() {
                            "its folder is gone"
                        } else {
                            "nothing says which folder it is of"
                        },
                        cwd: cwd.as_deref().map(shown),
                    },
                }),
            }
        }
    }
    Ok((uploads, left_out))
}

/// The working directory of the first entry of a log that names one.
fn first_cwd(path: &Path) -> Option<String> {
    cwd_in(std::io::BufReader::new(std::fs::File::open(path).ok()?))
}

fn cwd_in(log: impl std::io::BufRead) -> Option<String> {
    use std::io::BufRead as _;
    log.take(BYTES_FOR_CWD)
        .split(b'\n')
        .take(ENTRIES_FOR_CWD)
        .find_map(|line| {
            let entry: Value = serde_json::from_slice(&line.ok()?).ok()?;
            Some(entry.get("cwd")?.as_str()?.to_owned())
        })
}

/// The working directory of the newest log beside the `memory/` folder that holds `path`.
fn cwd_beside(path: &Path) -> Option<String> {
    let memory = path.ancestors().find(|dir| dir.ends_with("memory"))?;
    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(memory.parent()?)
        .ok()?
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let log = path.extension().is_some_and(|e| e == "jsonl");
            log.then(|| Some((path.metadata().ok()?.modified().ok()?, path)))?
        })
        .collect();
    logs.sort();
    logs.iter().rev().find_map(|(_, log)| first_cwd(log))
}

/// The file, but one byte over `limit` at most.
fn read_up_to(path: &Path, limit: usize) -> std::io::Result<Bytes> {
    use std::io::Read as _;
    let mut body = Vec::new();
    std::fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut body)?;
    Ok(body.into())
}

struct Server {
    client: Client,
    endpoint: reqwest::Url,
    token: String,
    dev_root: Option<String>,
    /// Whether the plugin's dev root was given, or said to be none.
    asked: bool,
}

/// What one request was answered.
enum Answer {
    Report(Value),
    /// The store changed since the dry run.
    Changed,
    Refused(String),
}

impl Server {
    /// The dry run of one file and, unless `dry_run`, the write of what it showed.
    async fn import(&self, upload: &Upload, dry_run: bool) -> anyhow::Result<Outcome> {
        let refused = |why: &str| {
            Ok(Outcome::Refused {
                why: why.to_owned(),
            })
        };
        let limit = match upload.kind {
            "transcript" => memory_engine::BACKFILL_TRANSCRIPT_BYTES,
            _ => memory_engine::BACKFILL_BODY_BYTES,
        };
        let Ok(body) = read_up_to(&upload.path, limit) else {
            return refused("unreadable");
        };
        if body.len() > limit {
            return refused("over the size the server takes");
        }
        // The project was found before: a log replaced since then would go to the old one's.
        if upload.cwd.is_some() && cwd_in(&body[..]) != upload.cwd {
            return refused("it changed while the command ran: run the command again");
        }
        for _ in 0..PREVIEWS {
            let preview = match self.send(upload, &body, None, dry_run).await? {
                Answer::Report(report) => report,
                Answer::Refused(why) => return Ok(Outcome::Refused { why }),
                Answer::Changed => anyhow::bail!("the server answered 412 to a dry run"),
            };
            anyhow::ensure!(
                preview["machine"] != "bootstrap",
                "the server knows this machine as `bootstrap`, the name under which `bootstrap --db` \
                 files its own imports: give the machine another name in the server's token file"
            );
            if let Some(dropped) = preview["project"]["dropped"]
                .as_object()
                .filter(|d| !d.is_empty())
            {
                let facts: Vec<&str> = dropped.keys().map(String::as_str).collect();
                return Ok(Outcome::Refused {
                    why: format!("the server cannot use its project's {}", facts.join(", ")),
                });
            }
            // Only the server knows which remotes it can use. Without a key for one, it files by the dev
            // root, which nobody has told.
            if !self.asked && !dry_run && preview["project"]["key"].is_null() {
                return refused(
                    "the server cannot use the remote of its folder: pass --dev-root or --no-dev-root",
                );
            }
            if dry_run {
                return Ok(Outcome::Answered { report: preview });
            }
            let digest = preview["preview"]
                .as_str()
                .context("no preview in the answer")?;
            match self.send(upload, &body, Some(digest), false).await? {
                Answer::Report(report) => return Ok(Outcome::Answered { report }),
                Answer::Refused(why) => return Ok(Outcome::Refused { why }),
                Answer::Changed => {}
            }
        }
        Ok(Outcome::Refused {
            why: format!(
                "the store changed during each of {PREVIEWS} tries: run the command again"
            ),
        })
    }

    /// One request, repeated while the server is busy. An error ends the whole run.
    async fn send(
        &self,
        upload: &Upload,
        body: &Bytes,
        preview: Option<&str>,
        sample: bool,
    ) -> anyhow::Result<Answer> {
        let mtime = std::fs::metadata(&upload.path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .and_then(|secs| Timestamp::from_timestamp(secs, 0));
        let started = Instant::now();
        loop {
            let mut request = self
                .client
                .post(self.endpoint.clone())
                .bearer_auth(&self.token)
                .header("ME-Harness", "claude-code")
                .header("ME-Backfill-Kind", upload.kind)
                .header("ME-Backfill-Mode", preview.map_or("dry-run", |_| "write"))
                .header("ME-Backfill-Source", encoded(&upload.source))
                .header("ME-Client-Version", env!("CARGO_PKG_VERSION"))
                .body(body.clone());
            if let Some(mtime) = mtime {
                request = request.header("ME-Backfill-Mtime", mtime.to_utc_seconds());
            }
            if let Some(preview) = preview {
                request = request.header("ME-Backfill-Preview", preview);
            } else if sample {
                request = request.header("ME-Backfill-Event-Sample", "1");
            }
            for (name, value) in upload.facts.headers(self.dev_root.as_deref()) {
                request = request.header(name, value);
            }
            // The error's own text holds the URL and never the token.
            let answer = request.send().await.context("no answer from the server")?;
            let status = answer.status();
            let text = answer.bytes().await.context("the answer broke off")?;
            let said: Value = serde_json::from_slice(&text).unwrap_or_default();
            let why = said["error"]
                .as_str()
                .map(escape_controls)
                .unwrap_or_default();
            match status {
                StatusCode::OK => return Ok(Answer::Report(said)),
                StatusCode::PRECONDITION_FAILED => return Ok(Answer::Changed),
                StatusCode::CONFLICT => {
                    return Ok(Answer::Refused(
                        "the server holds other content under its entries".to_owned(),
                    ));
                }
                StatusCode::PAYLOAD_TOO_LARGE | StatusCode::UNPROCESSABLE_ENTITY => {
                    return Ok(Answer::Refused(format!("{status}: {why}")));
                }
                StatusCode::UNAUTHORIZED => anyhow::bail!("the server does not know this token"),
                StatusCode::SERVICE_UNAVAILABLE
                    if why.contains(memory_engine::bootstrap::DENYLIST_ENV_VAR) =>
                {
                    anyhow::bail!(
                        "the server takes no import without its list of names to hide: set {} on \
                         the server to a file, an empty one is enough, and restart it",
                        memory_engine::bootstrap::DENYLIST_ENV_VAR
                    )
                }
                StatusCode::SERVICE_UNAVAILABLE | StatusCode::REQUEST_TIMEOUT
                    if started.elapsed() < PATIENCE =>
                {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                _ => anyhow::bail!("the server answered {status} {why}"),
            }
        }
    }
}

/// The sums of the server's reports.
#[derive(Default, Serialize)]
struct Totals {
    files: usize,
    unchanged: usize,
    left_out: usize,
    refused: usize,
    not_sent: usize,
    memories: u64,
    events: u64,
    held_already: u64,
    redacted: u64,
}

fn totals(files: &[FileReport], planned: usize) -> Totals {
    let mut sums = Totals::default();
    for file in files {
        match &file.outcome {
            Outcome::LeftOut { .. } => sums.left_out += 1,
            Outcome::Refused { .. } => sums.refused += 1,
            Outcome::Answered { report } => {
                let n = |a: &str, b: &str| report[a][b].as_u64().unwrap_or(0);
                let (memories, events) = (n("facts", "created"), n("events", "stored"));
                sums.files += 1;
                sums.unchanged += usize::from(memories + events == 0);
                sums.memories += memories;
                sums.events += events;
                sums.held_already += n("events", "duplicate") + n("events", "live_overlap");
                sums.redacted += n("redaction", "found");
            }
        }
    }
    sums.not_sent = planned - sums.files - sums.refused;
    sums
}

fn print(
    files: &[FileReport],
    planned: usize,
    request: &Request<'_>,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let (sums, dry_run) = (totals(files, planned), request.dry_run);
    match format {
        OutputFormat::Json => print_json(&serde_json::json!({
            "dry_run": dry_run, "totals": sums, "files": files,
        }))?,
        OutputFormat::Table => print_table(files, &sums, request),
        OutputFormat::Plain => println!(
            "dry_run={dry_run} files={} unchanged={} left_out={} refused={} not_sent={} \
             memories={} events={} held_already={} redacted={}",
            sums.files,
            sums.unchanged,
            sums.left_out,
            sums.refused,
            sums.not_sent,
            sums.memories,
            sums.events,
            sums.held_already,
            sums.redacted
        ),
    }
    Ok(())
}

fn print_table(files: &[FileReport], sums: &Totals, request: &Request<'_>) {
    let mut gone: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for file in files {
        let name = escape_controls(&file.file);
        match &file.outcome {
            Outcome::Answered { report } => {
                let n = |a: &str, b: &str| report[a][b].as_u64().unwrap_or(0);
                let (memories, events) = (n("facts", "created"), n("events", "stored"));
                if memories + events > 0 {
                    let home = report["project"]["home"].as_str().unwrap_or("?");
                    println!(
                        "{name}: {memories} memories, {events} events, {} redacted, in {}",
                        n("redaction", "found"),
                        escape_controls(home)
                    );
                } else if skipped_as_log(&report["census"]) {
                    println!("{name}: {SKIPPED_LOG}");
                }
            }
            Outcome::LeftOut { cwd: Some(cwd), .. } => gone.entry(cwd).or_default().push(name),
            Outcome::LeftOut { why, .. } => println!("{name}: left out, {why}"),
            Outcome::Refused { why } => println!("{name}: refused, {why}"),
        }
    }
    let verb = if request.dry_run {
        "Would import"
    } else {
        "Imported"
    };
    println!(
        "{verb}: {} files, {} with nothing new, {} left out, {} refused, {} not sent",
        sums.files, sums.unchanged, sums.left_out, sums.refused, sums.not_sent
    );
    println!("  memories: {} created", sums.memories);
    println!(
        "  events:   {} stored, {} held already",
        sums.events, sums.held_already
    );
    println!("  redacted: {} secrets or hidden names", sums.redacted);
    if !gone.is_empty() {
        println!("Left out, because the folder of the session is gone:");
        for (cwd, names) in &gone {
            println!("  {}: {}", escape_controls(cwd), names.join(", "));
        }
        println!(
            "To import them, name the project they are of, one run per project: \
             --jsonl-dir <the folder of its logs> --project <the project's folder today>"
        );
    }
    if request.dry_run {
        println!(
            "Nothing was stored. An entry that two files share counts in both. See what each file \
             gives with --format json, then run the command without --dry-run."
        );
    }
}
