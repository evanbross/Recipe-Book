//! `recipe-api repair-instructions [host]`: recipes saved from pages that group their steps into
//! sections kept only the section names. This reads those pages again and restores the steps,
//! only where the stored text is exactly what the faulty reader produced, so anything edited
//! since is left alone.
//!
//! `recipe-api repair-markup`: cleans the HTML tags and character codes that were saved as they
//! came, without reading any page again.

use std::time::Duration;

use reqwest::Url;
use serde_json::Value;
use sqlx::PgPool;

use crate::extraction;
use crate::page_fetcher::PageFetcher;
use crate::page_parser;
use crate::rich_text;

/// The pause between two pages, so a site isn't asked for them all at once.
const DELAY: Duration = Duration::from_secs(3);

#[derive(sqlx::FromRow)]
struct Saved {
    id: i32,
    /// A recipe waiting in the review queue rather than one in the book.
    queued: bool,
    title: String,
    source_url: String,
    instructions: String,
}

#[derive(Debug, Default, PartialEq)]
pub struct Repaired {
    pub checked: u32,
    pub repaired: u32,
    pub unreadable: u32,
}

/// The repaired text, if `stored` is what the old reader made of this page and that lost steps.
fn replacement(jsonld: &Value, stored: &str) -> Option<String> {
    let fixed = extraction::extract_from_jsonld(jsonld).instructions?;
    let faulty = extraction::flat_instructions(jsonld)?;
    (faulty != fixed && stored == faulty).then_some(fixed)
}

