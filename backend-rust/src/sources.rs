//! Source tags: the "Source" category's tag naming the site a recipe came from. Port of
//! `backend/app/services/sources.py`.

use reqwest::Url;
use serde_json::Value;
use sqlx::{Postgres, Transaction};

use crate::auth::TenantId;
use crate::slug::slugify;
use crate::source_aliases;

const SOURCE_CATEGORY_NAME: &str = "Source";
pub(crate) const SOURCE_CATEGORY_SLUG: &str = "source";
/// `tags.name` is `String(100)`.
const TAG_NAME_MAX_CHARS: usize = 100;

/// Domain (no `www.`) to the name people know the site by.
const KNOWN_SOURCES: [(&str, &str); 45] = [
    ("smoking-meat.com", "Smoking-Meat.com"),
    ("seriouseats.com", "Serious Eats"),
    ("cooksillustrated.com", "Cook's Illustrated"),
    ("americastestkitchen.com", "America's Test Kitchen"),
    ("milkstreet.com", "Milk Street"),
    ("thewoksoflife.com", "Woks of Life"),
    ("woks-of-life.com", "Woks of Life"),
    ("bonappetit.com", "Bon Appétit"),
    ("foodnetwork.com", "Food Network"),
    ("allrecipes.com", "Allrecipes"),
    ("cooking.nytimes.com", "New York Times Cooking"),
    ("nytimes.com", "New York Times Cooking"),
    ("epicurious.com", "Epicurious"),
    ("kingarthurbaking.com", "King Arthur Baking"),
    ("smittenkitchen.com", "Smitten Kitchen"),
    ("budgetbytes.com", "Budget Bytes"),
    ("minimalistbaker.com", "Minimalist Baker"),
    ("sallysbakingaddiction.com", "Sally's Baking Addiction"),
    ("pinchofyum.com", "Pinch of Yum"),
    ("halfbakedharvest.com", "Half Baked Harvest"),
    ("tasty.co", "Tasty"),
    ("delish.com", "Delish"),
    ("food52.com", "Food52"),
    ("thepioneerwoman.com", "The Pioneer Woman"),
    ("simplyrecipes.com", "Simply Recipes"),
    ("tasteofhome.com", "Taste of Home"),
    ("bettycrocker.com", "Betty Crocker"),
    ("pillsbury.com", "Pillsbury"),
    ("recipetineats.com", "RecipeTin Eats"),
    ("natashaskitchen.com", "Natasha's Kitchen"),
    ("gimmesomeoven.com", "Gimme Some Oven"),
    ("loveandlemons.com", "Love and Lemons"),
    ("cookieandkate.com", "Cookie and Kate"),
    ("101cookbooks.com", "101 Cookbooks"),
    ("davidlebovitz.com", "David Lebovitz"),
    ("norecipes.com", "No Recipes"),
    ("justonecookbook.com", "Just One Cookbook"),
    ("maangchi.com", "Maangchi"),
    ("koreanbapsang.com", "Korean Bapsang"),
    ("mykoreankitchen.com", "My Korean Kitchen"),
    ("china-sichuan-food.com", "China Sichuan Food"),
    ("redhousespice.com", "Red House Spice"),
    ("omnivorescookbook.com", "Omnivore's Cookbook"),
    ("madewithlau.com", "Made with Lau"),
    ("wurstcircle.com", "Wurst Circle"),
];

/// Second-level labels that sit under a country TLD as part of the public suffix (co.uk,
/// com.au, org.nz, ...). A heuristic, not the full Public Suffix List.
const SECOND_LEVEL_LABELS: [&str; 7] = ["co", "com", "org", "net", "gov", "edu", "ac"];

/// Python's `str.capitalize()`: first character upper, the rest lower.
fn capitalize(word: &str) -> String {
    let mut characters = word.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().chain(characters.flat_map(char::to_lowercase)).collect(),
        None => String::new(),
    }
}

