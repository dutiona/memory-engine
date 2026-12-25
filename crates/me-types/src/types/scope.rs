/// A node in the hierarchical scope tree.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScopeNode {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub label: String,
    pub depth: i64,
}

/// How to resolve scopes for a search query.
/// Paths are consumer-facing strings (e.g., "user:michael/project:demo").
/// The engine resolves them to internal integer IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeQuery {
    /// Facts at exactly this scope path.
    Exact(String),
    /// Facts at this scope path and all descendants.
    Subtree(String),
    /// Facts at this scope path and all ancestors up to root.
    Ancestors(String),
    /// Facts at ancestors + at this scope path's subtree (full inherited context).
    Inherited(String),
    /// Facts at exactly any of these scope paths: never a descendant, never an ancestor.
    /// A path that does not exist contributes nothing; when none exists the query resolves
    /// to nothing, so an empty set never reaches storage.
    ExactSet(Vec<String>),
}

/// Maximum byte length of a single scope-path segment (label).
pub const MAX_SEGMENT_LEN: usize = 256;

/// Whether `name` is a lowercase DNS label, `[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?`: the
/// machine-name grammar (ADR-0020 §4), so `unscoped:<machine>` is always one scope segment.
#[must_use]
pub fn is_dns_label(name: &[u8]) -> bool {
    let edge = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    match (name.first(), name.last()) {
        (Some(first), Some(last)) => {
            name.len() <= 63
                && edge(first)
                && edge(last)
                && name.iter().all(|b| edge(b) || *b == b'-')
        }
        _ => false,
    }
}

/// A machine's bucket, `unscoped:<machine>`: the top-level node a keyless session of that
/// machine files into (ADR-0021 §6). One definition for the server and the erasure.
#[must_use]
pub fn machine_bucket(machine: &str) -> String {
    format!("unscoped:{machine}")
}

/// The root scope's id: never a Home (ADR-0021 §3).
const ROOT: i64 = 1;

/// One visibility class (ADR-0021 §1): the memories one consolidation unit may read, compare and
/// write (ADR-0022 §3).
///
/// Today a class is one Home, since no Audience is stored yet: the ADR-0021 stage that stores
/// them extends this type, or two classes of one Home would pass for one.
///
/// It can only be made from scope nodes of the right shape, so no read through it is root-wide.
/// The nodes are taken as given: `MemoryEngine::visibility_class` reads them from the store. It
/// does not check who asks: the store has one owner.
///
/// # Examples
///
/// ```
/// use me_types::types::{ScopeNode, VisibilityClass};
///
/// let node = |id, parent, label: &str, depth| ScopeNode {
///     id, parent_id: Some(parent), label: label.into(), depth,
/// };
/// let (alice, p) = (node(2, 1, "user:alice", 1), node(3, 2, "project:p", 2));
/// let class = VisibilityClass::of(&p, &alice).unwrap();
/// assert_eq!(class.home(), 3);
/// assert_eq!(class.readable(), [3, 2]); // its own memories, and the user's as context
/// assert!(VisibilityClass::of(&alice, &p).is_err());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibilityClass {
    home: i64,
    user: i64,
}

impl VisibilityClass {
    /// The class of `home`: the user's own node, a project directly under it, or a machine's
    /// bucket under root.
    ///
    /// # Errors
    ///
    /// The rule the nodes break, as a static reason.
    pub fn of(home: &ScopeNode, user: &ScopeNode) -> std::result::Result<Self, &'static str> {
        let top = |node: &ScopeNode| node.parent_id == Some(ROOT);
        if !top(user) || !user.label.starts_with("user:") {
            return Err("the user of a visibility class is a `user:` scope under root");
        }
        let project = home.parent_id == Some(user.id) && home.label.starts_with("project:");
        let bucket = top(home) && home.label.starts_with("unscoped:");
        if home.id != user.id && !project && !bucket {
            return Err(
                "a Home is the user, a `project:` scope directly under it, or an `unscoped:` scope under root",
            );
        }
        Ok(Self {
            home: home.id,
            user: user.id,
        })
    }

    /// The one scope the class's memories are filed at.
    #[must_use]
    pub const fn home(&self) -> i64 {
        self.home
    }

    /// The scopes a unit of this class may read: its Home, then the user's memories, which every
    /// context reads (ADR-0021 §10) and a unit takes as context only. Never empty.
    #[must_use]
    pub fn readable(&self) -> Vec<i64> {
        if self.home == self.user {
            vec![self.home]
        } else {
            vec![self.home, self.user]
        }
    }
}