fn is_from(address: &str, site: &str) -> bool {
    let bare = |host: &str| host.to_ascii_lowercase().trim_start_matches("www.").to_owned();
    Url::parse(address).ok().and_then(|url| url.host_str().map(bare)) == Some(bare(site))
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// Every household's recipes (in the book or waiting for review) that came from a web page, or
/// only those from `site` (a host such as `example.com`, `www.` or not).
pub async fn repair_instructions(
    pool: &PgPool,
    fetcher: &PageFetcher,
    delay: Duration,
    site: Option<&str>,
) -> Result<Repaired, sqlx::Error> {
    let saved: Vec<Saved> = sqlx::query_as(
        "SELECT id, FALSE AS queued, title, source_url, instructions FROM recipes \
         WHERE source_url LIKE 'http%' AND instructions IS NOT NULL \
         UNION ALL \
         SELECT id, TRUE, title, web_source_url, instructions FROM email_recipe_candidates \
         WHERE status = 'pending' AND web_source_url IS NOT NULL AND instructions IS NOT NULL \
         ORDER BY queued, id",
    )
    .fetch_all(pool)
    .await?;
    let mut done = Repaired::default();
    for recipe in saved.into_iter().filter(|recipe| site.is_none_or(|site| is_from(&recipe.source_url, site))) {
        if done.checked > 0 {
            tokio::time::sleep(delay).await;
        }
        done.checked += 1;
        let fetched = match fetcher.fetch(&recipe.source_url).await {
            Ok(fetched) => fetched,
            Err(error) => {
                tracing::warn!("Could not read {} again: {error}", recipe.source_url);
                done.unreadable += 1;
                continue;
            }
        };
        let page = page_parser::parse_page_html(&fetched.text(), fetched.final_url.as_str());
        let Some(fixed) = page.jsonld_recipe.as_ref().and_then(|jsonld| replacement(jsonld, &recipe.instructions)) else {
            continue;
        };
        let update = if recipe.queued {
            "UPDATE email_recipe_candidates SET instructions = $2 WHERE id = $1 AND instructions = $3"
        } else {
            "UPDATE recipes SET instructions = $2 WHERE id = $1 AND instructions = $3"
        };
        let changed = sqlx::query(update).bind(recipe.id).bind(fixed).bind(&recipe.instructions).execute(pool).await?.rows_affected();
        if changed > 0 {
            done.repaired += 1;
            tracing::info!("Restored the steps of {:?}", recipe.title);
        }
    }
    Ok(done)
}

/// The command: with the usual pause between pages, and a summary at the end.
pub async fn run(pool: &PgPool, site: Option<&str>) -> Result<(), sqlx::Error> {
    let done = repair_instructions(pool, &PageFetcher::new(), DELAY, site).await?;
    tracing::info!("Checked {} pages: {} repaired, {} could not be read", done.checked, done.repaired, done.unreadable);
    Ok(())
}

// ai: claude-sonnet-5-6 | 2027-01-01
/// Every household's recipes, in the book and waiting for review. A field is written only
/// where cleaning changes it and it still holds what was read. Returns how many changed.
pub async fn repair_markup(pool: &PgPool) -> Result<u64, sqlx::Error> {
    type Clean = fn(&str) -> String;
    let fields: [(&str, &str, Clean); 11] = [
        ("recipes", "title", rich_text::line),
        ("recipes", "description", rich_text::marked),
        ("recipes", "ingredients", rich_text::plain),
        ("recipes", "instructions", rich_text::plain),
        ("recipes", "servings", rich_text::line),
        ("recipes", "notes", rich_text::plain),
        ("email_recipe_candidates", "title", rich_text::line),
        ("email_recipe_candidates", "description", rich_text::marked),
        ("email_recipe_candidates", "ingredients", rich_text::plain),
        ("email_recipe_candidates", "instructions", rich_text::plain),
        ("email_recipe_candidates", "servings", rich_text::line),
    ];
    let mut changed = 0;
    for (table, column, clean) in fields {
        // The names come from the list above, never from input.
        let read = format!("SELECT id, {column} FROM {table} WHERE {column} ~ '[<&]'");
        let saved: Vec<(i32, String)> = sqlx::query_as(sqlx::AssertSqlSafe(read)).fetch_all(pool).await?;
        for (id, old) in saved {
            let new = clean(&old);
            if new == old {
                continue;
            }
            let write = format!("UPDATE {table} SET {column} = $2 WHERE id = $1 AND {column} = $3");
            let rows = sqlx::query(sqlx::AssertSqlSafe(write)).bind(id).bind(&new).bind(&old).execute(pool).await?.rows_affected();
            if rows > 0 {
                changed += rows;
                tracing::info!("Cleaned {table}.{column} of {id}; it was: {old:?}");
            }
        }
    }
    Ok(changed)
}

pub async fn run_markup(pool: &PgPool) -> Result<(), sqlx::Error> {
    let changed = repair_markup(pool).await?;
    tracing::info!("Cleaned {changed} fields");
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{StaticPage, TestDatabase, serve_pages};

    const SECTIONED: &str = r#"{"@type":"Recipe","name":"Noodles","recipeIngredient":["noodles"],"recipeInstructions":[
        {"@type":"HowToSection","name":"Prepare:","itemListElement":[{"@type":"HowToStep","text":"Soak."}]},
        {"@type":"HowToSection","name":"Finish:","itemListElement":[{"@type":"HowToStep","text":"Fry."}]}]}"#;

    // ai: claude-sonnet-5-6 | 2027-01-01
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres)"]
    async fn saved_markup_is_cleaned_once_in_the_book_and_the_review_queue() {
        let database = TestDatabase::fresh().await;
        let tenant = database.household("ours").await;
        sqlx::query(
            "INSERT INTO recipes (tenant_id, title, description, source_type, image_pending, created_at, updated_at) \
             VALUES ($1, 'Mac &amp; Cheese', 'So <b>good</b>', 'web', FALSE, now(), now())",
        )
        .bind(tenant)
        .execute(&database.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO email_recipe_candidates (tenant_id, title, ingredients, status, created_at) \
             VALUES ($1, 'Plain', '<p>salt</p><p>oil</p>', 'pending', now())",
        )
        .bind(tenant)
        .execute(&database.pool)
        .await
        .unwrap();

        assert_eq!(repair_markup(&database.pool).await.unwrap(), 3);
        assert_eq!(repair_markup(&database.pool).await.unwrap(), 0);
        let saved: (String, String) = sqlx::query_as("SELECT title, description FROM recipes").fetch_one(&database.pool).await.unwrap();
        assert_eq!(saved, ("Mac & Cheese".to_owned(), "So **good**".to_owned()));
        let waiting: String =
            sqlx::query_scalar("SELECT ingredients FROM email_recipe_candidates").fetch_one(&database.pool).await.unwrap();
        assert_eq!(waiting, "salt\n\noil");
    }

    #[test]
    fn a_site_is_its_host_with_or_without_www() {
        assert!(is_from("https://www.Example.com/soup", "example.com"));
        assert!(!is_from("https://example.com.evil.test/soup", "example.com"));
    }

    #[test]
    fn only_text_the_old_reader_wrote_is_replaced() {
        let jsonld: Value = serde_json::from_str(SECTIONED).unwrap();

        assert_eq!(replacement(&jsonld, "1. Prepare:\n2. Finish:").as_deref(), Some("Prepare:\n1. Soak.\nFinish:\n1. Fry."));
        assert_eq!(replacement(&jsonld, "1. My own notes"), None);
        assert_eq!(replacement(&json!({"name": "Plain", "recipeInstructions": ["Mix."]}), "1. Mix."), None);
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres)"]
    async fn restores_saved_and_waiting_recipes_but_not_edited_ones() {
        let database = TestDatabase::fresh().await;
        let tenant = database.household("ours").await;
        let page = format!(r#"<html><head><script type="application/ld+json">{SECTIONED}</script></head></html>"#);
        let (port, _) = serve_pages(vec![StaticPage::ok("/noodles", "text/html", page)]).await;
        let url = format!("http://127.0.0.1:{port}/noodles");
        for (title, instructions) in [("broken", "1. Prepare:\n2. Finish:"), ("edited", "My way.")] {
            sqlx::query(
                "INSERT INTO recipes (tenant_id, title, source_url, instructions, source_type, image_pending, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, 'web', FALSE, now(), now())",
            )
            .bind(tenant)
            .bind(title)
            .bind(&url)
            .bind(instructions)
            .execute(&database.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO email_recipe_candidates (tenant_id, title, web_source_url, instructions, status, created_at) \
             VALUES ($1, 'waiting', $2, '1. Prepare:\n2. Finish:', 'pending', now())",
        )
        .bind(tenant)
        .bind(&url)
        .execute(&database.pool)
        .await
        .unwrap();

        let fetcher = PageFetcher::for_tests(&[port], 1 << 20);
        let elsewhere = repair_instructions(&database.pool, &fetcher, Duration::ZERO, Some("example.com")).await.unwrap();
        assert_eq!(elsewhere, Repaired::default());
        let done = repair_instructions(&database.pool, &fetcher, Duration::ZERO, Some("127.0.0.1")).await.unwrap();

        assert_eq!(done, Repaired { checked: 3, repaired: 2, unreadable: 0 });
        let texts: Vec<String> =
            sqlx::query_scalar("SELECT instructions FROM recipes UNION ALL SELECT instructions FROM email_recipe_candidates ORDER BY 1")
                .fetch_all(&database.pool)
                .await
                .unwrap();
        assert_eq!(texts, ["My way.", "Prepare:\n1. Soak.\nFinish:\n1. Fry.", "Prepare:\n1. Soak.\nFinish:\n1. Fry."]);
    }
}
