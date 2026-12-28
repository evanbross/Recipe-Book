//! The decisions a site import makes without touching the network or the database: what
//! robots.txt allows, what a sitemap lists, which addresses belong to the site and which of
//! them are worth opening. Everything read here came from someone else's server.

use std::time::Duration;

use regex::Regex;
use reqwest::Url;

/// The name a site's robots.txt can address this importer by (besides `*`).
const ROBOTS_AGENT: &str = "recipebox";
/// The longest pause a `Crawl-delay` can ask for. A longer one would leave a run sitting for hours.
const MAX_CRAWL_DELAY: Duration = Duration::from_secs(30);
/// Longest address kept: Postgres can't index much more.
const MAX_URL_BYTES: usize = 2000;

/// Path segments that are never a page worth opening.
const BLOCKED_SEGMENTS: [&str; 9] = ["feed", "wp-admin", "wp-json", "wp-content", "wp-login.php", "cart", "checkout", "login", "account"];
/// Query parameters of actions and searches, which lead to endless variations of a page.
const BLOCKED_PARAMETERS: [&str; 4] = ["s", "replytocom", "share", "add-to-cart"];

/// One robots.txt group: the agents it addresses, and its (field, value) lines.
type Group = (Vec<String>, Vec<(String, String)>);

// ai: claude-sonnet-5-6 | 2026-12-28
/// The rules of a robots.txt that apply to this importer.
#[derive(Debug, Default)]
pub struct Robots {
    /// (allowed, pattern as a regex, pattern length).
    rules: Vec<(bool, Regex, usize)>,
    pub crawl_delay: Option<Duration>,
    pub sitemaps: Vec<String>,
}

impl Robots {
    // ai: claude-sonnet-5-6 | 2026-12-28
    /// Reads the groups addressed to us by name, or to `*` if none is.
    pub fn parse(text: &str) -> Self {
        let mut sitemaps = Vec::new();
        let mut groups: Vec<Group> = Vec::new();
        let mut naming_agents = false;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or_default();
            let Some((field, value)) = line.split_once(':') else {
                continue;
            };
            let (field, value) = (field.trim().to_ascii_lowercase(), value.trim().to_owned());
            match field.as_str() {
                "sitemap" => sitemaps.push(value),
                "user-agent" => {
                    if !naming_agents {
                        groups.push((Vec::new(), Vec::new()));
                    }
                    if let Some(group) = groups.last_mut() {
                        group.0.push(value.to_ascii_lowercase());
                    }
                    naming_agents = true;
                }
                _ => {
                    naming_agents = false;
                    if let Some(group) = groups.last_mut() {
                        group.1.push((field, value));
                    }
                }
            }
        }
        let named = groups.iter().any(|(agents, _)| agents.iter().any(|agent| agent == ROBOTS_AGENT));
        let wanted = if named { ROBOTS_AGENT } else { "*" };
        let mut robots = Self { sitemaps, ..Self::default() };
        for (field, value) in groups.iter().filter(|(agents, _)| agents.iter().any(|agent| agent == wanted)).flat_map(|group| &group.1) {
            match field.as_str() {
                "allow" | "disallow" if !value.is_empty() => {
                    if let Some(pattern) = path_pattern(value) {
                        robots.rules.push((field == "allow", pattern, value.len()));
                    }
                }
                "crawl-delay" => {
                    robots.crawl_delay = value
                        .parse::<f64>()
                        .ok()
                        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                        .map(|seconds| Duration::from_secs_f64(seconds.min(MAX_CRAWL_DELAY.as_secs_f64())));
                }
                _ => {}
            }
        }
        robots
    }

    /// The longest matching rule decides; `Allow` wins a tie; no match means allowed.
    pub fn allows(&self, url: &Url) -> bool {
        let path = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        self.rules
            .iter()
            .filter(|(_, pattern, _)| pattern.is_match(&path))
            .max_by_key(|(allowed, _, length)| (*length, *allowed))
            .is_none_or(|(allowed, _, _)| *allowed)
    }
}

