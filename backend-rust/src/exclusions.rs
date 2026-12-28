//! Words that keep a recipe out of a bulk import (`/import/exclusions`): one list per
//! household, checked against recipe titles by Scan URL and by site imports.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::email_scan::{get_setting, set_setting};
use crate::error::ApiError;
use crate::extract::ValidJson;

const KEY: &str = "import_exclude_words";
/// How a site import records a page it left out for a word; followed by the word.
pub const EXCLUDED_DETAIL: &str = "Excluded word: ";
const MAX_WORDS: usize = 100;
const MAX_WORD_CHARS: usize = 50;

// ai: claude-sonnet-5-6 | 2026-12-28
/// The household's words, ready to be matched against titles.
pub struct Excluded(Vec<(String, Regex)>);

impl Excluded {
    pub fn new(words: Vec<String>) -> Self {
        Self(words.into_iter().filter_map(|word| pattern(&word).map(|pattern| (word, pattern))).collect())
    }

    pub async fn load(pool: &PgPool, tenant: TenantId) -> Result<Self, sqlx::Error> {
        Ok(Self::new(saved(pool, tenant).await?))
    }

    /// The first excluded word the title contains.
    pub fn word_in(&self, title: &str) -> Option<&str> {
        self.0.iter().find(|(_, pattern)| pattern.is_match(title)).map(|(word, _)| word.as_str())
    }
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// Whole words only, any case, singular or plural; the words of a phrase may be hyphenated.
fn pattern(word: &str) -> Option<Regex> {
    let stem = if word.len() > 4 && word.ends_with("oes") {
        &word[..word.len() - 2]
    } else if word.len() > 3 && word.ends_with('s') && !word.ends_with("ss") {
        &word[..word.len() - 1]
    } else {
        word
    };
    let parts: Vec<String> = stem.split_whitespace().map(regex::escape).collect();
    if parts.is_empty() {
        return None;
    }
    Regex::new(&format!(r"(?i)\b{}(?:es|s)?\b", parts.join(r"[\s-]+"))).ok()
}

/// Lower-cased, single-spaced, without blanks or repeats.
fn normalize(words: &[String]) -> Result<Vec<String>, ApiError> {
    let mut kept: Vec<String> = Vec::new();
    for word in words {
        let word = word.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        if word.chars().count() > MAX_WORD_CHARS {
            return Err(ApiError::invalid_field("words", "A word can be at most 50 characters."));
        }
        if !word.is_empty() && !kept.contains(&word) {
            kept.push(word);
        }
    }
    if kept.len() > MAX_WORDS {
        return Err(ApiError::invalid_field("words", "At most 100 words."));
    }
    Ok(kept)
}

async fn saved(pool: &PgPool, tenant: TenantId) -> Result<Vec<String>, sqlx::Error> {
    let text = get_setting(pool, tenant, KEY, "[]").await?;
    Ok(serde_json::from_str(&text).unwrap_or_else(|error| {
        tracing::warn!("[exclusions] the saved list is unreadable, using none: {error}");
        Vec::new()
    }))
}

#[derive(Serialize, Deserialize)]
struct Words {
    words: Vec<String>,
}

/// `GET /import/exclusions`
async fn list(State(state): State<AppState>, auth: AuthContext) -> Result<Json<Words>, ApiError> {
    Ok(Json(Words { words: saved(&state.pool, auth.tenant_id).await? }))
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// `PUT /import/exclusions`: replaces the list. Removing a word puts the pages that site
/// imports left out for a word back on their lists, to be judged again.
async fn replace(State(state): State<AppState>, auth: AuthContext, ValidJson(payload): ValidJson<Words>) -> Result<Json<Words>, ApiError> {
    let words = normalize(&payload.words)?;
    let removed = saved(&state.pool, auth.tenant_id).await?.iter().any(|word| !words.contains(word));
    let text = serde_json::json!(words).to_string();
    let mut transaction = state.pool.begin().await?;
    set_setting(&mut transaction, auth.tenant_id, KEY, &text).await?;
    if removed {
        sqlx::query(
            "UPDATE crawl_pages SET crp_status = 'pending', crp_detail = NULL, crp_checked_at = NULL \
             WHERE tenant_id = $1 AND crp_status = 'skipped' AND starts_with(crp_detail, $2)",
        )
        .bind(auth.tenant_id.0)
        .bind(EXCLUDED_DETAIL)
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;
    Ok(Json(Words { words }))
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/import/exclusions", get(list).put(replace))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_words_in_any_case_and_number() {
        let excluded = Excluded::new(["mushrooms", "broccoli", "tomatoes", "pea", "brussels sprouts"].map(str::to_owned).to_vec());

        assert_eq!(excluded.word_in("Cream of Mushroom Soup"), Some("mushrooms"));
        assert_eq!(excluded.word_in("Beef & BROCCOLI"), Some("broccoli"));
        assert_eq!(excluded.word_in("Tomato Egg Stir-Fry"), Some("tomatoes"));
        assert_eq!(excluded.word_in("Snow Peas with Garlic"), Some("pea"));
        assert_eq!(excluded.word_in("Roast Brussels-Sprouts"), Some("brussels sprouts"));
        for fine in ["Peanut Noodles", "Mushroomy Rice", "Brussels Waffles", "Kung Pao Chicken"] {
            assert_eq!(excluded.word_in(fine), None, "{fine}");
        }
    }
}
