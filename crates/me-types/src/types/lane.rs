//! The session's lane (ADR-0021 §4): the agent's identity, declared by the client
//! at runtime. A slug names a lane; a provisional label does not (C14).

/// Whether `b` may follow a lane's first byte: ASCII alphanumeric or `_ . % -`.
const fn is_lane_rest_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'%' | b'-')
}

/// The session's lane as its client declared it: a slug when the text matches the grammar, a
/// provisional label otherwise (ADR-0021 §4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lane {
    /// A slug: the same string as `~/.local/state/agent-work/<lane>/`.
    Slug(String),
    /// A provisional label: kept as provenance, but no lane for an Audience (C14).
    Provisional(String),
}

impl Lane {
    /// The longest lane, in bytes.
    pub const MAX_BYTES: usize = 256;

    /// Build a lane from the client's declared label: empty, over [`MAX_BYTES`](Self::MAX_BYTES)
    /// bytes, or carrying a control character is rejected with `None`; otherwise the label is a
    /// [`Slug`](Lane::Slug) when it matches `^[A-Za-z0-9_%][A-Za-z0-9_.%-]*$` (first byte
    /// ASCII alphanumeric, `_` or `%`; every later byte ASCII alphanumeric or one of
    /// `_ . % -`), else a [`Provisional`](Lane::Provisional) label.
    #[must_use]
    pub fn new(text: String) -> Option<Self> {
        if text.is_empty() || text.len() > Self::MAX_BYTES || text.chars().any(char::is_control) {
            return None;
        }
        let mut bytes = text.bytes();
        let is_slug = match bytes.next() {
            Some(first) => {
                (first.is_ascii_alphanumeric() || first == b'_' || first == b'%')
                    && bytes.all(is_lane_rest_byte)
            }
            None => false,
        };
        if is_slug {
            Some(Self::Slug(text))
        } else {
            Some(Self::Provisional(text))
        }
    }

    /// The lane's declared text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Slug(text) | Self::Provisional(text) => text,
        }
    }

    /// The lane as an Audience value (ADR-0021 §4, §6): a provisional label is no lane,
    /// so narrowing to it is C14's typed error and it matches no lane Audience.
    #[must_use]
    pub fn slug(&self) -> Option<&str> {
        match self {
            Self::Slug(text) => Some(text),
            Self::Provisional(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_and_provisional_labels_follow_the_grammar() {
        for text in [
            "me-1209",
            "_x",
            "%41",
            "a.b-c_d%e",
            "9932fd5f-1a85-4237-809b-5e6ae329dda1",
        ] {
            let lane = Lane::new(text.to_owned());
            assert!(
                matches!(lane, Some(Lane::Slug(_))),
                "{text:?} should be a Slug"
            );
            assert_eq!(lane.unwrap().as_str(), text);
        }
        for text in ["~ avatar stage", "~x", "-x", ".x", "a b", "a/b", "é"] {
            let lane = Lane::new(text.to_owned());
            assert!(
                matches!(lane, Some(Lane::Provisional(_))),
                "{text:?} should be Provisional"
            );
            assert_eq!(lane.unwrap().as_str(), text);
        }
    }

    #[test]
    fn every_ascii_byte_is_judged_first_and_after() {
        for code in 0x00..=0x7f_u32 {
            let c = char::from_u32(code).unwrap();
            let one_char = c.to_string();
            let after_a = format!("a{c}");
            if c.is_control() {
                assert_eq!(Lane::new(one_char), None, "{code:#04x} first position");
                assert_eq!(Lane::new(after_a), None, "{code:#04x} after 'a'");
                continue;
            }
            let first_is_slug = c.is_ascii_alphanumeric() || c == '_' || c == '%';
            let rest_is_allowed = c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '%' | '-');
            assert_eq!(
                Lane::new(one_char.clone()),
                Some(if first_is_slug {
                    Lane::Slug(one_char)
                } else {
                    Lane::Provisional(one_char)
                }),
                "{code:#04x} first position"
            );
            assert_eq!(
                Lane::new(after_a.clone()),
                Some(if rest_is_allowed {
                    Lane::Slug(after_a)
                } else {
                    Lane::Provisional(after_a)
                }),
                "{code:#04x} after 'a'"
            );
        }
    }

    #[test]
    fn a_lane_is_1_to_256_bytes_without_controls() {
        assert!(Lane::new("a".repeat(256)).is_some());
        assert_eq!(Lane::new("a".repeat(257)), None);
        assert_eq!(Lane::new(String::new()), None);
        assert_eq!(Lane::new("a\nb".to_owned()), None);
        assert_eq!(Lane::new("\u{7f}".to_owned()), None);
        assert_eq!(Lane::new("\u{85}".to_owned()), None);
    }

    #[test]
    fn a_provisional_label_is_no_audience_value() {
        let slug = Lane::new("me-1209".to_owned());
        assert_eq!(slug.unwrap().slug(), Some("me-1209"));
        let provisional = Lane::new("~ avatar stage".to_owned());
        assert_eq!(provisional.unwrap().slug(), None);
    }
}
