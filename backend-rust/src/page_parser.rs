//! Turning a recipe page's HTML into what extraction needs: readable text, the page's image,
//! and any embedded JSON-LD recipe; and into a list of links for the bulk-capture review.
//! Port of the parsing half of `backend/app/services/scraper.py` (BeautifulSoup there,
//! `scraper`/html5ever here). The page is untrusted: it is only read, never rendered or stored.
//!
//! Known differences from BeautifulSoup's `html.parser`, none of which matter to the result:
//! html5ever repairs broken markup the way a browser does, `<noscript>` content is dropped
//! (it arrives as raw markup, which would only pollute the text), and URLs are normalised
//! (`https://a.com` becomes `https://a.com/`).

use reqwest::Url;
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;

/// Tags whose text is page chrome, not recipe. Python's `_REMOVE_TAGS`, plus `noscript` (above).
const REMOVED_TAGS: [&str; 9] = ["script", "style", "nav", "footer", "header", "aside", "form", "iframe", "noscript"];

/// Known recipe-card containers (WordPress Recipe Maker, Tasty Recipes, Mediavine Create,
/// generic "recipe-card"), tried before `<main>` so a long blog intro doesn't push the actual
/// recipe past the character limit.
const RECIPE_CARD_CLASSES: [&str; 6] =
    ["wprm-recipe-container", "wprm-recipe", "tasty-recipes", "tasty-recipes-entry", "mv-create-card", "recipe-card"];

/// Content container ids common across WordPress and other CMS themes.
const CONTENT_IDS: [&str; 5] = ["content", "main-content", "primary-content", "page-content", "main"];

const RECIPE_TYPES: [&str; 3] = ["Recipe", "https://schema.org/Recipe", "http://schema.org/Recipe"];

/// Longest link title kept.
const MAX_LINK_TITLE_CHARS: usize = 200;

// ai: claude-sonnet-5-5 | 2026-12-18
/// What `parse_page_html` found on a page.
#[derive(Debug, PartialEq)]
pub struct ParsedPage {
    pub text: String,
    pub og_image_url: Option<String>,
    pub final_url: String,
    pub jsonld_recipe: Option<Value>,
    /// The recipe's notes block, as the common recipe plugins mark it up.
    pub notes: Option<String>,
}

/// Where WP Recipe Maker, Tasty Recipes, Create and similar plugins put the author's notes.
const NOTES_SELECTOR: &str = ".wprm-recipe-notes, .tasty-recipes-notes-body, .mv-create-notes-content, .recipe-notes";

