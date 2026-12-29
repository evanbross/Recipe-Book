//! Picking pictures for recipes that arrive by email. Port of
//! `backend/app/services/image_candidates.py`.
//!
//! An email's pictures are scored (big, early, food-related alt text, from the linked recipe
//! page's own `og:image` best of all) and stored as candidates for the user to choose from. Each choice is remembered per sender; once a sender's choices agree three
//! times and the best candidate scores 80 or more, the picture is applied without asking.
//!
//! Fetching is separate from storing, so no database connection is held while a page or
//! picture downloads.

use scraper::{Html, Selector};
use sqlx::PgConnection;

use crate::app::AppState;
use crate::auth::TenantId;
use crate::email_links::split_address;
use crate::images::{METADATA_TITLE_CHARS, SUPPORTED_IMAGE_MEDIA_TYPES, clipped, store_image};
use crate::page_parser::parse_page_html;
use crate::recipes::{RecipeRepository, url_domain};
use regex::Regex;

const MAX_CANDIDATES: usize = crate::recipe_photos::MAX_PHOTOS;
/// Confirmed picks a sender needs before its best candidate is applied unasked.
const AUTO_SELECT_MIN_PICKS: i32 = 3;
const AUTO_SELECT_MIN_SCORE: i32 = 80;
/// What the linked recipe page's own picture scores.
const SOURCE_PAGE_SCORE: i32 = 92;
/// `recipe_image_candidates.image_url` is `VARCHAR(2048)`.
const MAX_URL_CHARS: usize = 2048;

const FOOD_KEYWORDS: &[&str] = &[
    "recipe",
    "food",
    "dish",
    "meal",
    "cooking",
    "bake",
    "baked",
    "soup",
    "salad",
    "cake",
    "bread",
    "pasta",
    "chicken",
    "beef",
    "fish",
    "dessert",
    "dinner",
    "lunch",
    "breakfast",
    "ingredient",
    "roast",
    "grill",
    "fry",
    "saute",
];

/// Parts of an address that mark a logo, tracking pixel, avatar and the like.
const BAD_URL_PARTS: &[&str] = &[
    "/logo",
    "/icon",
    "/badge",
    "pixel",
    "beacon",
    "tracking",
    "spacer",
    "transparent",
    "1x1",
    "2x2",
    "placeholder",
    "/avatar",
    "/header-img",
    "/footer-img",
    "/nav-",
    "/brand",
    "open.php",
];

const RECIPE_LINK_KEYWORDS: &[&str] = &[
    "view recipe",
    "get recipe",
    "see recipe",
    "full recipe",
    "view the recipe",
    "make it",
    "cook it",
    "make this",
    "get the recipe",
    "click here",
    "read more",
    "view online",
    "view full",
    "see full recipe",
];

/// What a sender's past choices say about its pictures.
struct Preference {
    url_domain: Option<String>,
    preferred_rank: Option<i32>,
}

/// The part of a sender address after the `@`, lower-cased (`Chef <chef@news.example.com>`
/// gives `news.example.com`); empty if there is none.
pub fn extract_sender_domain(sender: &str) -> String {
    let pattern = Regex::new(r"@([\w.-]+)").expect("constant pattern");
    pattern.captures(sender).map(|found| found[1].to_lowercase()).unwrap_or_default()
}

/// `int(str(value).strip().rstrip("px% \t"))`: "600", "600px" and "50%" all read as a number.
fn parse_dimension(value: Option<&str>) -> Option<i64> {
    let text = value?.trim();
    if text.is_empty() {
        return None;
    }
    text.trim_end_matches(['p', 'x', '%', ' ', '\t']).parse().ok()
}

/// 0-100: bigger, earlier in the email, and food-related alt text all score higher.
fn score_email_image(alt: &str, width: Option<i64>, height: Option<i64>, position: usize) -> i32 {
    let mut score: i32 = 30;
    match (width, height) {
        (Some(width), Some(height)) if width != 0 && height != 0 => {
            let area = (width * height) as f64;
            score += ((area / 200_000.0 * 30.0) as i32).min(30);
        }
        _ => score += 5, // unknown size: a small neutral bonus
    }
    // Earlier images tend to be the hero image.
    score += (18 - position as i32 * 3).max(0);
    let alt = alt.to_lowercase();
    if FOOD_KEYWORDS.iter().any(|keyword| alt.contains(keyword)) {
        score += 12;
    }
    score.clamp(0, 100)
}

