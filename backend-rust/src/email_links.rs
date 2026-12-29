//! Finding the recipe links in a newsletter. Port of
//! `backend/app/services/email_link_extractor.py`: two heuristics, no per-sender parsers.
//!
//! Tier 1 is link text that reads like a "Get recipe" button (high confidence); tier 2 is an
//! address whose path contains `/recipe/` or `/recipes/`. Tier 1 comes first so the likeliest
//! pages are fetched first.

use std::borrow::Cow;
use std::collections::HashSet;

use percent_encoding::percent_decode_str;
use scraper::{Html, Selector};

/// Link texts that are a recipe button, lower-cased, without trailing periods.
const CTA_TEXTS: [&str; 14] = [
    "get recipe",
    "get the recipe",
    "go to recipe",
    "go to the recipe",
    "see recipe",
    "see the recipe",
    "view recipe",
    "view the recipe",
    "full recipe",
    "read the full recipe",
    "read more",
    "try this recipe",
    "make this recipe",
    "recipe",
];

/// Phrases that make a link a recipe link wherever they sit in its text.
const CTA_CONTAINS: [&str; 3] = ["access the article", "access the recipe", "find the recipe"];

const RECIPE_PATH_SEGMENTS: [&str; 2] = ["/recipe/", "/recipes/"];

/// Tracking and housekeeping links, never recipes.
const NOISE_SUBSTRINGS: [&str; 10] =
    ["unsubscribe", "manage-pref", "optout", "opt-out", "click.em.", "email.mg.", "trk.", "tracking", "mailchimp", "klaviyo"];

const MAX_LINKS: usize = 30; // ai: claude-sonnet-5-6 | 2026-12-27

/// `urlparse(href)`'s `(scheme, netloc, path)`: the address up to its query, with a trailing
/// `;params` cut from the last path segment, as Python does.
pub fn split_address(href: &str) -> (&str, &str, &str) {
    let (scheme, rest) = href.split_once("://").unwrap_or(("", href));
    let end_of_netloc = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (netloc, after) = rest.split_at(end_of_netloc);
    let end_of_path = after.find(['?', '#']).unwrap_or(after.len());
    let path = &after[..end_of_path];
    let params_from =
        if path.contains('/') { path.rfind('/').and_then(|slash| path[slash..].find(';').map(|at| slash + at)) } else { path.find(';') };
    (scheme, netloc, &path[..params_from.unwrap_or(path.len())])
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// Where a click-tracking link really leads, when it carries the address percent-encoded as
/// one path segment (`https://x.awstrack.me/L0/https:%2F%2Fsite.com%2Frecipes%2Fsoup/1/...`,
/// as Amazon SES writes it). Any other link is returned as it is.
fn destination(href: &str) -> Cow<'_, str> {
    href.split('/')
        .skip(3)
        .find(|segment| {
            let lower = segment.to_ascii_lowercase();
            lower.starts_with("https:%2f%2f") || lower.starts_with("http:%2f%2f")
        })
        .map_or(Cow::Borrowed(href), |segment| percent_decode_str(segment).decode_utf8_lossy())
}

