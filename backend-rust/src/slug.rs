use unicode_normalization::UnicodeNormalization;

/// Longest slug the `tags` and `tag_categories` slug columns hold.
const SLUG_MAX_LENGTH: usize = 100;

// ai: claude-sonnet-5-5 | 2026-12-17
/// Port of `slugify` in backend/app/services/slugs.py, the one place tag and category
/// slugs are derived: accents fold to ASCII, every other run of non-alphanumerics becomes
/// a single hyphen, and a name with no ASCII letters or digits gives `""`.
pub fn slugify(name: &str) -> String {
    let mut slug = String::new();
    // NFKD, then drop non-ASCII (Python: `.encode("ascii", "ignore")`), so "a€b" is "ab".
    for character in name.nfkd().filter(char::is_ascii) {
        let lower = character.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            slug.push(lower);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let trimmed = slug.trim_matches('-');
    // ASCII only by now, so byte and character counts agree.
    let truncated = &trimmed[..trimmed.len().min(SLUG_MAX_LENGTH)];
    truncated.trim_end_matches('-').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values are the output of the Python slugify for the same input.
    #[test]
    fn matches_the_python_slugify() {
        for (input, expected) in [
            ("Crème Brûlée", "creme-brulee"),
            ("Quick & Easy", "quick-easy"),
            ("  --Hello,   World!!  ", "hello-world"),
            ("日本語", ""),
            ("a€b", "ab"),
            ("ÀÉÎÕÜ ñ ß", "aeiou-n"),
            ("ﬁsh ½ cup", "fish-12-cup"),
            ("Gluten-Free", "gluten-free"),
            ("100% Beef", "100-beef"),
            ("", ""),
            ("---", ""),
        ] {
            assert_eq!(slugify(input), expected, "slugify({input:?})");
        }
    }

    #[test]
    fn truncates_to_100_characters_without_a_trailing_hyphen() {
        assert_eq!(slugify(&"x".repeat(150)), "x".repeat(100));
        let slug = slugify(&"ab-".repeat(40));
        assert_eq!(slug.len(), 100);
        assert!(!slug.ends_with('-'));
    }
}
