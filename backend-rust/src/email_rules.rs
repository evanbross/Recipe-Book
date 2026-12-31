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

// ai: claude-sonnet-5-6 | 2026-12-31
/// Whether the sender `narrow` names is one of those the domain `wide` covers.
fn within(narrow: &str, wide: &str) -> bool {
    if wide.contains('@') {
        return false;
    }
    let subdomain = |name: &str| name.ends_with(&format!(".{wide}"));
    match narrow.split_once('@') {
        Some((_, domain)) => domain == wide || subdomain(domain),
        None => subdomain(narrow),
    }
}

// ai: claude-sonnet-5-6 | 2026-12-31
/// What the sender rules leave out. The more specific rule wins: an "always" for an address or
/// subdomain is an exception to a "never" above it, and a "never" below that exception still holds.
/// (Rules nested any deeper than that leave the sender out.)
struct LeftOut<'a> {
    never: Vec<&'a str>,
    exceptions: Vec<&'a str>,
    never_within_exceptions: Vec<&'a str>,
}

fn left_out(rules: &[SenderRule]) -> LeftOut<'_> {
    let of = |mode: RuleMode| rules.iter().filter(move |rule| rule.mode == mode).map(|rule| rule.pattern.as_str());
    let exceptions: Vec<&str> = of(RuleMode::Always).filter(|always| of(RuleMode::Never).any(|never| within(always, never))).collect();
    let (never_within_exceptions, never) =
        of(RuleMode::Never).partition(|never| exceptions.iter().any(|exception| within(never, exception)));
    LeftOut { never, exceptions, never_within_exceptions }
}

/// `-from:(a OR b)`, or "" for no patterns.
fn not_from(patterns: &[&str]) -> String {
    if patterns.is_empty() { String::new() } else { format!("-from:({})", patterns.join(" OR ")) }
}

// ai: claude-sonnet-5-6 | 2026-12-31
/// The Gmail search terms that leave out every "never" sender, or "" when there are none.
/// Appended to each listing the scan makes.
pub fn never_exclusion(rules: &[SenderRule]) -> String {
    let LeftOut { never, exceptions, never_within_exceptions } = left_out(rules);
    if exceptions.is_empty() {
        return not_from(&never);
    }
    // Braces are Gmail's "or": not a "never" sender, or else one of the exceptions.
    let kept = format!("{{{} from:({})}}", not_from(&never), exceptions.join(" OR "));
    format!("{kept} {}", not_from(&never_within_exceptions)).trim_end().to_owned()
}

