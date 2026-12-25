//! Which bytes of a memory a `recall` answer shows (ADR-0020 §8).

/// The character boundary of `text` at or below `at`.
pub fn floor(text: &str, at: usize) -> usize {
    (0..=at.min(text.len()))
        .rfind(|&i| text.is_char_boundary(i))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_is_the_boundary_at_or_below() {
        let text = "aé🦀";
        assert_eq!(
            (0..=9).map(|at| floor(text, at)).collect::<Vec<_>>(),
            [0, 1, 1, 3, 3, 3, 3, 7, 7, 7]
        );
    }
}
