/*!
 * Copyright (c) 2027 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */

//! Cleaning the HTML that pages put inside their structured recipe data. `marked` keeps bold,
//! italics and links as `**bold**`, `*italic*` and `[text](https://…)`, which the recipe page
//! shows (`frontend/src/utils/richText.jsx`); `plain` keeps the words only.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use scraper::{ElementRef, Html};

// ai: claude-sonnet-5-6 | 2027-01-01
/// A tag or a character reference: text with neither is left exactly as it is.
static MARKUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?[a-zA-Z][^<>]*>|&(?:#[0-9]+|#[xX][0-9a-fA-F]+|[a-zA-Z][a-zA-Z0-9]*);").expect("constant pattern"));
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^<>]*>").expect("constant pattern"));

const BLOCK_TAGS: [&str; 14] = ["br", "p", "div", "li", "ul", "ol", "h1", "h2", "h3", "h4", "h5", "h6", "tr", "blockquote"];
const SKIP_TAGS: [&str; 2] = ["script", "style"];

enum Step<'a> {
    Enter(ElementRef<'a>),
    Leave(ElementRef<'a>),
    Text(&'a str),
}

/// `href` as it can sit inside `(…)`, if it is a web address.
fn link_target(href: &str) -> Option<String> {
    let web = href.starts_with("http://") || href.starts_with("https://");
    web.then(|| href.replace(' ', "%20").replace('(', "%28").replace(')', "%29"))
}

/// Puts markers around what was written since `start`, keeping its outer spaces outside them.
/// Nothing is marked if that is empty or runs over more than one line.
fn wrap(text: &mut String, start: usize, open: &str, close: &str) {
    let inner = text[start..].trim();
    if inner.is_empty() || inner.contains('\n') {
        return;
    }
    let from = start + (text[start..].len() - text[start..].trim_start().len());
    let to = from + inner.len();
    text.insert_str(to, close);
    text.insert_str(from, open);
}

// ai: claude-sonnet-5-6 | 2027-01-01
fn convert(source: &str, keep_marks: bool) -> String {
    if !MARKUP.is_match(source) {
        return source.to_owned();
    }
    // Some sites lose the backslash of `\u0022` in their structured data, leaving the
    // letters where an attribute's quotes belong.
    let repaired = TAG.replace_all(source, |tag: &Captures<'_>| tag[0].replace("u0022", "\"").replace("u0026", "&"));
    let document = Html::parse_fragment(&repaired);
    let mut text = String::new();
    // Where each open element started in `text`.
    let mut starts: Vec<usize> = Vec::new();
    // An explicit stack: a hostile page can nest tags deeper than the call stack allows.
    let mut stack = vec![Step::Enter(document.root_element())];
    while let Some(step) = stack.pop() {
        match step {
            Step::Text(data) => text.push_str(data),
            Step::Enter(element) => {
                let name = element.value().name();
                if SKIP_TAGS.contains(&name) {
                    continue;
                }
                if BLOCK_TAGS.contains(&name) {
                    text.push('\n');
                }
                starts.push(text.len());
                stack.push(Step::Leave(element));
                for child in element.children().rev() {
                    if let Some(data) = child.value().as_text() {
                        stack.push(Step::Text(data));
                    } else if let Some(child_element) = ElementRef::wrap(child) {
                        stack.push(Step::Enter(child_element));
                    }
                }
            }
            Step::Leave(element) => {
                let name = element.value().name();
                let start = starts.pop().unwrap_or_default();
                if keep_marks {
                    match name {
                        "strong" | "b" => wrap(&mut text, start, "**", "**"),
                        "em" | "i" => wrap(&mut text, start, "*", "*"),
                        "a" => {
                            if let Some(target) = element.value().attr("href").and_then(link_target)
                                && !text[start..].contains(['[', ']'])
                            {
                                wrap(&mut text, start, "[", &format!("]({target})"));
                            }
                        }
                        _ => {}
                    }
                }
                if BLOCK_TAGS.contains(&name) && name != "br" {
                    text.push('\n');
                }
            }
        }
    }
    tidy(&text)
}

/// Runs of spaces become one, lines are trimmed, and blank lines never pile up.
fn tidy(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !line.is_empty() || lines.last().is_some_and(|last| !last.is_empty()) {
            lines.push(line);
        }
    }
    lines.join("\n").trim().to_owned()
}

/// Text with its bold, italics and links marked.
pub fn marked(source: &str) -> String {
    convert(source, true)
}

/// The words only; block elements still start new lines.
pub fn plain(source: &str) -> String {
    convert(source, false)
}

// ai: claude-sonnet-5-6 | 2027-01-01
/// `plain`, kept on one line: for a value that is one entry of a list.
pub fn line(source: &str) -> String {
    if !MARKUP.is_match(source) {
        return source.to_owned();
    }
    plain(source).split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    // ai: claude-sonnet-5-6 | 2027-01-01
    #[test]
    fn bold_links_with_broken_quotes_are_kept_as_marks() {
        let source = "Perfect with my <strong><a href=u0022https://example.com/meatballs/u0022 type=u0022linku0022>Turkey \
                      Meatballs</a></strong> (frozen), and <em>rice </em>or pasta! ";

        assert_eq!(marked(source), "Perfect with my **[Turkey Meatballs](https://example.com/meatballs/)** (frozen), and *rice* or pasta!");
        assert_eq!(plain(source), "Perfect with my Turkey Meatballs (frozen), and rice or pasta!");
    }

    // ai: claude-sonnet-5-6 | 2027-01-01
    #[test]
    fn entities_are_decoded_and_blocks_start_new_lines() {
        assert_eq!(plain("Mac &amp; Cheese &#8217;n&nbsp;more"), "Mac & Cheese \u{2019}n more");
        assert_eq!(marked("<p>One</p>\n<p>Two<br>Three</p><ul><li>Four</li></ul>"), "One\n\nTwo\nThree\n\nFour");
        assert_eq!(line("<p>Stir.</p><p>Serve.</p>"), "Stir. Serve.");
    }

    // ai: claude-sonnet-5-6 | 2027-01-01
    #[test]
    fn text_without_markup_is_not_touched() {
        for text in ["  2 cups  flour\n\n\nsalt ", "Bake <30 minutes & rest", "5 < 6 > 4", ""] {
            assert_eq!(marked(text), text);
            assert_eq!(line(text), text);
        }
    }

    // ai: claude-sonnet-5-6 | 2027-01-01
    #[test]
    fn only_web_links_are_kept_and_scripts_are_dropped() {
        assert_eq!(marked(r#"<a href="javascript:alert(1)">tap</a><script>x()</script>"#), "tap");
        assert_eq!(marked(r#"<a href="https://e.com/a_(b)">here</a>"#), "[here](https://e.com/a_%28b%29)");
    }
}
