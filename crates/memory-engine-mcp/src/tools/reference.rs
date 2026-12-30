//! A ticket of the caller's project, named in a text (#1411, ADR-0020 as amended): `#1234`,
//! `issue 1234`, `owner/repo#1234` when it is this project's, or its URL. One function reads
//! the query and every stored text, so "names the ticket" means the same on both sides.

use crate::project::ProjectKey;

/// The numbers of the tickets of `own` that `text` names, in the order they stand.
///
/// A reference to another repository is not this project's, and a bare number is no reference.
#[allow(dead_code)]
pub(crate) fn tickets<'a>(text: &'a str, own: &ProjectKey) -> Vec<&'a str> {
    let _ = (text, own);
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own() -> ProjectKey {
        ProjectKey::new("example.com/example/proj").unwrap()
    }

    #[test]
    fn a_reference_to_the_projects_ticket_is_recognised() {
        for text in [
            "see #1234.",
            "(#1234)",
            "PR 1234",
            "PR#1234",
            "Pull request 1234",
            "issue #1234",
            "example/proj#1234",
            "Example/Proj#1234",
            "https://example.com/example/proj/issues/1234",
            "https://example.com:8443/example/proj/pull/1234/files",
            "(see https://example.com/example/proj/issues/1234).",
        ] {
            assert_eq!(tickets(text, &own()), ["1234"], "{text}");
        }
    }

    #[test]
    fn anything_else_is_no_reference() {
        for text in [
            "1234",
            "#12345",
            "#1234a",
            "#01234",
            "&#1234;",
            "abc#1234",
            "_#1234_",
            "1234 ms",
            "port 1234",
            "tissue 1234",
            "v1234",
            "proj#1234",
            "other/proj#1234",
            "other/repo#1234",
            "https://example.com/other/proj/issues/1234",
            "https://example.com/example/proj#1234",
            "issue-1234",
            "GH-1234",
        ] {
            assert!(!tickets(text, &own()).contains(&"1234"), "{text}");
        }
    }

    #[test]
    fn every_ticket_named_is_given_in_order() {
        let text = "PR 77 closes #1234 (see example/proj#9, not other/proj#5)";
        assert_eq!(tickets(text, &own()), ["77", "1234", "9"]);
    }
}
