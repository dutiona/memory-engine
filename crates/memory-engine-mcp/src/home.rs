//! Homes: where a memory is filed and what a session reads (ADR-0020 §7, ADR-0021 §3).

use std::fmt;

use crate::auth::Machine;
use crate::project::ProjectKey;

/// The owner, `user:<user>` in the scope tree: a server setting (ADR-0020 §7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User(String);

impl User {
    /// Accept a lowercase DNS label, the machine-name grammar of ADR-0020 §4, so that
    /// `user:<user>` is always one valid scope segment.
    ///
    /// # Errors
    ///
    /// The reason `value` is not a user name.
    pub fn parse(value: &str) -> Result<Self, String> {
        if crate::auth::is_dns_label(value.as_bytes()) {
            Ok(Self(value.to_owned()))
        } else {
            Err(format!(
                "a user is a lowercase DNS label, [a-z0-9]([a-z0-9-]{{0,61}}[a-z0-9])?: {value:?}"
            ))
        }
    }
}

impl fmt::Display for User {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A Home: the one scope node a memory is filed at (ADR-0021 §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Home {
    /// The user level, `user:<user>`.
    User,
    /// A project, `user:<user>/project:<label>`.
    Project(ProjectKey),
    /// A machine's bucket, `unscoped:<machine>`, a top-level node no query rooted at the
    /// user reaches.
    Bucket(Machine),
}

impl Home {
    /// A session's own Home: its project, else its machine's bucket.
    pub(crate) fn own(key: Option<ProjectKey>, machine: &Machine) -> Self {
        key.map_or_else(|| Self::Bucket(machine.clone()), Self::Project)
    }

    /// How `recall` names the Home in a result's scope: `user`, the key, or `unscoped`.
    pub(crate) fn scope_label(&self) -> &str {
        match self {
            Self::User => "user",
            Self::Project(key) => key.as_str(),
            Self::Bucket(_) => "unscoped",
        }
    }

    /// The Home in a receipt's words: `user`, `project <key>`, or `unscoped on <machine>`.
    pub(crate) fn words(&self) -> String {
        match self {
            Self::User => "user".to_owned(),
            Self::Project(key) => format!("project {key}"),
            Self::Bucket(machine) => format!("unscoped on {}", machine.as_str()),
        }
    }

    /// The Home's scope path.
    pub(crate) fn path(&self, user: &User) -> String {
        match self {
            Self::User => format!("user:{user}"),
            Self::Project(key) => format!("user:{user}/project:{}", key.label()),
            Self::Bucket(machine) => memory_engine::types::machine_bucket(machine.as_str()),
        }
    }
}

/// Whether the scope path `own` is a machine's bucket: the Home of a session without a project.
pub(crate) fn is_bucket(own: &str) -> bool {
    own.starts_with(&memory_engine::types::machine_bucket(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alice() -> User {
        User::parse("alice").unwrap()
    }

    #[test]
    fn homes_render_their_paths() {
        let key = ProjectKey::new("github.com/example/project").unwrap();
        assert_eq!(Home::User.path(&alice()), "user:alice");
        assert_eq!(
            Home::Project(key).path(&alice()),
            "user:alice/project:github.com%2Fexample%2Fproject"
        );
        assert_eq!(
            Home::Bucket(Machine::named("laptop")).path(&alice()),
            "unscoped:laptop"
        );
    }

    #[test]
    fn a_user_is_a_lowercase_dns_label() {
        assert!(User::parse("alice").is_ok());
        assert!(User::parse(&"a".repeat(63)).is_ok());
        for bad in ["", "Alice", "a/b", "-a", "a-", &"a".repeat(64)] {
            assert!(User::parse(bad).is_err(), "{bad:?}");
        }
    }
}