/// Names a site after the label before its public suffix: `some-blog.com` is "Some Blog",
/// `my-blog.co.uk` is "My Blog", `recipes.example.com` is "Example".
fn prettify_domain(domain: &str) -> String {
    let mut labels: Vec<&str> = domain.split('.').filter(|label| !label.is_empty()).collect();
    if labels.len() > 1 {
        labels.pop(); // the TLD
    }
    if labels.len() > 1 && labels.last().is_some_and(|label| SECOND_LEVEL_LABELS.contains(label)) {
        labels.pop();
    }
    let name = labels.last().map(|label| label.replace(['-', '_'], " ")).unwrap_or_default();
    name.split_whitespace().map(capitalize).collect::<Vec<_>>().join(" ")
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// The name for a site we know, trying the domain and then each parent of it, so
/// `mail.seriouseats.com` is Serious Eats too.
fn known_source(domain: &str) -> Option<&'static str> {
    let mut rest = domain;
    loop {
        if let Some((_, name)) = KNOWN_SOURCES.iter().find(|(known, _)| *known == rest) {
            return Some(name);
        }
        rest = rest.split_once('.')?.1;
    }
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Who an email is from, as a name to show: the site's usual name when the sender's domain is
/// one we know ("Serious Eats"), else the display name in the From header, else the domain
/// made readable. `None` when the header holds no name and no address.
pub fn originator_from_sender(sender: &str) -> Option<String> {
    let sender = sender.trim();
    let (display, address) = match (sender.rfind('<'), sender.rfind('>')) {
        (Some(open), Some(close)) if open < close => (sender[..open].trim(), sender[open + 1..close].trim()),
        _ => ("", sender),
    };
    let domain = address.rsplit_once('@').map(|(_, domain)| domain.trim().to_lowercase()).filter(|domain| !domain.is_empty());
    if let Some(name) = domain.as_deref().and_then(known_source) {
        return Some(name.to_owned());
    }
    let display = display.trim_matches(['"', '\'']).trim();
    if !display.is_empty() {
        return Some(display.to_owned());
    }
    let pretty = prettify_domain(&domain?);
    (!pretty.is_empty()).then_some(pretty)
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// A human-readable source name for a page: a site we know, else the recipe's JSON-LD
/// publisher or author, else the domain made readable. `None` if there is nothing to name.
/// Like the Python, a publisher given as a blank string is returned as that blank (the
/// caller treats an empty name as "no source tag").
pub fn resolve_source_name(url: &str, jsonld_recipe: Option<&Value>) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let hostname = parsed.host_str()?;
    let domain = hostname.strip_prefix("www.").unwrap_or(hostname);

    if let Some((_, name)) = KNOWN_SOURCES.iter().find(|(known, _)| *known == domain) {
        return Some((*name).to_owned());
    }

    if let Some(recipe) = jsonld_recipe {
        let publisher = ["publisher", "author"].iter().filter_map(|key| recipe.get(key)).find(|value| is_truthy(value));
        match publisher {
            Some(Value::Object(fields)) => {
                if let Some(name) = fields.get("name").filter(|name| is_truthy(name)) {
                    return Some(display(name).trim().to_owned());
                }
            }
            Some(Value::String(name)) => return Some(name.trim().to_owned()),
            _ => {}
        }
    }

    let pretty = prettify_domain(domain);
    (!pretty.is_empty()).then_some(pretty)
}

/// Python truthiness of a JSON value.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// `str(value)` for the scalars a name can be.
fn display(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// The id of the household's tag for `source_name`, created (with the "Source" category) if
/// it doesn't exist. `None` when the name has nothing to make a slug from. Runs inside the
/// caller's transaction, which commits it. `ON CONFLICT DO NOTHING` then a lookup makes two
/// concurrent captures of a new site both succeed on the same row (Python used savepoints
/// for this).
pub async fn get_or_create_source_tag(
    transaction: &mut Transaction<'_, Postgres>,
    tenant: TenantId,
    source_name: &str,
) -> Result<Option<i32>, sqlx::Error> {
    let source_name = source_aliases::canonical(transaction, tenant, source_name).await?; // ai: claude-sonnet-5-6 | 2026-12-28
    let source_name = source_name.as_str();
    let slug = slugify(source_name);
    if slug.is_empty() {
        tracing::info!("[sources] No sluggable characters in source name {source_name:?}; skipping tag");
        return Ok(None);
    }

    sqlx::query("INSERT INTO tag_categories (tenant_id, name, slug) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
        .bind(tenant.0)
        .bind(SOURCE_CATEGORY_NAME)
        .bind(SOURCE_CATEGORY_SLUG)
        .execute(&mut **transaction)
        .await?;
    // By slug, or by name if a household made its own "Source" category with another slug.
    let category: Option<i32> = sqlx::query_scalar(
        "SELECT id FROM tag_categories WHERE tenant_id = $1 AND (slug = $2 OR name = $3) ORDER BY (slug = $2) DESC LIMIT 1",
    )
    .bind(tenant.0)
    .bind(SOURCE_CATEGORY_SLUG)
    .bind(SOURCE_CATEGORY_NAME)
    .fetch_optional(&mut **transaction)
    .await?;
    let Some(category_id) = category else {
        return Ok(None);
    };

    let name: String = source_name.chars().take(TAG_NAME_MAX_CHARS).collect();
    sqlx::query("INSERT INTO tags (tenant_id, name, slug, category_id) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING")
        .bind(tenant.0)
        .bind(&name)
        .bind(&slug)
        .bind(category_id)
        .execute(&mut **transaction)
        .await?;
    sqlx::query_scalar("SELECT id FROM tags WHERE tenant_id = $1 AND slug = $2 AND category_id = $3")
        .bind(tenant.0)
        .bind(&slug)
        .bind(category_id)
        .fetch_optional(&mut **transaction)
        .await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_email_is_named_by_the_site_it_is_from_else_by_its_sender() {
        for (sender, name) in [
            ("Serious Eats <newsletter@seriouseats.com>", Some("Serious Eats")),
            ("\"Eats Weekly\" <hi@mail.seriouseats.com>", Some("Serious Eats")),
            ("Jeff Phillips <jeff@smoking-meat.com>", Some("Smoking-Meat.com")),
            ("Grandma Ruth <ruth@example.com>", Some("Grandma Ruth")),
            ("\"Chef, The\" <chef@news.example.com>", Some("Chef, The")),
            ("<hello@thefoodlab.co.uk>", Some("Thefoodlab")),
            ("pat@example.org", Some("Example")),
            ("  Milk Street <HELLO@MILKSTREET.COM> ", Some("Milk Street")),
            ("(unknown)", None),
            ("", None),
            ("<>", None),
        ] {
            assert_eq!(originator_from_sender(sender).as_deref(), name, "{sender}");
        }
    }

    #[test]
    fn a_lookalike_domain_is_not_a_known_site() {
        assert_eq!(known_source("notseriouseats.com"), None);
        assert_eq!(known_source("seriouseats.com.evil.example"), None);
        assert_eq!(known_source("a.b.seriouseats.com"), Some("Serious Eats"));
    }

    #[test]
    fn known_sites_win_over_everything_and_ignore_www() {
        let recipe = json!({"publisher": {"name": "Someone Else"}});

        assert_eq!(resolve_source_name("https://www.seriouseats.com/x", Some(&recipe)).as_deref(), Some("Serious Eats"));
        assert_eq!(resolve_source_name("https://cooking.nytimes.com/r/1", None).as_deref(), Some("New York Times Cooking"));
        assert_eq!(resolve_source_name("https://bonappetit.com/", None).as_deref(), Some("Bon Appétit"));
    }

    #[test]
    fn an_unknown_site_is_named_by_its_json_ld_publisher_or_author_then_its_domain() {
        let by = |recipe: Value| resolve_source_name("https://some-blog.com/p", Some(&recipe));

        assert_eq!(by(json!({"publisher": {"name": "  The Blog Co "}})).as_deref(), Some("The Blog Co"));
        assert_eq!(by(json!({"author": "Jane Cook "})).as_deref(), Some("Jane Cook"));
        assert_eq!(
            by(json!({"publisher": {"name": ""}, "author": "Jane"})).as_deref(),
            Some("Some Blog"),
            "falls to the domain when the object has no name"
        );
        assert_eq!(by(json!({"author": [{"name": "A"}]})).as_deref(), Some("Some Blog"));
        assert_eq!(by(json!({"author": "   "})).as_deref(), Some(""), "a blank string is returned as is, like Python");
        assert_eq!(resolve_source_name("https://some-blog.com/p", None).as_deref(), Some("Some Blog"));
    }

    #[test]
    fn domains_are_named_after_the_label_before_the_public_suffix() {
        for (url, expected) in [
            ("https://my-blog.co.uk/x", "My Blog"),
            ("https://recipes.example.com/x", "Example"),
            ("https://www.grandma_kitchen.org/x", "Grandma Kitchen"),
            ("https://localhost/x", "Localhost"),
            ("https://MIXED-Case.com/x", "Mixed Case"),
        ] {
            assert_eq!(resolve_source_name(url, None).as_deref(), Some(expected), "{url}");
        }
        assert_eq!(resolve_source_name("not a url", None), None);
        assert_eq!(resolve_source_name("https://192.0.2.1/", None).as_deref(), Some("2"), "Python's heuristic, unchanged");
    }
}