/// A robots.txt path pattern (`*` any run, a trailing `$` the end) as a regex.
fn path_pattern(pattern: &str) -> Option<Regex> {
    let (body, anchored) = match pattern.strip_suffix('$') {
        Some(body) => (body, true),
        None => (pattern, false),
    };
    let body: Vec<String> = body.split('*').map(regex::escape).collect();
    Regex::new(&format!("^{}{}", body.join(".*"), if anchored { "$" } else { "" })).ok()
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// The addresses a sitemap lists, and whether they are further sitemaps (a sitemap index).
pub fn parse_sitemap(xml: &str) -> (bool, Vec<String>) {
    let location = Regex::new(r"(?s)<loc>\s*(?:<!\[CDATA\[)?\s*(.*?)\s*(?:\]\]>)?\s*</loc>").expect("a constant pattern is valid");
    let found = location.captures_iter(xml).map(|captures| captures[1].replace("&amp;", "&")).collect();
    (xml.contains("<sitemapindex"), found)
}

fn bare_host(url: &Url) -> Option<String> {
    url.host_str().map(|host| host.to_ascii_lowercase().trim_start_matches("www.").to_owned())
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// `address` as this site's own page, or `None` if it is off the site (`www.` or not is the
/// same site). It takes the site's scheme and host spelling, and loses its fragment and
/// tracking parameters, so one page is only ever recorded once.
pub fn on_site(address: &str, site: &Url) -> Option<Url> {
    let mut url = Url::parse(address).ok()?;
    if !matches!(url.scheme(), "http" | "https") || bare_host(&url) != bare_host(site) || url.port() != site.port() {
        return None;
    }
    url.set_scheme(site.scheme()).ok()?;
    url.set_host(site.host_str()).ok()?;
    url.set_fragment(None);
    if url.query().is_some() {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(name, _)| !name.starts_with("utm_") && name != "fbclid" && name != "gclid")
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        if kept.is_empty() {
            url.set_query(None);
        } else {
            url.query_pairs_mut().clear().extend_pairs(kept);
        }
    }
    (url.as_str().len() <= MAX_URL_BYTES).then_some(url)
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// Whether a page of the site is worth opening at all: not a file, a feed, an account page or
/// a search.
pub fn openable(url: &Url) -> bool {
    let segments: Vec<String> =
        url.path_segments().map(|parts| parts.filter(|part| !part.is_empty()).map(str::to_lowercase).collect()).unwrap_or_default();
    let is_file = segments
        .last()
        .and_then(|last| last.rsplit_once('.'))
        .is_some_and(|(_, extension)| !matches!(extension, "html" | "htm" | "php" | "asp" | "aspx"));
    !is_file
        && !segments.iter().any(|segment| BLOCKED_SEGMENTS.contains(&segment.as_str()))
        && !url.query_pairs().any(|(name, _)| BLOCKED_PARAMETERS.contains(&name.as_ref()))
}

/// A start address with a path asks for that section only; the bare site, for all of it.
pub fn is_whole_site(start: &Url) -> bool {
    start.path() == "/" && start.query().is_none()
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// Whether `url` is the section's start page or below it (its later pages, its subsections).
pub fn in_section(url: &Url, start: &Url) -> bool {
    let section = start.path().trim_end_matches('/');
    url.path().strip_prefix(section).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(address: &str) -> Url {
        Url::parse(address).unwrap()
    }

    #[test]
    fn robots_rules_for_everyone_apply_longest_match_first() {
        let robots = Robots::parse(
            "# hello\nUser-agent: GPTBot\nDisallow: /\n\nUser-agent: a\nUser-agent: *\nDisallow: /private\nAllow: /private/recipes\n\
             Disallow: /*.pdf$\nCrawl-delay: 7\nSitemap: https://a.example/sitemap_index.xml\n",
        );

        assert!(robots.allows(&url("https://a.example/soup")));
        assert!(!robots.allows(&url("https://a.example/private/x")));
        assert!(robots.allows(&url("https://a.example/private/recipes/soup")));
        assert!(!robots.allows(&url("https://a.example/files/menu.pdf")));
        assert!(robots.allows(&url("https://a.example/files/menu.pdfs")));
        assert_eq!(robots.crawl_delay, Some(Duration::from_secs(7)));
        assert_eq!(robots.sitemaps, ["https://a.example/sitemap_index.xml"]);
    }

    #[test]
    fn a_group_naming_us_replaces_the_general_one() {
        let robots = Robots::parse("User-agent: *\nDisallow: /a\n\nUser-agent: RecipeBox\nDisallow: /b\nCrawl-delay: 9999\n");

        assert!(robots.allows(&url("https://a.example/a")));
        assert!(!robots.allows(&url("https://a.example/b")));
        assert_eq!(robots.crawl_delay, Some(MAX_CRAWL_DELAY));
        assert!(Robots::parse("").allows(&url("https://a.example/anything")));
    }

    #[test]
    fn sitemaps_and_indexes_are_told_apart() {
        let page = "<urlset><url><loc>https://a.example/soup?x=1&amp;y=2</loc><image:image><image:loc>https://a.example/s.jpg</image:loc></image:image></url></urlset>";
        let index = "<sitemapindex><sitemap><loc><![CDATA[https://a.example/posts.xml]]></loc></sitemap></sitemapindex>";

        assert_eq!(parse_sitemap(page), (false, vec!["https://a.example/soup?x=1&y=2".to_owned()]));
        assert_eq!(parse_sitemap(index), (true, vec!["https://a.example/posts.xml".to_owned()]));
    }

    #[test]
    fn only_the_sites_own_pages_are_kept_and_in_one_spelling() {
        let site = url("https://www.a.example/");

        assert_eq!(
            on_site("http://a.example/soup/?utm_source=x#top", &site).map(String::from),
            Some("https://www.a.example/soup/".to_owned())
        );
        assert_eq!(on_site("https://a.example/?p=4&fbclid=z", &site).map(String::from), Some("https://www.a.example/?p=4".to_owned()));
        for elsewhere in
            ["https://b.example/soup", "https://shop.a.example/soup", "mailto:me@a.example", "https://a.example:8443/x", "not a url"]
        {
            assert_eq!(on_site(elsewhere, &site), None, "{elsewhere}");
        }
    }

    #[test]
    fn files_feeds_and_searches_are_not_opened() {
        for good in ["https://a.example/soup/", "https://a.example/category/pork/page/2/", "https://a.example/soup.html"] {
            assert!(openable(&url(good)), "{good}");
        }
        for bad in
            ["https://a.example/soup.jpg", "https://a.example/soup/feed/", "https://a.example/wp-admin/x", "https://a.example/?s=soup"]
        {
            assert!(!openable(&url(bad)), "{bad}");
        }
    }

    #[test]
    fn a_section_is_the_start_path_and_below() {
        let section = url("https://a.example/category/pork/");

        assert!(!is_whole_site(&section));
        assert!(is_whole_site(&url("https://a.example")));
        assert!(in_section(&url("https://a.example/category/pork"), &section));
        assert!(in_section(&url("https://a.example/category/pork/page/2/"), &section));
        assert!(!in_section(&url("https://a.example/category/pork-chops/"), &section));
        assert!(!in_section(&url("https://a.example/soup/"), &section));
    }
}