/// Validate the *structural* rules a single scope-path segment must satisfy:
/// non-empty, no embedded `/`, and at most [`MAX_SEGMENT_LEN`] bytes.
///
/// This is the single source of truth shared by the two scope APIs that must
/// agree on what a valid segment is: the **write** path (`ScopeStore::ensure_path`,
/// which wraps the failure reason in a `ConflictError::ScopeLabel`) and the **read**
/// path (`ScopeTree::resolve_path`, which maps any failure to `None`). It is homed in
/// `me-types` (L0) so both the `SQLite` backend and the in-memory index depend on it
/// *downward* — this is what keeps the graph/scope ↔ store carve acyclic (Wave 2
/// #816 / S2).
///
/// The "no surrounding whitespace" rule is intentionally *not* enforced here: it is a
/// write-path-only constraint applied by `ScopeStore::validate_label`, so the read
/// path can keep its defensive trim (a segment with incidental whitespace can never
/// match a stored — already-trimmed — label anyway).
///
/// # Errors
///
/// Returns a static reason string when `segment` violates a structural rule.
pub fn validate_segment(segment: &str) -> std::result::Result<(), &'static str> {
    if segment.is_empty() {
        return Err("scope label must not be empty");
    }
    if segment.contains('/') {
        return Err("scope label must not contain '/'");
    }
    if segment.len() > MAX_SEGMENT_LEN {
        return Err("scope label must be at most 256 bytes");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_class_is_one_home_under_one_user() {
        let node = |id: i64, parent_id: Option<i64>, label: &str| ScopeNode {
            id,
            parent_id,
            label: label.into(),
            depth: 0,
        };
        let root = node(1, None, "");
        let alice = node(2, Some(1), "user:alice");
        let bob = node(3, Some(1), "user:bob");
        let p = node(4, Some(2), "project:p");
        let bucket = node(5, Some(1), "unscoped:laptop");
        for (home, readable) in [(&alice, vec![2]), (&p, vec![4, 2]), (&bucket, vec![5, 2])] {
            let class = VisibilityClass::of(home, &alice).unwrap();
            assert_eq!((class.home(), class.readable()), (home.id, readable));
        }

        let session = node(6, Some(4), "session:s");
        let user_session = node(7, Some(2), "session:s");
        let nested = node(8, Some(4), "project:nested");
        let top_project = node(9, Some(1), "project:p");
        let nested_bucket = node(10, Some(2), "unscoped:laptop");
        for (home, user, what) in [
            (&root, &alice, "root is never a Home"),
            (&p, &root, "root is never the user"),
            (&p, &bob, "another user's project"),
            (&bob, &alice, "another user"),
            (&alice, &p, "swapped"),
            (&p, &bucket, "a bucket is no user"),
            (&session, &alice, "a session under a project"),
            (&user_session, &alice, "a session under the user"),
            (&nested, &alice, "a project under a project"),
            (&top_project, &alice, "a project under root"),
            (&nested_bucket, &alice, "a bucket under the user"),
        ] {
            assert!(VisibilityClass::of(home, user).is_err(), "{what}");
        }
    }

    // Unreachable through `ensure_path` and `resolve_path`: both split on '/' first.
    #[test]
    fn validate_segment_rejects_a_slash() {
        assert_eq!(
            validate_segment("a/b"),
            Err("scope label must not contain '/'")
        );
    }
}
