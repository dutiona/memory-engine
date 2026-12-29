//! The project a session log came from, for `bootstrap --server-url` (#1172).
//!
//! It is read from the log's working directory as the Claude Code plugin reads a live session's
//! (`facts` in `plugins/memory-engine/libexec/me-hook`), so the server files both in one place. The
//! server alone derives the key.

use std::path::Path;
use std::process::Command;

use anyhow::Context;

/// Where a log's working directory leads.
#[derive(Debug, PartialEq, Eq)]
pub enum Place {
    Found(Facts),
    /// The directory is gone, and nothing says which project it was of.
    Gone,
}

/// The facts of a project directory, without userinfo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    /// The main working tree's top level, or the directory itself outside a repository.
    root: String,
    upstream: Option<String>,
    origin: Option<String>,
}

impl Facts {
    /// Whether the server can key the project on a remote. Without one it needs the dev root, or
    /// files the log under the machine alone.
    pub fn has_remote(&self) -> bool {
        [&self.upstream, &self.origin]
            .into_iter()
            .flatten()
            .any(|url| names_a_host(url))
    }

    /// The `ME-Project-*` headers of ADR-0020 §3. No branch: today's is not the log's.
    pub fn headers(&self, dev_root: Option<&str>) -> Vec<(&'static str, String)> {
        let mut headers = vec![("ME-Project-Root", encoded(&self.root))];
        headers.extend(dev_root.map(|dev| ("ME-Project-Dev-Root", dev.to_owned())));
        for (name, url) in [
            ("ME-Project-Upstream-Url", &self.upstream),
            ("ME-Project-Origin-Url", &self.origin),
        ] {
            headers.extend(url.as_deref().map(|url| (name, encoded(url))));
        }
        headers
    }
}

/// A dev root is sent as typed, so it must already be its own encoding (ADR-0020 §3).
pub fn parse_dev_root(value: &str) -> Result<String, String> {
    if value.starts_with('/') && encoded(value) == value {
        Ok(value.to_owned())
    } else {
        Err("an absolute path of plain ASCII, without a space, `%`, `\"` or `\\`".to_owned())
    }
}

/// The project of the directory `cwd`, as a log names it.
///
/// A deleted worktree is recognised by its place in a repository that is still there. Any other
/// deleted directory is [`Place::Gone`], even inside a repository: a clone deleted inside another one
/// looks the same, and a log filed in the wrong project cannot be moved by sending it again.
///
/// # Errors
///
/// When `git` cannot be run: without it a repository would pass for a plain directory.
pub fn facts_of(cwd: &str) -> anyhow::Result<Place> {
    let dir = Path::new(cwd);
    if !dir.is_absolute() || cwd.contains('\n') {
        return Ok(Place::Gone);
    }
    if dir.is_dir() {
        return Ok(facts(dir)?.map_or(Place::Gone, |(facts, _)| Place::Found(facts)));
    }
    for folder in dir.ancestors() {
        let repository = if folder.ends_with(".claude/worktrees") {
            folder.ancestors().nth(2)
        } else if folder.ends_with(".worktrees") {
            folder.parent()
        } else {
            None
        };
        if let Some(repository) = repository.filter(|r| r.is_dir())
            && let Some((facts, Some(top))) = facts(repository)?
            && physical(repository).as_ref() == Some(&top)
        {
            return Ok(Place::Found(facts));
        }
    }
    Ok(Place::Gone)
}

/// The facts of an existing directory and its working tree's top level, if it is in one; `None` when
/// its path cannot be sent.
fn facts(dir: &Path) -> anyhow::Result<Option<(Facts, Option<String>)>> {
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-dir",
        "--git-common-dir",
        "--show-toplevel",
    ];
    let Some(paths) = git(dir, &args)? else {
        return Ok(physical(dir).map(|root| {
            let (upstream, origin) = (None, None);
            (
                Facts {
                    root,
                    upstream,
                    origin,
                },
                None,
            )
        }));
    };
    // Three lines, unless a path holds a line feed.
    let lines: Vec<&str> = paths.split('\n').collect();
    let [git_dir, common_dir, top] = lines[..] else {
        return Ok(None);
    };
    // A linked worktree is of the main one's project.
    let root = match common_dir.strip_suffix("/.git") {
        Some(main) if git_dir != common_dir => main,
        _ => top,
    };
    let remote = |name| -> anyhow::Result<Option<String>> {
        let url = git(dir, &["remote", "get-url", name])?;
        Ok(url.filter(|u| !u.is_empty()).map(|u| without_userinfo(&u)))
    };
    let facts = Facts {
        root: root.to_owned(),
        upstream: remote("upstream")?,
        origin: remote("origin")?,
    };
    Ok(Some((facts, Some(top.to_owned()))))
}

/// The directory's path without symbolic links, as `git` prints its top levels.
fn physical(dir: &Path) -> Option<String> {
    let path = dir
        .canonicalize()
        .ok()?
        .into_os_string()
        .into_string()
        .ok()?;
    (!path.contains('\n')).then_some(path)
}

/// What `git` answers in `dir`, without its last line feed; `None` when it refuses.
fn git(dir: &Path, args: &[&str]) -> anyhow::Result<Option<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .context("cannot run git, which finds the project of each log")?;
    if !output.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8(output.stdout).ok();
    Ok(text.map(|t| t.strip_suffix('\n').unwrap_or(&t).to_owned()))
}

/// `url` without everything up to its host's last `@`, in both forms a remote takes. The server does
/// it too: this keeps a password off the wire.
fn without_userinfo(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let host = authority.rsplit('@').next().unwrap_or_default();
        return format!("{scheme}://{host}{path}");
    }
    match url.split_once(':') {
        Some((host, path)) if !host.contains('/') => {
            format!("{}:{path}", host.rsplit('@').next().unwrap_or_default())
        }
        _ => url.to_owned(),
    }
}

/// Whether a remote names a host and a repository on it, as `https://host/path` and `host:path` do. A
/// local path, a `file:` URL and a helper's `name::address` do not. The server has the last word.
fn names_a_host(url: &str) -> bool {
    let Some((before, after)) = url.split_once(':') else {
        return false;
    };
    let (host, path) = after.strip_prefix("//").map_or((before, after), |rest| {
        rest.split_once('/').unwrap_or((rest, ""))
    });
    !before.contains('/')
        && !before.eq_ignore_ascii_case("file")
        && !after.starts_with(':')
        && !host.is_empty()
        && !path.trim_matches('/').is_empty()
}

/// `value` with every byte outside 0x21 to 0x7E, and each of `%`, `"` and `\`, as `%HH`.
pub fn encoded(value: &str) -> String {
    use std::fmt::Write as _;
    value.bytes().fold(String::new(), |mut out, byte| {
        if matches!(byte, 0x21..=0x7e) && !matches!(byte, b'%' | b'"' | b'\\') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
        out
    })
}
