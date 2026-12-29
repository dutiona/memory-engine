//! The project of a session log's folder (`src/project.rs`, #1172).
//!
//! A test program of its own, because it starts `git` and the plugin's hook: until a child has started, it holds the
//! files its parent has open, a store's lock included, so beside the unit tests of the store it made one of them fail.

#[path = "../src/project.rs"]
mod project;

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use tempfile::TempDir;

use project::{Facts, Place, facts_of, parse_dev_root};

const REMOTE: &str = "https://example.com/alice/demo.git";

fn run(dir: &Path, args: &[&str]) {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let config = [
        "-c",
        "commit.gpgsign=false",
        "-c",
        "init.defaultBranch=main",
    ];
    let all: Vec<&str> = [&identity[..], &config, args].concat();
    let done = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(all)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(done.status.success(), "git {args:?}: {done:?}");
}

/// A repository with a commit at `path` under a new directory.
fn repository(dir: &TempDir, path: &str) -> String {
    let repo = dir.path().canonicalize().unwrap().join(path);
    std::fs::create_dir_all(&repo).unwrap();
    run(&repo, &["init", "-q"]);
    run(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
    repo.to_str().unwrap().to_owned()
}

/// The value of the header `name`, without its `ME-Project-`.
fn fact(facts: &Facts, name: &str) -> Option<String> {
    let headers = facts.headers(None);
    let found = headers.into_iter().find(|(n, _)| n.ends_with(name));
    found.map(|(_, value)| value)
}

fn found(cwd: &str) -> Facts {
    match facts_of(cwd).unwrap() {
        Place::Found(facts) => facts,
        Place::Gone => panic!("{cwd} is gone"),
    }
}

#[test]
fn a_repository_gives_its_remotes() {
    let dir = TempDir::new().unwrap();
    let repo = repository(&dir, "demo");
    let path = Path::new(&repo);
    run(
        path,
        &[
            "remote",
            "add",
            "origin",
            "https://bob:secret@example.com/bob/demo.git",
        ],
    );
    run(
        path,
        &[
            "remote",
            "add",
            "upstream",
            "git@example.com:alice/demo.git",
        ],
    );
    std::fs::create_dir(path.join("src")).unwrap();
    let facts = found(&format!("{repo}/src"));
    assert_eq!(fact(&facts, "Root"), Some(repo));
    let upstream = fact(&facts, "Upstream-Url");
    assert_eq!(upstream.as_deref(), Some("example.com:alice/demo.git"));
    let origin = fact(&facts, "Origin-Url");
    assert_eq!(origin.as_deref(), Some("https://example.com/bob/demo.git"));
    assert!(facts.has_remote());
}

#[test]
fn a_linked_worktree_gives_the_main_tree() {
    let dir = TempDir::new().unwrap();
    let repo = repository(&dir, "demo");
    run(Path::new(&repo), &["worktree", "add", "-q", "../linked"]);
    let linked = Path::new(&repo).with_file_name("linked");
    assert_eq!(fact(&found(linked.to_str().unwrap()), "Root"), Some(repo));
}

#[test]
fn a_plain_folder_gives_its_path() {
    let dir = TempDir::new().unwrap();
    let folder = dir.path().canonicalize().unwrap().join("notes of été");
    std::fs::create_dir(&folder).unwrap();
    let facts = found(folder.to_str().unwrap());
    assert!(!facts.has_remote());
    let headers = facts.headers(Some("/home/alice/dev"));
    assert!(headers[0].1.ends_with("/notes%20of%20%C3%A9t%C3%A9"));
    assert_eq!(
        headers[1..],
        [("ME-Project-Dev-Root", "/home/alice/dev".to_owned())]
    );
}

#[test]
fn a_deleted_worktree_gives_its_repository() {
    let dir = TempDir::new().unwrap();
    let repo = repository(&dir, "demo");
    run(Path::new(&repo), &["remote", "add", "origin", REMOTE]);
    for place in [".worktrees/fix/a", ".claude/worktrees/b/src"] {
        let facts = found(&format!("{repo}/{place}"));
        assert_eq!(fact(&facts, "Root").as_ref(), Some(&repo));
        assert_eq!(fact(&facts, "Origin-Url").as_deref(), Some(REMOTE));
    }
    // The folder above must be the repository's top, not a folder inside another one.
    assert_eq!(
        facts_of(&format!("{repo}/vendor/.worktrees/a")).unwrap(),
        Place::Gone
    );
    std::fs::create_dir(format!("{repo}/vendor")).unwrap();
    assert_eq!(
        facts_of(&format!("{repo}/vendor/.worktrees/a")).unwrap(),
        Place::Gone
    );
}

#[test]
fn a_deleted_clone_inside_a_repository_is_gone() {
    let dir = TempDir::new().unwrap();
    let repo = repository(&dir, "demo");
    assert_eq!(facts_of(&format!("{repo}/clone")).unwrap(), Place::Gone);
}

#[test]
fn a_deleted_folder_is_gone() {
    let dir = TempDir::new().unwrap();
    let folder = dir.path().join("away");
    assert_eq!(facts_of(folder.to_str().unwrap()).unwrap(), Place::Gone);
    assert_eq!(facts_of("not/absolute").unwrap(), Place::Gone);
}

#[test]
fn a_repository_without_remotes_needs_the_dev_root() {
    let dir = TempDir::new().unwrap();
    let repo = repository(&dir, "demo");
    assert!(!found(&repo).has_remote());
    for (url, usable) in [
        ("/srv/git/demo.git", false),
        ("../demo", false),
        ("file:///srv/git/demo.git", false),
        ("ext::sh -c x", false),
        ("https://example.com", false),
        ("https://example.com/", false),
        ("example.com:", false),
        ("example.com:demo.git", true),
        (REMOTE, true),
    ] {
        run(Path::new(&repo), &["config", "remote.origin.url", url]);
        assert_eq!(found(&repo).has_remote(), usable, "{url}");
    }
}

#[test]
fn a_dev_root_is_its_own_encoding() {
    assert_eq!(
        parse_dev_root("/home/alice/dev").unwrap(),
        "/home/alice/dev"
    );
    for bad in ["dev", "", "/home/my dev", "/home/50%", "/home/été"] {
        assert!(parse_dev_root(bad).is_err(), "{bad}");
    }
}

/// The plugin's hook and this code, on the same folders, send the same project; the hook alone
/// sends the branch.
#[test]
fn the_plugin_and_the_cli_send_the_same_project() {
    let hook = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../plugins/memory-engine/libexec/me-hook"
    );
    let dir = TempDir::new().unwrap();
    let secrets = dir.path().join(".config/memory-engine/secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    std::fs::write(secrets.join("token"), format!("me_{}\n", "a".repeat(32))).unwrap();

    let repo = repository(&dir, "it's a \"demo\" 100%");
    let path = Path::new(&repo);
    run(
        path,
        &[
            "remote",
            "add",
            "origin",
            "ssh://git@example.com:22/été/demo",
        ],
    );
    run(
        path,
        &[
            "remote",
            "add",
            "upstream",
            "bob@example.com:alice/demo.git",
        ],
    );
    run(path, &["worktree", "add", "-q", "../linked"]);
    let linked = path.with_file_name("linked");
    let plain = path.with_file_name("plain folder");
    std::fs::create_dir_all(plain.join("inside")).unwrap();
    let link = path.with_file_name("link");
    std::os::unix::fs::symlink(&plain, &link).unwrap();

    for cwd in [path, &linked, &plain, &plain.join("inside"), &link] {
        let mut child = Command::new("/bin/sh")
            .args([hook, "headers", "me"])
            .env("HOME", dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let cwd = cwd.to_str().unwrap();
        writeln!(child.stdin.take().unwrap(), "{cwd}").unwrap();
        let output = child.wait_with_output().unwrap();
        let sent: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&output.stdout).unwrap();
        let mut theirs: Vec<(&str, &str)> = sent
            .iter()
            .filter(|(name, _)| name.starts_with("ME-Project-") && *name != "ME-Project-Branch")
            .map(|(name, value)| (name.as_str(), value.as_str().unwrap()))
            .collect();
        let ours = found(cwd).headers(None);
        let mut ours: Vec<(&str, &str)> = ours.iter().map(|(n, v)| (*n, v.as_str())).collect();
        ours.sort_unstable();
        theirs.sort_unstable();
        assert_eq!(ours, theirs, "{cwd}");
    }
}