// ai: claude-sonnet-5-6 | 2026-12-29
fn extract_notes(document: &Html) -> Option<String> {
    let block = document.select(&selector(NOTES_SELECTOR)).next()?;
    Some(crate::gmail::html_to_text(&block.html())).filter(|text| !text.is_empty())
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// A link found on a page (`ScannedLink` in the API).
#[derive(Debug, PartialEq)]
pub struct PageLink {
    pub url: String,
    pub title: Option<String>,
    pub same_origin: bool,
    /// Could be a recipe page: on the same site, in the page's own content (not its menu,
    /// header, footer or sidebar) and not an obvious tag, category, author, paging or file link.
    pub likely_recipe: bool,
}

fn selector(css: &str) -> Selector {
    Selector::parse(css).expect("a constant selector is valid")
}

/// `urljoin(base, reference)`: the reference resolved against the base; the reference as
/// given if the base isn't a usable URL.
pub fn join_url(base: &str, reference: &str) -> String {
    match Url::parse(base).and_then(|base| base.join(reference)) {
        Ok(joined) => joined.to_string(),
        Err(_) => reference.to_owned(),
    }
}

/// The page's own text nodes, stripped, empties skipped (BeautifulSoup's `get_text(sep, strip=True)`
/// without the joining).
fn text_pieces(element: ElementRef<'_>) -> impl Iterator<Item = &str> {
    element.text().map(str::trim).filter(|piece| !piece.is_empty())
}

/// Python's `str.splitlines` separators; empty lines are dropped by the caller.
fn is_line_break(character: char) -> bool {
    matches!(character, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn is_recipe_node(node: &Value) -> bool {
    match node.get("@type") {
        Some(Value::String(kind)) => RECIPE_TYPES.contains(&kind.as_str()),
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind.as_str().is_some_and(|k| RECIPE_TYPES.contains(&k))),
        _ => false,
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// The first Recipe JSON-LD block on the page: a bare `{"@type": "Recipe"}`, an item of
/// `@graph`, or an item of a top-level list.
fn extract_jsonld_recipe(document: &Html) -> Option<Value> {
    for script in document.select(&selector(r#"script[type="application/ld+json"]"#)) {
        let text: String = script.text().collect();
        let Ok(data) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match &data {
            Value::Object(_) => {
                if is_recipe_node(&data) {
                    return Some(data);
                }
                if let Some(found) = data.get("@graph").and_then(Value::as_array).and_then(|items| items.iter().find(|i| is_recipe_node(i)))
                {
                    return Some(found.clone());
                }
            }
            Value::Array(items) => {
                if let Some(found) = items.iter().find(|item| is_recipe_node(item)) {
                    return Some(found.clone());
                }
            }
            _ => {}
        }
    }
    None
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// The best image URL in a JSON-LD Recipe: `image` then `thumbnailUrl`, each a string, a
/// list of strings/ImageObjects, or an ImageObject.
pub fn extract_jsonld_image_url(jsonld: &Value) -> Option<String> {
    fn url_of(object: &Value) -> Option<String> {
        ["url", "contentUrl"].iter().find_map(|key| object.get(key).and_then(Value::as_str)).map(str::to_owned)
    }
    for key in ["image", "thumbnailUrl"] {
        match jsonld.get(key) {
            Some(Value::String(url)) if !url.is_empty() => return Some(url.clone()),
            Some(Value::Array(items)) => {
                let found = items.iter().find_map(|item| match item {
                    Value::String(url) => Some(url.clone()),
                    Value::Object(_) => url_of(item),
                    _ => None,
                });
                if found.is_some() {
                    return found;
                }
            }
            Some(object @ Value::Object(_)) => {
                if let Some(url) = url_of(object) {
                    return Some(url);
                }
            }
            _ => {}
        }
    }
    None
}

fn elements(document: &Html) -> impl Iterator<Item = ElementRef<'_>> {
    document.root_element().descendants().filter_map(ElementRef::wrap)
}

fn has_class(element: ElementRef<'_>, class: &str) -> bool {
    element.value().classes().any(|candidate| candidate == class)
}

fn first_named<'a>(document: &'a Html, name: &str) -> Option<ElementRef<'a>> {
    elements(document).find(|element| element.value().name() == name)
}

/// Text volume of an element, for choosing between several articles.
fn text_length(element: ElementRef<'_>) -> usize {
    text_pieces(element).map(|piece| piece.chars().count()).sum()
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// The element most likely to hold the page's main content: a recipe-card container, then
/// `<main>`, then common content ids, then `<article>` (with several, the one holding the
/// `<h1>`, else the largest).
fn find_main_content(document: &Html) -> Option<ElementRef<'_>> {
    let recipe_microdata = elements(document).find(|e| e.value().attr("itemtype") == Some("https://schema.org/Recipe"));
    if recipe_microdata.is_some() {
        return recipe_microdata;
    }
    for class in RECIPE_CARD_CLASSES {
        if let Some(found) = elements(document).find(|element| has_class(*element, class)) {
            return Some(found);
        }
    }
    if let Some(main) = first_named(document, "main") {
        return Some(main);
    }
    for id in CONTENT_IDS {
        if let Some(found) = elements(document).find(|element| element.value().attr("id") == Some(id)) {
            return Some(found);
        }
    }
    let articles: Vec<ElementRef<'_>> = elements(document).filter(|element| element.value().name() == "article").collect();
    match articles.len() {
        0 => None,
        1 => Some(articles[0]),
        _ => {
            if let Some(heading) = first_named(document, "h1")
                && let Some(holder) = articles.iter().find(|article| heading.ancestors().any(|ancestor| ancestor.id() == article.id()))
            {
                return Some(*holder);
            }
            // Otherwise the article with the most text; the first wins a tie.
            let mut largest = articles[0];
            for article in &articles[1..] {
                if text_length(*article) > text_length(largest) {
                    largest = *article;
                }
            }
            Some(largest)
        }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Parses page HTML into `(text, og image, final URL, JSON-LD recipe)`. `final_url` is the
/// page's own address, which relative image URLs are resolved against. The same code reads
/// a server-side fetch and HTML the user's browser sent.
pub fn parse_page_html(html: &str, final_url: &str) -> ParsedPage {
    let mut document = Html::parse_document(html);

    // Read before anything is removed: both live in `<head>`/`<script>`.
    let og_tag = document
        .select(&selector(r#"meta[property="og:image"]"#))
        .next()
        .or_else(|| document.select(&selector(r#"meta[name="twitter:image"]"#)).next());
    let og_image_url = og_tag
        .and_then(|tag| tag.value().attr("content"))
        .filter(|content| !content.is_empty())
        .map(|content| join_url(final_url, content));
    let jsonld_recipe = extract_jsonld_recipe(&document);
    let notes = extract_notes(&document);

    let noise: Vec<_> = document
        .tree
        .nodes()
        .filter(|node| node.value().as_element().is_some_and(|element| REMOVED_TAGS.contains(&element.name())))
        .map(|node| node.id())
        .collect();
    for id in noise {
        if let Some(mut node) = document.tree.get_mut(id) {
            node.detach();
        }
    }

    let main = find_main_content(&document)
        .or_else(|| elements(&document).find(|element| element.value().classes().any(|class| class.to_lowercase().contains("recipe"))))
        .or_else(|| first_named(&document, "body"))
        .unwrap_or_else(|| document.root_element());
    let joined = text_pieces(main).collect::<Vec<_>>().join("\n");
    let text = joined.split(is_line_break).filter(|line| !line.trim().is_empty()).collect::<Vec<_>>().join("\n");

    ParsedPage { text, og_image_url, final_url: final_url.to_owned(), jsonld_recipe, notes }
}

/// Python's `str.title()` on text made of ASCII-ish words: the first letter of each run of
/// letters upper, the rest lower.
pub fn title_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_word = false;
    for character in text.chars() {
        if character.is_alphabetic() {
            if in_word {
                out.extend(character.to_lowercase());
            } else {
                out.extend(character.to_uppercase());
            }
            in_word = true;
        } else {
            out.push(character);
            in_word = false;
        }
    }
    out
}

fn origin_of(url: &Url) -> (String, Option<String>, Option<u16>) {
    (url.scheme().to_owned(), url.host_str().map(str::to_lowercase), url.port_or_known_default())
}

/// Path segments of pages that list or describe a site rather than hold one recipe.
const NON_RECIPE_SEGMENTS: [&str; 22] = [
    "tag",
    "tags",
    "category",
    "categories",
    "author",
    "authors",
    "page",
    "feed",
    "wp-admin",
    "wp-json",
    "wp-content",
    "search",
    "cart",
    "login",
    "about",
    "contact",
    "privacy",
    "privacy-policy",
    "terms",
    "shop",
    "subscribe",
    "newsletter",
];
/// Query parameters of paging, search and sharing links.
const NON_RECIPE_PARAMETERS: [&str; 5] = ["s", "page", "paged", "replytocom", "share"];
/// Elements whose links are the site's furniture, not the page's content.
const CHROME_ELEMENTS: [&str; 5] = ["nav", "header", "footer", "aside", "form"];

/// Whether a link's address could be a single recipe's page.
pub(crate) fn address_could_be_a_recipe(url: &Url) -> bool {
    let segments: Vec<String> =
        url.path_segments().map(|parts| parts.filter(|part| !part.is_empty()).map(str::to_lowercase).collect()).unwrap_or_default();
    let Some(last) = segments.last() else {
        return false;
    };
    let is_file = last.rsplit_once('.').is_some_and(|(_, extension)| !matches!(extension, "html" | "htm" | "php" | "asp" | "aspx"));
    let is_listing = segments.iter().any(|segment| NON_RECIPE_SEGMENTS.contains(&segment.as_str()));
    let is_paging = url.query_pairs().any(|(name, _)| NON_RECIPE_PARAMETERS.contains(&name.as_ref()));
    !is_file && !is_listing && !is_paging
}

/// Whether the anchor sits inside the page's menu, header, footer, sidebar or a form.
fn in_page_chrome(anchor: ElementRef<'_>) -> bool {
    anchor.ancestors().filter_map(ElementRef::wrap).any(|ancestor| {
        let element = ancestor.value();
        CHROME_ELEMENTS.contains(&element.name()) || element.attr("role").is_some_and(|role| role.eq_ignore_ascii_case("navigation"))
    })
}

// ai: claude-sonnet-5-5 | 2026-12-20
/// Every http(s) link on the page, absolute, without fragments, de-duplicated, the page's
/// own address left out, same-origin links first. A link that appears both in the menu and in
/// the content counts as content.
pub fn extract_links(html: &str, base_url: &str) -> Vec<PageLink> {
    let document = Html::parse_document(html);
    let base = Url::parse(base_url).ok();
    let base_origin = base.as_ref().map(origin_of);
    let base_clean = base.as_ref().map(|url| {
        let mut clean = url.clone();
        clean.set_fragment(None);
        clean.to_string()
    });

    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut links: Vec<PageLink> = Vec::new();
    for anchor in document.select(&selector("a[href]")) {
        let href = anchor.value().attr("href").unwrap_or_default().trim();
        if href.is_empty() || ["#", "javascript:", "mailto:", "tel:"].iter().any(|prefix| href.starts_with(prefix)) {
            continue;
        }
        let joined = match &base {
            Some(base) => base.join(href),
            None => Url::parse(href),
        };
        let Ok(mut url) = joined else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        url.set_fragment(None);
        let clean = url.to_string();
        if base_clean.as_deref() == Some(clean.as_str()) {
            continue;
        }
        let same_origin = base_origin.as_ref() == Some(&origin_of(&url));
        let likely_recipe = same_origin && address_could_be_a_recipe(&url) && !in_page_chrome(anchor);
        if let Some(&index) = seen.get(&clean) {
            links[index].likely_recipe |= likely_recipe;
            continue;
        }

        let text = text_pieces(anchor).collect::<Vec<_>>().join(" ");
        let raw_title = if text.is_empty() { anchor.value().attr("title").unwrap_or_default().to_owned() } else { text };
        let title = if raw_title.is_empty() {
            let path = url.path().trim_end_matches('/');
            let slug = path.rsplit('/').next().unwrap_or_default();
            (!slug.is_empty()).then(|| title_case(&slug.replace(['-', '_'], " ")))
        } else {
            Some(raw_title.chars().take(MAX_LINK_TITLE_CHARS).collect())
        };
        seen.insert(clean.clone(), links.len());
        links.push(PageLink { url: clean, title, same_origin, likely_recipe });
    }
    // Same-origin links first, each group in page order.
    let (same, other): (Vec<PageLink>, Vec<PageLink>) = links.into_iter().partition(|link| link.same_origin);
    same.into_iter().chain(other).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    // ai: claude-sonnet-5-5 | 2026-12-20
    #[test]
    fn only_content_links_to_pages_on_the_same_site_are_likely_recipes() {
        let html = r#"
            <header><a href="/recipes/menu-only">Menu only</a></header>
            <nav><a href="/recipes/both">Both</a></nav>
            <main>
              <a href="/recipes/both">Both</a>
              <a href="/recipes/lentil-soup/">Lentil soup</a>
              <a href="https://other.example/recipes/pie">Pie elsewhere</a>
              <a href="/category/soups">Soups</a>
              <a href="/recipes/page/2">Next</a>
              <a href="/blog/?s=soup">Search</a>
              <a href="/blog?paged=3">More</a>
              <a href="/photos/soup.jpg">Photo</a>
              <a href="/about">About</a>
              <a href="/">Home</a>
              <a href="/old/post.html">Old post</a>
            </main>
            <aside><a href="/recipes/sidebar">Sidebar</a></aside>
            <footer><a href="/recipes/footer">Footer</a></footer>"#;

        let links = extract_links(html, "https://blog.example/recipes/");
        let likely: Vec<(&str, bool)> = links.iter().map(|link| (link.url.as_str(), link.likely_recipe)).collect();

        assert_eq!(
            likely,
            [
                ("https://blog.example/recipes/menu-only", false),
                ("https://blog.example/recipes/both", true),
                ("https://blog.example/recipes/lentil-soup/", true),
                ("https://blog.example/category/soups", false),
                ("https://blog.example/recipes/page/2", false),
                ("https://blog.example/blog/?s=soup", false),
                ("https://blog.example/blog?paged=3", false),
                ("https://blog.example/photos/soup.jpg", false),
                ("https://blog.example/about", false),
                ("https://blog.example/", false),
                ("https://blog.example/old/post.html", true),
                ("https://blog.example/recipes/sidebar", false),
                ("https://blog.example/recipes/footer", false),
                ("https://other.example/recipes/pie", false),
            ]
        );
    }

    const BASE: &str = "https://blog.example/posts/pie";

    #[test]
    fn reads_the_og_image_then_twitter_and_resolves_it_against_the_page() {
        let og =
            r#"<head><meta property="og:image" content="/img/pie.jpg"><meta name="twitter:image" content="/t.jpg"></head><body>x</body>"#;
        let twitter = r#"<head><meta name="twitter:image" content="//cdn.example/t.jpg"></head><body>x</body>"#;
        let empty = r#"<head><meta property="og:image" content=""><meta name="twitter:image" content="/t.jpg"></head><body>x</body>"#;

        assert_eq!(parse_page_html(og, BASE).og_image_url.as_deref(), Some("https://blog.example/img/pie.jpg"));
        assert_eq!(parse_page_html(twitter, BASE).og_image_url.as_deref(), Some("https://cdn.example/t.jpg"));
        assert_eq!(parse_page_html(empty, BASE).og_image_url, None, "an og tag without content wins, and gives nothing, as in Python");
        assert_eq!(parse_page_html("<body>x</body>", BASE).og_image_url, None);
    }

    #[test]
    fn finds_a_recipe_in_json_ld_however_it_is_wrapped() {
        let recipe = json!({"@type": "Recipe", "name": "Pie"});
        let wrapped = |script: &str| format!(r#"<script type="application/ld+json">{script}</script><body>x</body>"#);

        for script in [
            r#"{"@type": "Recipe", "name": "Pie"}"#,
            r#"{"@graph": [{"@type": "WebSite"}, {"@type": ["Thing", "Recipe"], "name": "Pie"}]}"#,
            r#"[{"@type": "Person"}, {"@type": "https://schema.org/Recipe", "name": "Pie"}]"#,
        ] {
            let found = parse_page_html(&wrapped(script), BASE).jsonld_recipe.unwrap_or_else(|| panic!("{script}"));
            assert_eq!(found["name"], recipe["name"], "{script}");
        }
        assert_eq!(parse_page_html(&wrapped("{not json"), BASE).jsonld_recipe, None);
        assert_eq!(parse_page_html(&wrapped(r#"{"@type": "Article"}"#), BASE).jsonld_recipe, None);
        // A broken block is skipped; a later good one still counts.
        let two =
            r#"<script type="application/ld+json">{bad</script><script type="application/ld+json">{"@type":"Recipe","name":"B"}</script>"#;
        assert_eq!(parse_page_html(two, BASE).jsonld_recipe.unwrap()["name"], "B");
    }

    #[test]
    fn picks_jsonld_image_urls_from_every_shape() {
        for (recipe, expected) in [
            (json!({"image": "https://a/1.jpg"}), Some("https://a/1.jpg")),
            (json!({"image": ["https://a/2.jpg", "https://a/3.jpg"]}), Some("https://a/2.jpg")),
            (json!({"image": [{"@type": "ImageObject", "url": "https://a/4.jpg"}]}), Some("https://a/4.jpg")),
            (json!({"image": {"contentUrl": "https://a/5.jpg"}}), Some("https://a/5.jpg")),
            (json!({"image": [], "thumbnailUrl": "https://a/6.jpg"}), Some("https://a/6.jpg")),
            (json!({"image": [{"width": 5}], "thumbnailUrl": ["https://a/7.jpg"]}), Some("https://a/7.jpg")),
            (json!({"name": "x"}), None),
        ] {
            assert_eq!(extract_jsonld_image_url(&recipe).as_deref(), expected, "{recipe}");
        }
    }

    #[test]
    fn text_comes_from_the_recipe_card_without_page_chrome() {
        let html = r#"<html><head><title>T</title><style>.a{}</style></head><body>
            <header>Site header</header><nav>Menu</nav>
            <article><p>Long blog intro</p>
              <div class="wprm-recipe-container"><h2>Pie</h2><p>2 cups flour
1 cup sugar</p><noscript><img src="x"></noscript></div></article>
            <aside>Related</aside><footer>Copyright</footer><script>var x = 1;</script></body></html>"#;

        let page = parse_page_html(html, BASE);

        assert_eq!(page.text, "Pie\n2 cups flour\n1 cup sugar");
    }

    #[test]
    fn falls_back_through_main_ids_articles_the_recipe_class_and_the_body() {
        let text = |html: &str| parse_page_html(html, BASE).text;

        assert_eq!(text("<body><div>side</div><main>the main</main></body>"), "the main");
        assert_eq!(text(r#"<body><div>side</div><div id="content">by id</div></body>"#), "by id");
        assert_eq!(text("<body><div>side</div><article>only article</article></body>"), "only article");
        assert_eq!(
            text("<body><article>related teaser</article><article><h1>Title</h1>the real one, longer</article></body>"),
            "Title\nthe real one, longer",
            "the article holding the h1"
        );
        assert_eq!(
            text("<body><h1>Elsewhere</h1><article>short</article><article>a much longer article</article></body>"),
            "a much longer article",
            "else the largest"
        );
        assert_eq!(text(r#"<body><div>side</div><section class="my-Recipe-box">found by class</section></body>"#), "found by class");
        assert_eq!(text("<body><p>plain</p><p>page</p></body>"), "plain\npage");
        assert_eq!(text(""), "");
    }

    #[test]
    fn lines_split_like_python_and_blank_ones_go() {
        let page = parse_page_html("<body><p>a\u{2028}b\r\n\r\n  c</p><p>   </p></body>", BASE);

        assert_eq!(page.text, "a\nb\n  c");
    }

    #[test]
    fn links_are_absolute_unique_fragment_free_and_same_origin_first() {
        let html = r##"<body>
            <a href="https://other.example/x">Other</a>
            <a href="/posts/soup#top">Soup</a>
            <a href="/posts/soup">Soup again</a>
            <a href="/posts/pie">Self</a>
            <a href="/posts/pie#comments">Self with fragment</a>
            <a href="#top">Jump</a><a href="mailto:a@b.c">Mail</a><a href="javascript:void(0)">JS</a><a href="tel:1">Tel</a>
            <a href="ftp://files.example/a">FTP</a><a href="">Empty</a><a>No href</a>
            <a href="/posts/slow-roast_lamb/"><img src="x.jpg"></a>
            <a href="/posts/titled" title="Has a title"></a>
            <a href="/">  </a>
            </body>"##;

        let links = extract_links(html, BASE);

        let summary: Vec<_> = links.iter().map(|l| (l.url.as_str(), l.title.as_deref(), l.same_origin)).collect();
        assert_eq!(
            summary,
            [
                ("https://blog.example/posts/soup", Some("Soup"), true),
                ("https://blog.example/posts/slow-roast_lamb/", Some("Slow Roast Lamb"), true),
                ("https://blog.example/posts/titled", Some("Has a title"), true),
                ("https://blog.example/", None, true),
                ("https://other.example/x", Some("Other"), false),
            ]
        );
    }

    #[test]
    fn long_link_titles_are_cut_at_200_characters() {
        let html = format!(r#"<a href="/a">{}</a>"#, "é".repeat(300));

        let links = extract_links(&html, BASE);

        assert_eq!(links[0].title.as_ref().unwrap().chars().count(), 200);
    }

    #[test]
    fn titles_are_cased_like_pythons_title() {
        assert_eq!(title_case("slow roast lamb"), "Slow Roast Lamb");
        assert_eq!(title_case("my 2go bag"), "My 2Go Bag");
        assert_eq!(title_case("ÉCLAIR au chocolat"), "Éclair Au Chocolat");
    }
}