/// Up to ten distinct likely recipe-page addresses from the email's HTML: button-like links
/// first, then `/recipe/` paths. Two addresses that differ only in query, fragment or a
/// trailing slash are one.
pub fn extract_recipe_links(html: &str) -> Vec<String> {
    if html.is_empty() {
        return Vec::new();
    }
    let document = Html::parse_document(html);
    let anchors = Selector::parse("a[href]").expect("a constant selector is valid");
    let mut tier_one: Vec<String> = Vec::new();
    let mut tier_two: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for anchor in document.select(&anchors) {
        let written = anchor.value().attr("href").unwrap_or_default().trim();
        if !(written.starts_with("http://") || written.starts_with("https://")) {
            continue;
        }
        let unwrapped = destination(written);
        let href: &str = &unwrapped;
        let lower_href = href.to_lowercase();
        if NOISE_SUBSTRINGS.iter().any(|noise| lower_href.contains(noise)) {
            continue;
        }
        let (scheme, netloc, path) = split_address(href);
        let canonical = format!("{scheme}://{netloc}{path}").trim_end_matches('/').to_owned();
        if seen.contains(&canonical) {
            continue;
        }
        // BeautifulSoup's `get_text(" ", strip=True)`: each text piece trimmed, empties dropped.
        let text = anchor.text().map(str::trim).filter(|piece| !piece.is_empty()).collect::<Vec<_>>().join(" ");
        let link_text = text.to_lowercase();
        let link_text = link_text.trim().trim_matches('.').trim();
        let is_cta = CTA_TEXTS.contains(&link_text) || CTA_CONTAINS.iter().any(|phrase| link_text.contains(phrase));
        if is_cta {
            seen.insert(canonical);
            tier_one.push(href.to_owned());
        } else if RECIPE_PATH_SEGMENTS.iter().any(|segment| path.to_lowercase().contains(segment)) {
            seen.insert(canonical);
            tier_two.push(href.to_owned());
        }
    }

    let mut links = tier_one;
    links.extend(tier_two);
    if links.len() > MAX_LINKS {
        tracing::debug!("Email link extractor: capping {} candidates to {MAX_LINKS}", links.len());
        links.truncate(MAX_LINKS);
    }
    if !links.is_empty() {
        tracing::info!("Email link extractor: found {} recipe URL(s)", links.len());
    }
    links
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn a(href: &str, text: &str) -> String {
        format!("<a href=\"{href}\">{text}</a>")
    }

    #[test]
    fn button_links_come_before_path_links() {
        let html = a("https://site.com/recipes/soup", "Soup") + &a("https://other.com/cake", "Get the Recipe");

        assert_eq!(extract_recipe_links(&html), ["https://other.com/cake", "https://site.com/recipes/soup"]);
    }

    #[test]
    fn button_text_ignores_case_and_a_trailing_period_and_phrases_match_inside_sentences() {
        assert_eq!(extract_recipe_links(&a("https://a.com/x", "VIEW RECIPE.")), ["https://a.com/x"]);
        assert_eq!(
            extract_recipe_links(&a("https://a.com/article", "you can access the article and video here")),
            ["https://a.com/article"]
        );
    }

    #[test]
    fn unrelated_relative_mailto_tracking_and_unsubscribe_links_are_ignored() {
        let html = a("https://a.com/about", "About us")
            + &a("https://a.com/shop", "Shop now")
            + &a("/recipes/soup", "Get recipe")
            + &a("mailto:x@y.com", "Get recipe")
            + &a("https://click.em.site.com/recipes/soup", "Get recipe")
            + &a("https://site.com/unsubscribe?u=1", "recipe");

        assert!(extract_recipe_links(&html).is_empty());
    }

    #[test]
    fn addresses_differing_only_in_query_fragment_or_trailing_slash_are_one_and_the_first_wins() {
        let html = a("https://a.com/recipes/soup?utm=1", "Get recipe") + &a("https://a.com/recipes/soup/#top", "Soup");

        assert_eq!(extract_recipe_links(&html), ["https://a.com/recipes/soup?utm=1"]);
    }

    #[test]
    fn at_most_thirty_are_returned_in_order() {
        let html: String = (0..35).map(|index| a(&format!("https://a.com/recipes/{index}"), &format!("r{index}"))).collect();

        let links = extract_recipe_links(&html);

        assert_eq!(links.len(), 30);
        assert_eq!(links[0], "https://a.com/recipes/0");
        assert_eq!(links[29], "https://a.com/recipes/29");
    }

    #[test]
    fn link_text_is_the_trimmed_pieces_joined_by_a_space_so_nested_markup_still_matches() {
        let html = r#"<a href="https://a.com/x"><span> Get </span><b>recipe</b></a>"#;

        assert_eq!(extract_recipe_links(html), ["https://a.com/x"]);
    }

    #[test]
    fn an_empty_document_or_no_links_gives_nothing() {
        assert!(extract_recipe_links("").is_empty());
        assert!(extract_recipe_links("<p>No links here</p>").is_empty());
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[test]
    fn a_tracking_link_carrying_its_destination_is_unwrapped() {
        let wrap = |encoded: &str| format!("https://abc.r.eu-central-1.awstrack.me/L0/{encoded}/1/0107-000000/sig=258");
        let html = a(&wrap("https:%2F%2Fwurstcircle.com%2Frecipes%2Faspic%2F%3Fwc_reader=1%26utm_source=newsletter"), "blog post here")
            + &a(&wrap("https:%2F%2Fplunk.example.com%2Funsubscribe%2F1"), "recipe")
            + &a(&wrap("https:%2F%2Fwurstcircle.com%2Fbooks-courses%2F"), "my books");

        assert_eq!(extract_recipe_links(&html), ["https://wurstcircle.com/recipes/aspic/?wc_reader=1&utm_source=newsletter"]);
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[test]
    fn the_links_found_match_the_recorded_ones() {
        let newsletter = [
            a("https://www.seriouseats.com/x?utm=1", "Read more"),
            a("https://nyt.com/recipes/pasta;sess=1?x", "Pasta"),
            a("https://nyt.com/recipes/pasta/", "Pasta again"),
            a("https://site.com/p/9", "<b>Get</b> <i>recipe</i>"),
            a("https://site.com/p/10", "Full  recipe..."),
            a("HTTPS://UPPER.com/recipes/a", "Upper"),
            a("https://Mixed.com/Recipes/B", "Mixed"),
            a("https://x.com/y", "access the recipe here"),
            a("https://trk.example.com/recipes/z", "Get recipe"),
            a("", "Empty"),
        ]
        .concat();
        let samples =
            [newsletter, a("https://a.com/recipe/1", "x") + &a("https://a.com/recipe/1?a=b", "y"), String::new(), "<p>none</p>".to_owned()];
        // ai: claude-sonnet-5-6 | 2026-12-28
        // Recorded from the retired Python backend, so behaviour stays what it was.
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("test_fixtures/email_links.json")).expect("the recorded results");

        let ours: Vec<Vec<String>> = samples.iter().map(|html| extract_recipe_links(html)).collect();

        assert_eq!(json!(ours), expected);
    }

    #[test]
    fn the_path_is_what_python_urlparse_calls_it() {
        assert_eq!(split_address("https://a.com/recipes/x;jsessionid=1?q=2#f"), ("https", "a.com", "/recipes/x"));
        assert_eq!(split_address("https://a.com"), ("https", "a.com", ""));
        assert_eq!(split_address("https://user@a.com:8080/p?x"), ("https", "user@a.com:8080", "/p"));
        assert_eq!(split_address("https://a.com?x=1"), ("https", "a.com", ""));
    }
}
