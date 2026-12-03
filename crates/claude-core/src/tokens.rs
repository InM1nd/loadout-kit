/// Rough token estimate: ~4 characters per token. Static estimates are
/// labelled low/medium confidence; `loadout probe` provides exact numbers.
pub fn estimate(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4)
}

#[cfg(test)]
mod tests {
    #[test]
    fn rounds_up() {
        assert_eq!(super::estimate(""), 0);
        assert_eq!(super::estimate("abc"), 1);
        assert_eq!(super::estimate("abcdefgh"), 2);
        assert_eq!(super::estimate("abcdefghi"), 3);
    }
}