/// The scored `<img>` pictures of an email, in document order. Logos, pixels and tiny
/// pictures are left out, but still count toward the position of those after them.
fn extract_email_images(html: &str) -> Vec<(String, i32)> {
    let document = Html::parse_document(html);
    let images = Selector::parse("img").expect("a constant selector is valid");
    let mut found = Vec::new();
    for (position, image) in document.select(&images).enumerate() {
        let source = image.value().attr("src").unwrap_or_default();
        if !(source.starts_with("http://") || source.starts_with("https://")) {
            continue;
        }
        let lower = source.to_lowercase();
        if BAD_URL_PARTS.iter().any(|bad| lower.contains(bad)) {
            continue;
        }
        let width = parse_dimension(image.value().attr("width"));
        let height = parse_dimension(image.value().attr("height"));
        if let (Some(width), Some(height)) = (width, height)
            && (width <= 10 || height <= 10)
        {
            continue;
        }
        found.push((source.to_owned(), score_email_image(image.value().attr("alt").unwrap_or_default(), width, height, position)));
    }
    found
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// The email's pictures (without logos, pixels and the like), each once, in document order.
pub fn email_photo_urls(html: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for (url, _) in extract_email_images(html) {
        if url.chars().count() <= MAX_URL_CHARS && !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

/// The most likely "view recipe" link in the email: the first whose path says recipe, or
/// whose text reads like a recipe button.
fn extract_source_url(html: &str) -> Option<String> {
    let document = Html::parse_document(html);
    let anchors = Selector::parse("a[href]").expect("a constant selector is valid");
    for anchor in document.select(&anchors) {
        let href = anchor.value().attr("href").unwrap_or_default();
        if !(href.starts_with("http://") || href.starts_with("https://")) {
            continue;
        }
        let (_, _, path) = split_address(href);
        if path.to_lowercase().contains("/recipe") {
            return Some(href.to_owned());
        }
        // BeautifulSoup's `get_text(strip=True)`: each piece trimmed, joined with nothing.
        let text: String = anchor.text().map(str::trim).collect::<Vec<_>>().concat().to_lowercase();
        if RECIPE_LINK_KEYWORDS.iter().any(|keyword| text.contains(keyword)) {
            return Some(href.to_owned());
        }
    }
    None
}

fn apply_preference_boost(url: &str, rank: usize, score: i32, preference: &Preference) -> i32 {
    let mut bonus = 0;
    if preference.url_domain.as_deref().is_some_and(|domain| !domain.is_empty() && url_domain(url) == domain) {
        bonus += 25;
    }
    if preference.preferred_rank.is_some_and(|preferred| usize::try_from(preferred) == Ok(rank)) {
        bonus += 10;
    }
    (score + bonus).min(100)
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Every picture worth offering for an email, best first: the linked recipe page's own
/// picture (if the page can be fetched), then the email's `<img>` pictures. A picture found
/// twice keeps its better score. Needs the network, so call it before opening a transaction.
pub async fn gather_candidates(state: &AppState, html_body: &str) -> Vec<(String, i32)> {
    let mut scored: Vec<(String, i32)> = Vec::new();

    if let Some(source_url) = extract_source_url(html_body) {
        match state.fetcher.fetch(&source_url).await {
            Ok(fetched) => {
                let page = parse_page_html(&fetched.text(), fetched.final_url.as_str());
                if let Some(og_image_url) = page.og_image_url {
                    scored.push((og_image_url, SOURCE_PAGE_SCORE));
                }
            }
            Err(error) => tracing::warn!("Failed to fetch source URL {source_url} for image extraction: {error}"),
        }
    }

    for (url, score) in extract_email_images(html_body) {
        match scored.iter_mut().find(|(known, _)| *known == url) {
            Some((_, known_score)) => *known_score = (*known_score).max(score),
            None => scored.push((url, score)),
        }
    }
    // Stable, so equal scores keep the order they were found in.
    scored.sort_by_key(|scored_image| std::cmp::Reverse(scored_image.1));
    scored
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Stores the best of `scored` as the recipe's candidates, nudged by what this sender's
/// earlier choices say. Returns whether any were stored (then the recipe is "image pending").
/// The caller owns the transaction.
pub async fn store_candidates(
    connection: &mut PgConnection,
    tenant: TenantId,
    recipe_id: i32,
    sender: &str,
    scored: Vec<(String, i32)>,
) -> Result<bool, sqlx::Error> {
    let sender_domain = extract_sender_domain(sender);
    // Skipped, not stored: the column holds 2048 characters, and such an address is no picture.
    let mut scored: Vec<(String, i32)> = scored.into_iter().filter(|(url, _)| url.chars().count() <= MAX_URL_CHARS).collect();
    if scored.is_empty() {
        return Ok(false);
    }

    let preference: Option<(Option<String>, Option<i32>)> = if sender_domain.is_empty() {
        None
    } else {
        sqlx::query_as("SELECT url_domain, preferred_rank FROM email_image_preferences WHERE tenant_id = $1 AND sender_domain = $2")
            .bind(tenant.0)
            .bind(&sender_domain)
            .fetch_optional(&mut *connection)
            .await?
    };
    if let Some((url_domain, preferred_rank)) = preference {
        let preference = Preference { url_domain, preferred_rank };
        scored = scored
            .iter()
            .enumerate()
            .map(|(rank, (url, score))| (url.clone(), apply_preference_boost(url, rank, *score, &preference)))
            .collect();
        scored.sort_by_key(|scored_image| std::cmp::Reverse(scored_image.1));
    }

    for (rank, (url, score)) in scored.into_iter().take(MAX_CANDIDATES).enumerate() {
        sqlx::query(
            "INSERT INTO recipe_image_candidates (tenant_id, recipe_id, image_url, score, rank, selected, sender_domain, created_at) \
             VALUES ($1, $2, $3, $4, $5, false, $6, now() AT TIME ZONE 'UTC')",
        )
        .bind(tenant.0)
        .bind(recipe_id)
        .bind(&url)
        .bind(score)
        .bind(rank as i32)
        .bind(&sender_domain)
        .execute(&mut *connection)
        .await?;
    }
    Ok(true)
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// After the recipe is saved: if its best candidate scores 80+ and the sender has three
/// confirmed picks, downloads it and makes it the recipe's image. Returns whether it did.
/// Never fails the caller: a recipe left "image pending" can still be picked by hand.
pub async fn maybe_auto_apply(state: &AppState, tenant: TenantId, recipe_id: i32) -> bool {
    match try_auto_apply(state, tenant, recipe_id).await {
        Ok(applied) => applied,
        Err(error) => {
            tracing::warn!("Auto-apply failed for recipe {recipe_id}: {error}");
            false
        }
    }
}

async fn try_auto_apply(state: &AppState, tenant: TenantId, recipe_id: i32) -> Result<bool, sqlx::Error> {
    let top: Option<(i32, String, i32, Option<String>)> = sqlx::query_as(
        "SELECT id, image_url, score, sender_domain FROM recipe_image_candidates \
         WHERE recipe_id = $1 AND tenant_id = $2 ORDER BY rank, id LIMIT 1",
    )
    .bind(recipe_id)
    .bind(tenant.0)
    .fetch_optional(&state.pool)
    .await?;
    let Some((candidate_id, image_url, score, sender_domain)) = top else { return Ok(false) };
    let Some(sender_domain) = sender_domain.filter(|domain| !domain.is_empty()) else { return Ok(false) };

    let picks: Option<i32> =
        sqlx::query_scalar("SELECT selection_count FROM email_image_preferences WHERE tenant_id = $1 AND sender_domain = $2")
            .bind(tenant.0)
            .bind(&sender_domain)
            .fetch_optional(&state.pool)
            .await?;
    let Some(picks) = picks.filter(|picks| *picks >= AUTO_SELECT_MIN_PICKS) else { return Ok(false) };
    if score < AUTO_SELECT_MIN_SCORE {
        return Ok(false);
    }
    let Some(title) = RecipeRepository::new(&state.pool).title(tenant, recipe_id).await? else { return Ok(false) };
    tracing::info!("Auto-selecting image for recipe {recipe_id} from sender domain {sender_domain} (score={score}, picks={picks})");

    let fetched = match state.fetcher.fetch(&image_url).await {
        Ok(fetched) => fetched,
        Err(error) => {
            tracing::warn!("Auto-apply image download failed for recipe {recipe_id} ({image_url}): {error}");
            return Ok(false);
        }
    };
    if !SUPPORTED_IMAGE_MEDIA_TYPES.contains(&fetched.content_type.as_str()) {
        tracing::warn!("Auto-apply skipped for recipe {recipe_id}: unsupported image type '{}' ({image_url})", fetched.content_type);
        return Ok(false);
    }
    let short_title = clipped(&title, METADATA_TITLE_CHARS);
    let stored =
        match store_image(state, tenant, fetched.bytes, &fetched.content_type, &[("source-type", "email"), ("recipe-title", &short_title)])
            .await
        {
            Ok(stored) => stored,
            Err(error) => {
                tracing::warn!("Auto-apply image could not be stored for recipe {recipe_id} ({image_url}): {error:?}");
                return Ok(false);
            }
        };

    let outcome = async {
        let mut transaction = state.pool.begin().await?;
        let updated = sqlx::query(
            "UPDATE recipes SET image_key = $3, image_url = NULL, thumbnail_key = $4, thumbnail_url = NULL, \
             image_pending = false, updated_at = now() AT TIME ZONE 'UTC' WHERE id = $1 AND tenant_id = $2",
        )
        .bind(recipe_id)
        .bind(tenant.0)
        .bind(&stored.image_key)
        .bind(&stored.thumbnail_key)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        sqlx::query("UPDATE recipe_image_candidates SET selected = true WHERE id = $1 AND tenant_id = $2")
            .bind(candidate_id)
            .bind(tenant.0)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok::<u64, sqlx::Error>(updated)
    }
    .await;
    match outcome {
        Ok(updated) if updated > 0 => {
            // Bookkeeping that logs its own failure; it can't turn a saved image into a failure.
            state.storage.tag_with_recipe_id(&[&stored.image_key, &stored.thumbnail_key], recipe_id).await;
            Ok(true)
        }
        other => {
            // The recipe went away, or the update failed: nothing will reference the new objects.
            if let Err(error) = state.storage.delete(&[&stored.image_key, &stored.thumbnail_key]).await {
                tracing::warn!("Could not remove an unreferenced auto-applied image {}: {error}", stored.image_key);
            }
            other.map(|_| false)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn the_sender_domain_is_what_follows_the_at_sign_in_lower_case() {
        assert_eq!(extract_sender_domain("Chef <chef@News.Example.com>"), "news.example.com");
        assert_eq!(extract_sender_domain("chef@example.com"), "example.com");
        assert_eq!(extract_sender_domain("no address"), "");
    }

    #[test]
    fn dimensions_accept_pixels_and_percent_and_reject_the_rest() {
        assert_eq!(parse_dimension(Some("600")), Some(600));
        assert_eq!(parse_dimension(Some(" 600px ")), Some(600));
        assert_eq!(parse_dimension(Some("50%")), Some(50));
        assert_eq!(parse_dimension(Some("auto")), None);
        assert_eq!(parse_dimension(Some("")), None);
        assert_eq!(parse_dimension(None), None);
    }

    #[test]
    fn a_picture_scores_for_size_position_and_food_words_and_tops_out_at_ninety() {
        assert_eq!(score_email_image("", None, None, 0), 53, "30 + 5 unknown size + 18 first");
        assert_eq!(score_email_image("", None, None, 6), 35, "nothing left for a late position");
        assert_eq!(score_email_image("a bowl of Soup", None, None, 6), 47);
        assert_eq!(score_email_image("", Some(600), Some(400), 1), 30 + 30 + 15, "the size bonus is capped at 30");
        assert_eq!(
            score_email_image("pasta", Some(1200), Some(900), 0),
            90,
            "30 base + 30 size cap + 18 first + 12 food: the most a picture can score"
        );
        assert_eq!(score_email_image("", Some(100), Some(100), 0), 30 + 1 + 18, "int() truncates");
        assert_eq!(score_email_image("", Some(0), Some(500), 0), 53, "a zero dimension counts as unknown");
    }

    #[test]
    fn logos_pixels_small_and_non_http_pictures_are_skipped_but_still_count_for_position() {
        let html = r#"
            <img src="https://a.com/logo.png">
            <img src="data:image/png;base64,xx">
            <img src="https://a.com/tiny.jpg" width="8" height="500">
            <img src="https://a.com/hero.jpg" width="600" height="400" alt="Dinner">
            <img src="https://a.com/second.jpg">
            <img>
            <img src="HTTP://a.com/shouting.jpg">"#;

        let images = extract_email_images(html);

        assert_eq!(
            images,
            [
                ("https://a.com/hero.jpg".to_owned(), score_email_image("Dinner", Some(600), Some(400), 3)),
                ("https://a.com/second.jpg".to_owned(), score_email_image("", None, None, 4)),
            ]
        );
    }

    #[test]
    fn the_source_link_is_the_first_whose_path_or_text_says_recipe() {
        let by_path =
            r#"<a href="https://a.com/about">About</a><a href="https://a.com/recipes/soup">Soup</a><a href="https://a.com/recipe/x">x</a>"#;
        let by_text = r#"<a href="mailto:a@b.c">Get recipe</a><a href="https://a.com/p/1"><b>View recipe</b></a>"#;
        let by_split_text = r#"<a href="https://a.com/p/2"><b>Get</b><b> the recipe</b></a>"#;

        assert_eq!(extract_source_url(by_path).as_deref(), Some("https://a.com/recipes/soup"));
        assert_eq!(extract_source_url(by_text).as_deref(), Some("https://a.com/p/1"));
        assert_eq!(extract_source_url(by_split_text), None, "pieces are joined with nothing, so 'Getthe recipe' matches no phrase");
        let split_by_markup = r#"<a href="https://a.com/p/3"><b>View</b> <i>recipe</i></a>"#;
        assert_eq!(extract_source_url(split_by_markup), None, "'Viewrecipe': a space between tags is a piece that is dropped");
        assert_eq!(extract_source_url("<p>no links</p>"), None);
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[test]
    fn the_pictures_and_source_link_found_match_the_recorded_ones() {
        let samples = [
            r#"<img src="https://a.com/logo.png"><img src="https://a.com/hero.jpg" width="600" height="400" alt="Dinner tonight">
               <img src="https://a.com/b.jpg" width="50%" height="auto"><img src="https://a.com/c.jpg" width="1200px" height="900px">
               <img src="https://a.com/d.jpg" width="9" height="9"><img src="http://a.com/e.jpg" alt="A tasty COOKING moment">
               <img src="//a.com/f.jpg"><img><img src="https://a.com/g.jpg" width="0" height="300">"#,
            r#"<a href="https://a.com/about">About</a><a href="https://a.com/recipes/soup">Soup</a>"#,
            r#"<a href="https://a.com/p/1"><b>View recipe</b></a>"#,
            r#"<a href="https://a.com/p/3"><b>View</b> <i>recipe</i></a><a href="https://a.com/p/4">click HERE</a>"#,
            r#"<a href="https://a.com/RECIPE">x</a>"#,
            "<p>nothing</p>",
        ];
        // ai: claude-sonnet-5-6 | 2026-12-28
        // Recorded from the retired Python backend, so behaviour stays what it was.
        let expected: Value = serde_json::from_str(include_str!("test_fixtures/email_images.json")).expect("the recorded results");

        let ours: Vec<Value> = samples.iter().map(|html| json!((extract_email_images(html), extract_source_url(html)))).collect();

        assert_eq!(json!(ours), expected);
    }

    #[test]
    fn a_preference_adds_for_the_hosts_picked_before_and_the_rank_picked_before() {
        let preference = Preference { url_domain: Some("img.example.com".to_owned()), preferred_rank: Some(1) };

        assert_eq!(apply_preference_boost("https://img.example.com/a.jpg", 1, 50, &preference), 85);
        assert_eq!(apply_preference_boost("https://img.example.com/a.jpg", 0, 50, &preference), 75);
        assert_eq!(apply_preference_boost("https://other.com/a.jpg", 1, 50, &preference), 60);
        assert_eq!(apply_preference_boost("https://img.example.com/a.jpg", 1, 90, &preference), 100);
        assert_eq!(apply_preference_boost("https://x.com/a.jpg", 0, 50, &Preference { url_domain: None, preferred_rank: None }), 50);
    }
}