// ai: claude-sonnet-5-6 | 2026-12-31
/// The "never" senders in groups small enough to search for: each `(a OR b)` to search from,
/// with the terms that keep the exceptions out of what it finds.
pub fn never_groups(rules: &[SenderRule]) -> Vec<(String, String)> {
    let LeftOut { never, exceptions, never_within_exceptions } = left_out(rules);
    let grouped = |patterns: &[&str], keeping: &str| -> Vec<(String, String)> {
        patterns.chunks(25).map(|group| (format!("({})", group.join(" OR ")), keeping.to_owned())).collect()
    };
    let mut groups = grouped(&never, &not_from(&exceptions));
    groups.extend(grouped(&never_within_exceptions, ""));
    groups
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// What the folder choices say about a Gmail label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderState {
    /// Its mail is scanned.
    Scan,
    /// Its mail is never scanned, even when it is also in a scanned folder.
    Ignore,
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// The state of `label`, decided by the nearest choice on its path: the label itself, else its
/// parent, and so on up (`Cooking/Italian/Pasta` looks at itself, `Cooking/Italian`, `Cooking`).
/// So choosing a folder covers its sublabels, and a choice on a sublabel overrides that for it and
/// what is below it. A name chosen as both scan and ignore is ignored. `None`: nothing chosen
/// covers it, so it is not scanned (and, unlike an ignored folder, does not hold mail back).
pub fn folder_state(label: &str, scan: &[String], ignored: &[String]) -> Option<FolderState> {
    let mut name = label;
    loop {
        if ignored.iter().any(|chosen| chosen == name) {
            return Some(FolderState::Ignore);
        }
        if scan.iter().any(|chosen| chosen == name) {
            return Some(FolderState::Scan);
        }
        name = name.rsplit_once('/')?.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str, mode: RuleMode) -> SenderRule {
        SenderRule { pattern: pattern.to_owned(), mode }
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[test]
    fn never_senders_are_grouped_for_searching() {
        let mut rules: Vec<SenderRule> = (0..30).map(|index| rule(&format!("s{index}.com"), RuleMode::Never)).collect();
        rules.push(rule("kept.com", RuleMode::Always));

        let groups = never_groups(&rules);

        assert_eq!(groups.len(), 2);
        assert!(groups[0].0.starts_with("(s0.com OR s1.com OR "));
        assert_eq!(groups[1], ("(s25.com OR s26.com OR s27.com OR s28.com OR s29.com)".to_owned(), String::new()));
    }

    // ai: claude-sonnet-5-6 | 2026-12-31
    #[test]
    fn a_more_specific_always_is_an_exception_to_a_never() {
        let rules = [
            rule("list.com", RuleMode::Never),
            rule("chef@list.com", RuleMode::Always),
            rule("news.shop.org", RuleMode::Always),
            rule("shop.org", RuleMode::Never),
            rule("ads@news.shop.org", RuleMode::Never),
            rule("notlist.com", RuleMode::Always),
        ];

        assert_eq!(
            never_exclusion(&rules),
            "{-from:(list.com OR shop.org) from:(chef@list.com OR news.shop.org)} -from:(ads@news.shop.org)"
        );
        assert_eq!(
            never_groups(&rules),
            [
                ("(list.com OR shop.org)".to_owned(), "-from:(chef@list.com OR news.shop.org)".to_owned()),
                ("(ads@news.shop.org)".to_owned(), String::new()),
            ]
        );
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
            "",
            "   ",
            "@",
            "com",
            "example",
            "a b.com",
            "a.com OR b.com",
            "a.com)",
            "(a.com",
            "\"a.com\"",
            "a.com\nb.com",
            "from:a.com",
            "-a.com",
            ".a.com",
            "a..com",
            "a.com.",
            "a-.com",
            "x@@y.com",
            "a@b@c.com",
            "chef@",
            "chef@com",
            "{a.com}",
            "a.com,b.com",
            "é.com",
            &too_long,
        ] {
            assert!(normalize_pattern(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn one_rule_per_sender_and_the_last_one_sent_wins() {
        let rules = vec![rule("A.com", RuleMode::Always), rule("b.com", RuleMode::Never), rule("@a.com", RuleMode::Never)];
        assert_eq!(normalize_rules(rules), Ok(vec![rule("b.com", RuleMode::Never), rule("a.com", RuleMode::Never)]));
        assert!(
            normalize_rules(vec![rule("fine.com", RuleMode::Always), rule("bad pattern", RuleMode::Always)]).is_err(),
            "one bad rule refuses all"
        );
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

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[test]
    fn a_choice_covers_the_sublabels_but_not_a_label_that_merely_starts_with_its_name() {
        let scan = ["Cooking".to_owned()];
        let ignored = ["Newsletters".to_owned()];
        assert_eq!(folder_state("Cooking", &scan, &ignored), Some(FolderState::Scan));
        assert_eq!(folder_state("Cooking/Italian/Pasta", &scan, &ignored), Some(FolderState::Scan));
        assert_eq!(folder_state("Newsletters/Weekly", &scan, &ignored), Some(FolderState::Ignore));
        assert_eq!(folder_state("Cooking2", &scan, &ignored), None);
        assert_eq!(folder_state("Work/Cooking", &scan, &ignored), None);
        assert_eq!(folder_state("Work", &[], &[]), None);
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[test]
    fn the_nearest_choice_wins_so_a_sublabel_can_be_taken_out_of_a_scanned_folder_and_a_deeper_one_put_back() {
        let scan = ["Cooking".to_owned(), "Cooking/Old/Keep".to_owned()];
        let ignored = ["Cooking/Old".to_owned()];

        assert_eq!(folder_state("Cooking/Italian", &scan, &ignored), Some(FolderState::Scan));
        assert_eq!(folder_state("Cooking/Old", &scan, &ignored), Some(FolderState::Ignore));
        assert_eq!(folder_state("Cooking/Old/2019", &scan, &ignored), Some(FolderState::Ignore));
        assert_eq!(folder_state("Cooking/Old/Keep", &scan, &ignored), Some(FolderState::Scan));
        assert_eq!(folder_state("Cooking/Old/Keep/Deep", &scan, &ignored), Some(FolderState::Scan));
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[test]
    fn a_name_chosen_both_ways_is_ignored_and_a_scanned_folder_can_sit_inside_an_ignored_one() {
        let both = ["Cooking".to_owned()];
        assert_eq!(folder_state("Cooking", &both, &both), Some(FolderState::Ignore));

        let scan = ["Cooking/Italian".to_owned()];
        let ignored = ["Cooking".to_owned()];
        assert_eq!(folder_state("Cooking/Italian", &scan, &ignored), Some(FolderState::Scan));
        assert_eq!(folder_state("Cooking/French", &scan, &ignored), Some(FolderState::Ignore));
    }

    #[test]
    fn rules_are_saved_as_plain_json_with_a_lower_case_mode() {
        let json = serde_json::to_string(&[rule("a.com", RuleMode::Always)]).unwrap();
        assert_eq!(json, r#"[{"pattern":"a.com","mode":"always"}]"#);
        assert!(serde_json::from_str::<Vec<SenderRule>>(r#"[{"pattern":"a.com","mode":"sometimes"}]"#).is_err());
    }
}
