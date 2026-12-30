/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
//! `recipe-api enrich [--dry-run] [--limit N] [--recipe ID]`: recipes saved before source notes and several
//! photos were kept get them now. A recipe with a web address has its page read again (free);
//! one from an email has the email read again and Claude asked what was left out (one paid
//! call each). Notes the household already has are never overwritten.

use std::time::Duration;

use sqlx::PgPool;

use crate::app::AppState;
use crate::auth::TenantId;
use crate::capture;
use crate::email_parser::annotate_recipe;
use crate::email_scan::owns_gmail;
use crate::email_scan::text_with_photos;
use crate::extraction::{CaptureResult, PhotoRef};
use crate::gmail::{self, GmailClient};
use crate::page_parser;
use crate::recipe_photos;

/// Between sources, so no site or API is hurried.
const DELAY: Duration = Duration::from_millis(500);

#[derive(sqlx::FromRow)]
struct Saved {
    id: i32,
    tenant_id: i32,
    title: String,
    instructions: Option<String>,
    source_url: Option<String>,
    has_image: bool,
    gmail_message_id: Option<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Enriched {
    pub pages: u32,
    pub emails: u32,
    /// Recipes whose source can't be found again.
    pub no_source: u32,
    pub notes: u32,
    pub photos: usize,
    pub failed: u32,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Options {
    /// Only count what would be read.
    pub dry_run: bool,
    pub limit: Option<usize>,
    /// Only this recipe.
    pub recipe: Option<i32>,
}

impl Options {
    pub fn parse(arguments: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--dry-run" => options.dry_run = true,
                "--limit" => {
                    let limit = arguments.next().and_then(|value| value.parse().ok());
                    options.limit = Some(limit.ok_or("--limit needs a number")?);
                }
                "--recipe" => {
                    let id = arguments.next().and_then(|value| value.parse().ok());
                    options.recipe = Some(id.ok_or("--recipe needs a recipe id")?);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(options)
    }
}

/// Recipes with no notes and no downloaded source picture yet, so a second run takes up where
/// the first stopped. An email's message is found through its review-queue entry, or, for an
/// imported one, by the instant both rows were written in one transaction.
async fn pending(pool: &PgPool) -> Result<Vec<Saved>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.id, r.tenant_id, r.title, r.instructions, r.source_url, \
         COALESCE(r.image_key, '') <> '' AS has_image, COALESCE( \
            (SELECT s.gmail_message_id FROM email_recipe_candidates c JOIN scanned_emails s ON s.id = c.scanned_email_id \
             WHERE c.recipe_id = r.id AND c.tenant_id = r.tenant_id LIMIT 1), \
            (SELECT s.gmail_message_id FROM scanned_emails s WHERE s.tenant_id = r.tenant_id AND s.disposition = 'imported' \
             AND s.scanned_at = r.created_at LIMIT 1)) AS gmail_message_id \
         FROM recipes r \
         WHERE (r.source_type = 'email' OR r.source_url LIKE 'http%') AND COALESCE(r.notes, '') = '' \
         AND NOT EXISTS (SELECT 1 FROM recipe_photos p WHERE p.tenant_id = r.tenant_id AND p.pho_recipe_id = r.id \
             AND p.pho_source_url IS NOT NULL) \
         ORDER BY r.id",
    )
    .fetch_all(pool)
    .await
}

fn web_address(recipe: &Saved) -> Option<&str> {
    recipe.source_url.as_deref().filter(|url| url.starts_with("http"))
}

async fn from_page(state: &AppState, url: &str, has_image: bool) -> Result<(Option<String>, Vec<PhotoRef>), String> {
    let fetched = state.fetcher.fetch(url).await.map_err(|error| error.to_string())?;
    let page = page_parser::parse_page_html(&fetched.text(), fetched.final_url.as_str());
    let found = capture::from_page(CaptureResult::default(), &page);
    // The page's own picture, only for a recipe that has none (the one it has came from there).
    let main = capture::best_image_url(&page).filter(|_| !has_image);
    let mut photos: Vec<PhotoRef> = main.into_iter().map(|url| PhotoRef { url, step: None }).collect();
    photos.extend(found.photos);
    Ok((found.notes, photos))
}

async fn from_email(
    state: &AppState,
    gmail: &GmailClient,
    recipe: &Saved,
    message_id: &str,
) -> Result<(Option<String>, Vec<PhotoRef>), String> {
    let message = gmail.get_message(message_id).await.map_err(|error| error.to_string())?;
    let (_, _, body) = gmail::extract_text(&message);
    let (text, urls) = text_with_photos(&gmail::extract_html(&message), body);
    let steps = recipe.instructions.as_deref().unwrap_or_default();
    annotate_recipe(&state.claude, &recipe.title, steps, &text, &urls).await.map_err(|error| error.to_string())
}

pub async fn enrich(state: &AppState, options: Options, delay: Duration) -> Result<Enriched, Box<dyn std::error::Error>> {
    let mut done = Enriched::default();
    let mut recipes = pending(&state.pool).await?;
    recipes.retain(|recipe| options.recipe.is_none_or(|id| id == recipe.id));
    recipes.truncate(options.limit.unwrap_or(usize::MAX));
    let mut gmail = None;
    for recipe in recipes {
        let url = web_address(&recipe);
        match (url, &recipe.gmail_message_id) {
            (Some(_), _) => done.pages += 1,
            (None, Some(_)) => done.emails += 1,
            (None, None) => {
                done.no_source += 1;
                continue;
            }
        }
        if options.dry_run {
            continue;
        }
        let found = match (url, &recipe.gmail_message_id) {
            (Some(url), _) => from_page(state, url, recipe.has_image).await,
            (None, Some(message_id)) => {
                // ai: claude-sonnet-5-6 | 2026-12-29
                // Only the household Gmail belongs to has its emails read again.
                if !owns_gmail(state, TenantId(recipe.tenant_id)).await? {
                    done.no_source += 1;
                    continue;
                }
                if gmail.is_none() {
                    gmail = Some(GmailClient::open(&state.config.email_scan).await?);
                }
                match &gmail {
                    Some(client) => from_email(state, client, &recipe, message_id).await,
                    None => continue,
                }
            }
            (None, None) => continue,
        };
        match found {
            Ok((notes, photos)) => {
                let tenant = TenantId(recipe.tenant_id);
                if let Some(notes) = notes {
                    let written = sqlx::query(
                        "UPDATE recipes SET notes = $3, updated_at = now() AT TIME ZONE 'UTC' \
                         WHERE id = $1 AND tenant_id = $2 AND COALESCE(notes, '') = ''",
                    )
                    .bind(recipe.id)
                    .bind(tenant.0)
                    .bind(notes)
                    .execute(&state.pool)
                    .await?;
                    done.notes += u32::from(written.rows_affected() > 0);
                }
                let added = recipe_photos::save_from_source(state, tenant, recipe.id, &photos).await;
                done.photos += added;
                tracing::info!("{}: {:?} got {added} photo(s)", recipe.id, recipe.title);
            }
            Err(error) => {
                tracing::warn!("{}: could not read the source of {:?}: {error}", recipe.id, recipe.title);
                done.failed += 1;
            }
        }
        tokio::time::sleep(delay).await;
    }
    Ok(done)
}

/// The command: with the usual pause between sources, and a summary at the end.
pub async fn run(state: &AppState, arguments: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let options = Options::parse(arguments)?;
    let done = enrich(state, options, DELAY).await?;
    tracing::info!(
        "{}{} web pages and {} emails (one Claude call each), {} with no source to read; \
         added {} notes and {} photos; {} failed",
        if options.dry_run { "Dry run: would read " } else { "Read " },
        done.pages,
        done.emails,
        done.no_source,
        done.notes,
        done.photos,
        done.failed,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{StaticPage, TestDatabase, serve_pages};

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn adds_a_pages_notes_without_overwriting_and_finds_an_imported_emails_message() {
        let database = TestDatabase::fresh().await;
        let tenant = database.household("ours").await;
        let page = r#"<html><body><div class="wprm-recipe-notes"><p>Rest it.</p><p>Freezes well.</p></div></body></html>"#;
        let (port, _) = serve_pages(vec![StaticPage::ok("/loaf", "text/html", page.to_owned())]).await;
        let url = format!("http://127.0.0.1:{port}/loaf");
        for (title, source_type, source_url, notes) in [
            ("web", "web", Some(url.as_str()), None),
            ("mine", "web", Some(url.as_str()), Some("Grandma's")),
            ("mail", "email", None, None),
        ] {
            sqlx::query(
                "INSERT INTO recipes (tenant_id, title, source_type, source_url, notes, image_pending, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, FALSE, '2026-01-02 03:04:05.000006', now())",
            )
            .bind(tenant)
            .bind(title)
            .bind(source_type)
            .bind(source_url)
            .bind(notes)
            .execute(&database.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO scanned_emails (tenant_id, gmail_message_id, disposition, scanned_at) \
             VALUES ($1, 'm1', 'imported', '2026-01-02 03:04:05.000006')",
        )
        .bind(tenant)
        .execute(&database.pool)
        .await
        .unwrap();
        let mut state = database.state();
        state.fetcher = crate::page_fetcher::PageFetcher::for_tests(&[port], 1 << 20);

        let waiting = pending(&state.pool).await.unwrap();
        let found: Vec<_> = waiting.iter().map(|r| (r.title.as_str(), r.gmail_message_id.as_deref())).collect();
        assert_eq!(found, [("web", Some("m1")), ("mail", Some("m1"))], "a recipe with its own notes is left alone");

        let dry = enrich(&state, Options { dry_run: true, ..Options::default() }, Duration::ZERO).await.unwrap();
        assert_eq!(dry, Enriched { pages: 1, emails: 1, ..Enriched::default() });
        let only_the_mail = Options::parse(&["--dry-run", "--recipe", &waiting[1].id.to_string()].map(str::to_owned)).unwrap();
        let one = enrich(&state, only_the_mail, Duration::ZERO).await.unwrap();
        assert_eq!(one, Enriched { emails: 1, ..Enriched::default() });
        let done = enrich(&state, Options { limit: Some(1), ..Options::default() }, Duration::ZERO).await.unwrap();
        assert_eq!(done, Enriched { pages: 1, notes: 1, ..Enriched::default() });
        let notes: Vec<Option<String>> = sqlx::query_scalar("SELECT notes FROM recipes ORDER BY id").fetch_all(&state.pool).await.unwrap();
        assert_eq!(notes, [Some("Rest it.\nFreezes well.".to_owned()), Some("Grandma's".to_owned()), None]);
    }
}
