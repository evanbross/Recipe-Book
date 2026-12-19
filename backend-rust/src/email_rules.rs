//! What a household can tell the email scan beyond "scan these labels": folders to ignore,
//! and senders (an address or a whole domain) to always scan or never scan.
//!
//! Gmail does the filtering: a rule becomes part of the search the scan sends (`from:…`,
//! `-from:(…)`), so mail from an ignored sender is never even listed. That makes the
//! pattern the one thing that has to be safe to put in a search, which is why it is checked
//! so tightly here: letters, digits and `. - _ + @` only, so a pattern can't carry a quote,
//! a bracket or an `OR` that would change what the search means.

use serde::{Deserialize, Serialize};

// ai: claude-sonnet-5-5 | 2026-12-19
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleMode {
    /// Scan this sender's mail wherever it is in the mailbox, not only in the chosen labels.
    Always,
    /// Never scan this sender's mail, even in a chosen label.
    Never,
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// A sender to always or never scan. `pattern` is an address (`chef@example.com`) or a
/// domain (`example.com`, which also covers its subdomains), lower case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderRule {
    pub pattern: String,
    pub mode: RuleMode,
}

const PATTERN_HELP: &str = "Enter an email address or a domain, such as chef@example.com or example.com.";
const MAX_PATTERN_CHARS: usize = 254;

// ai: claude-sonnet-5-5 | 2026-12-19
/// The canonical form of what the user typed (trimmed, lower case, no leading `@`), or what
/// is wrong with it.
pub fn normalize_pattern(raw: &str) -> Result<String, &'static str> {
    let pattern = raw.trim().trim_start_matches('@').to_lowercase();
    if pattern.is_empty() || pattern.len() > MAX_PATTERN_CHARS {
        return Err(PATTERN_HELP);
    }
    let allowed = |character: char| character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | '+' | '@');
    if !pattern.chars().all(allowed) || pattern.matches('@').count() > 1 {
        return Err(PATTERN_HELP);
    }
    let (local, domain) = match pattern.split_once('@') {
        Some((local, domain)) => (Some(local), domain),
        None => (None, pattern.as_str()),
    };
    if local.is_some_and(|local| local.is_empty() || local.starts_with(['-', '.'])) {
        return Err(PATTERN_HELP);
    }
    let labels: Vec<&str> = domain.split('.').collect();
    let well_formed = labels.len() >= 2 && labels.iter().all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'));
    if !well_formed {
        return Err(PATTERN_HELP);
    }
    Ok(pattern)
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// The rules as they will be saved: each pattern in canonical form, and one rule per
/// pattern (the last one sent wins, so changing a sender's mode is a replace, not a conflict).
pub fn normalize_rules(rules: Vec<SenderRule>) -> Result<Vec<SenderRule>, &'static str> {
    let mut kept: Vec<SenderRule> = Vec::new();
    for rule in rules {
        let pattern = normalize_pattern(&rule.pattern)?;
        kept.retain(|existing| existing.pattern != pattern);
        kept.push(SenderRule { pattern, mode: rule.mode });
    }
    Ok(kept)
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Label names trimmed, blanks dropped, each name once, in the order given.
pub fn normalize_names(names: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for name in names.iter().map(|name| name.trim()).filter(|name| !name.is_empty()) {
        if !kept.iter().any(|existing| existing == name) {
            kept.push(name.to_owned());
        }
    }
    kept
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// The Gmail search terms that leave out every "never" sender, or "" when there are none.
/// Appended to each listing the scan makes.
pub fn never_exclusion(rules: &[SenderRule]) -> String {
    let patterns: Vec<&str> = rules.iter().filter(|rule| rule.mode == RuleMode::Never).map(|rule| rule.pattern.as_str()).collect();
    if patterns.is_empty() { String::new() } else { format!("-from:({})", patterns.join(" OR ")) }
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// True when `label` is one of the `ignored` labels or lies under one (`Cooking/Italian`
/// is under `Cooking`).
pub fn is_ignored(label: &str, ignored: &[String]) -> bool {
    ignored.iter().any(|name| label == name || label.strip_prefix(name.as_str()).is_some_and(|rest| rest.starts_with('/')))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str, mode: RuleMode) -> SenderRule {
        SenderRule { pattern: pattern.to_owned(), mode }
    }

    #[test]
    fn a_pattern_is_an_address_or_a_domain_in_lower_case() {
        for (typed, saved) in [
            ("seriouseats.com", "seriouseats.com"),
            ("  @SeriousEats.com ", "seriouseats.com"),
            ("Chef.Name+news@News.Example.co.uk", "chef.name+news@news.example.co.uk"),
            ("a_b-c@x-y.io", "a_b-c@x-y.io"),
        ] {
            assert_eq!(normalize_pattern(typed), Ok(saved.to_owned()), "{typed}");
        }
    }

    #[test]
    fn a_pattern_that_could_change_a_gmail_search_or_is_not_a_domain_is_refused() {
        let too_long = format!("{}.com", "a".repeat(260));
        for bad in [
            "", "   ", "@", "com", "example", "a b.com", "a.com OR b.com", "a.com)", "(a.com", "\"a.com\"", "a.com\nb.com",
            "from:a.com", "-a.com", ".a.com", "a..com", "a.com.", "a-.com", "x@@y.com", "a@b@c.com", "chef@", "chef@com",
            "{a.com}", "a.com,b.com", "é.com", &too_long,
        ] {
            assert!(normalize_pattern(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn one_rule_per_sender_and_the_last_one_sent_wins() {
        let rules = vec![
            rule("A.com", RuleMode::Always),
            rule("b.com", RuleMode::Never),
            rule("@a.com", RuleMode::Never),
        ];
        assert_eq!(normalize_rules(rules), Ok(vec![rule("b.com", RuleMode::Never), rule("a.com", RuleMode::Never)]));
        assert!(normalize_rules(vec![rule("fine.com", RuleMode::Always), rule("bad pattern", RuleMode::Always)]).is_err(), "one bad rule refuses all");
    }

    #[test]
    fn label_names_are_trimmed_and_listed_once() {
        let names = ["  Dinner ", "", "Cooking", "Dinner", "   "].map(String::from);
        assert_eq!(normalize_names(&names), ["Dinner", "Cooking"].map(String::from));
    }

    #[test]
    fn only_never_senders_are_left_out_of_a_search() {
        assert_eq!(never_exclusion(&[]), "");
        assert_eq!(never_exclusion(&[rule("a.com", RuleMode::Always)]), "");
        let rules = [rule("a.com", RuleMode::Never), rule("b.com", RuleMode::Always), rule("c@d.org", RuleMode::Never)];
        assert_eq!(never_exclusion(&rules), "-from:(a.com OR c@d.org)");
    }

    #[test]
    fn an_ignored_label_covers_its_sublabels_but_not_a_label_that_merely_starts_with_its_name() {
        let ignored = ["Newsletters".to_owned()];
        assert!(is_ignored("Newsletters", &ignored));
        assert!(is_ignored("Newsletters/Weekly", &ignored));
        assert!(!is_ignored("Newsletters2", &ignored));
        assert!(!is_ignored("Cooking/Newsletters", &ignored));
        assert!(!is_ignored("Cooking", &[]));
    }

    #[test]
    fn rules_are_saved_as_plain_json_with_a_lower_case_mode() {
        let json = serde_json::to_string(&[rule("a.com", RuleMode::Always)]).unwrap();
        assert_eq!(json, r#"[{"pattern":"a.com","mode":"always"}]"#);
        assert!(serde_json::from_str::<Vec<SenderRule>>(r#"[{"pattern":"a.com","mode":"sometimes"}]"#).is_err());
    }
}
