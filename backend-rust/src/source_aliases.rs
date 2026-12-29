/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
//! Other names a household counts as one recipe source: an author ("J. Kenji Lopez-Alt" is
//! Serious Eats) or another spelling. Names are matched by their slug, so case, accents and
//! punctuation don't matter. New recipes and source tags take the real name (`canonical`), and
//! adding an alias renames what the household already has.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::error::{ApiError, FieldIssue};
use crate::extract::{ValidJson, ValidPath};
use crate::slug::slugify;
use crate::sources;

/// `recipes.source_originator` is free text, but a source tag's name is `String(100)`.
const NAME_MAX_CHARS: usize = 100;

// ai: claude-sonnet-5-6 | 2026-12-28
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct SourceAliasOut {
    #[sqlx(rename = "sal_id")]
    id: i32,
    #[sqlx(rename = "sal_alias")]
    alias: String,
    #[sqlx(rename = "sal_source")]
    source: String,
}

#[derive(Debug, Serialize)]
pub struct SourceAliasSaved {
    #[serde(flatten)]
    alias: SourceAliasOut,
    /// How many existing recipes took the real name.
    renamed: u64,
}

#[derive(Debug, Deserialize)]
pub struct SourceAliasIn {
    alias: String,
    source: String,
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// The name `name` goes by in this household: the source it is an alias of, else itself.
pub async fn canonical(transaction: &mut Transaction<'_, Postgres>, tenant: TenantId, name: &str) -> Result<String, sqlx::Error> {
    let source: Option<String> = sqlx::query_scalar("SELECT sal_source FROM source_aliases WHERE tenant_id = $1 AND sal_alias_key = $2")
        .bind(tenant.0)
        .bind(slugify(name))
        .fetch_optional(&mut **transaction)
        .await?;
    Ok(source.unwrap_or_else(|| name.to_owned()))
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// Saves the alias and applies it to the household's recipes and source tags. An alias already
/// saved gets the new source. Chains are flattened: an alias of an alias points at the end one.
async fn save(
    transaction: &mut Transaction<'_, Postgres>,
    tenant: TenantId,
    alias: &str,
    source: &str,
) -> Result<SourceAliasSaved, ApiError> {
    let key = slugify(alias);
    if key.is_empty() {
        return Err(invalid("alias", "Enter a name with letters or numbers in it."));
    }
    let source = canonical(transaction, tenant, source).await?;
    if slugify(&source).is_empty() {
        return Err(invalid("source", "Enter a name with letters or numbers in it."));
    }
    if slugify(&source) == key {
        return Err(invalid("source", "That is the same name as the alias."));
    }

    let saved: SourceAliasOut = sqlx::query_as(
        "INSERT INTO source_aliases (tenant_id, sal_alias, sal_alias_key, sal_source) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (tenant_id, sal_alias_key) DO UPDATE SET sal_alias = excluded.sal_alias, sal_source = excluded.sal_source \
         RETURNING sal_id, sal_alias, sal_source",
    )
    .bind(tenant.0)
    .bind(alias)
    .bind(&key)
    .bind(&source)
    .fetch_one(&mut **transaction)
    .await?;

    // Aliases that pointed at this name now point where it does.
    let pointing: Vec<(i32, String)> = sqlx::query_as("SELECT sal_id, sal_source FROM source_aliases WHERE tenant_id = $1")
        .bind(tenant.0)
        .fetch_all(&mut **transaction)
        .await?;
    let stale: Vec<i32> = pointing.into_iter().filter(|(_, name)| slugify(name) == key).map(|(id, _)| id).collect();
    sqlx::query("UPDATE source_aliases SET sal_source = $3 WHERE tenant_id = $1 AND sal_id = ANY($2)")
        .bind(tenant.0)
        .bind(&stale)
        .bind(&source)
        .execute(&mut **transaction)
        .await?;

    let renamed = rename_recipes(transaction, tenant, &key, &source).await?;
    merge_source_tag(transaction, tenant, &key, &source).await?;
    Ok(SourceAliasSaved { alias: saved, renamed })
}

async fn rename_recipes(
    transaction: &mut Transaction<'_, Postgres>,
    tenant: TenantId,
    key: &str,
    source: &str,
) -> Result<u64, sqlx::Error> {
    let names: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT source_originator FROM recipes WHERE tenant_id = $1 AND source_originator IS NOT NULL")
            .bind(tenant.0)
            .fetch_all(&mut **transaction)
            .await?;
    let matching: Vec<String> = names.into_iter().filter(|name| slugify(name) == key).collect();
    let result = sqlx::query("UPDATE recipes SET source_originator = $3 WHERE tenant_id = $1 AND source_originator = ANY($2)")
        .bind(tenant.0)
        .bind(&matching)
        .bind(source)
        .execute(&mut **transaction)
        .await?;
    Ok(result.rows_affected())
}

/// Moves the recipes of the alias's "Source" tag, if it has one, to the real source's tag.
async fn merge_source_tag(
    transaction: &mut Transaction<'_, Postgres>,
    tenant: TenantId,
    key: &str,
    source: &str,
) -> Result<(), sqlx::Error> {
    let old: Option<i32> = sqlx::query_scalar(
        "SELECT t.id FROM tags t JOIN tag_categories c ON c.id = t.category_id \
         WHERE t.tenant_id = $1 AND t.slug = $2 AND c.slug = $3",
    )
    .bind(tenant.0)
    .bind(key)
    .bind(sources::SOURCE_CATEGORY_SLUG)
    .fetch_optional(&mut **transaction)
    .await?;
    let Some(old) = old else {
        return Ok(());
    };
    let Some(new) = sources::get_or_create_source_tag(transaction, tenant, source).await? else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO recipe_tags (recipe_id, tag_id) SELECT recipe_id, $2 FROM recipe_tags WHERE tag_id = $1 ON CONFLICT DO NOTHING",
    )
    .bind(old)
    .bind(new)
    .execute(&mut **transaction)
    .await?;
    sqlx::query("DELETE FROM recipe_tags WHERE tag_id = $1").bind(old).execute(&mut **transaction).await?;
    sqlx::query("DELETE FROM tags WHERE id = $1 AND tenant_id = $2").bind(old).bind(tenant.0).execute(&mut **transaction).await?;
    Ok(())
}

fn invalid(field: &str, message: &str) -> ApiError {
    ApiError::Validation(vec![FieldIssue::body_field(field, message)])
}

fn name_of(field: &str, value: &str) -> Result<String, ApiError> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > NAME_MAX_CHARS {
        return Err(invalid(field, "Enter a name of 1 to 100 characters."));
    }
    Ok(value.to_owned())
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// A web address typed as a source ("SeriousEats.com") becomes the name captures give that
/// site; anything else is taken as typed.
fn source_name(typed: &str) -> String {
    let lower = typed.to_lowercase();
    let address = lower.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/');
    let is_domain = !address.contains(char::is_whitespace)
        && address
            .rsplit_once('.')
            .is_some_and(|(name, end)| !name.is_empty() && end.len() >= 2 && end.chars().all(|c| c.is_ascii_alphabetic()));
    let named = is_domain.then(|| sources::resolve_source_name(&format!("https://{address}"), None)).flatten();
    named.unwrap_or_else(|| typed.to_owned())
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// `GET /sources/aliases`
pub async fn list_aliases(State(state): State<AppState>, auth: AuthContext) -> Result<Json<Vec<SourceAliasOut>>, ApiError> {
    let aliases = sqlx::query_as(
        "SELECT sal_id, sal_alias, sal_source FROM source_aliases WHERE tenant_id = $1 ORDER BY lower(sal_source), lower(sal_alias)",
    )
    .bind(auth.tenant_id.0)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(aliases))
}

/// `POST /sources/aliases`
pub async fn create_alias(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<SourceAliasIn>,
) -> Result<(StatusCode, Json<SourceAliasSaved>), ApiError> {
    let alias = name_of("alias", &payload.alias)?;
    let source = source_name(&name_of("source", &payload.source)?);
    let mut transaction = state.pool.begin().await?;
    let saved = save(&mut transaction, auth.tenant_id, &alias, &source).await?;
    transaction.commit().await?;
    Ok((StatusCode::CREATED, Json(saved)))
}

/// `DELETE /sources/aliases/{alias_id}`: recipes already renamed keep their new name.
pub async fn delete_alias(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(alias_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    let result = sqlx::query("DELETE FROM source_aliases WHERE sal_id = $1 AND tenant_id = $2")
        .bind(alias_id)
        .bind(auth.tenant_id.0)
        .execute(&state.pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(ApiError::not_found("Alias not found."));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::{TestDatabase, get, send};

    const APP: &str = "http://recipe-box.localhost";

    #[test]
    fn a_web_address_is_named_like_the_site_and_other_names_are_kept() {
        for (typed, name) in [
            ("SeriousEats.com", "Serious Eats"),
            ("https://www.seriouseats.com/", "Serious Eats"),
            ("Smoking-meat.com", "Smoking-Meat.com"),
            ("Smoking-Meat.com", "Smoking-Meat.com"),
            ("Serious Eats", "Serious Eats"),
            ("J. Kenji Lopez-Alt", "J. Kenji Lopez-Alt"),
        ] {
            assert_eq!(source_name(typed), name, "{typed}");
        }
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (see the README)"]
    async fn an_alias_renames_what_is_there_and_what_comes_later_in_one_household_only() {
        let database = TestDatabase::fresh().await;
        let mine = database.signed_in("mine", true).await;
        let theirs = database.signed_in("theirs", true).await;
        let app = database.app();
        let old = database.recipe(mine.tenant_id, "Ribs", None, &[]).await;
        let other = database.recipe(theirs.tenant_id, "Their ribs", None, &[]).await;
        sqlx::query("UPDATE recipes SET source_originator = 'J. Kenji López-Alt' WHERE id = ANY($1)")
            .bind(vec![old, other])
            .execute(&database.pool)
            .await
            .unwrap();
        let mut transaction = database.pool.begin().await.unwrap();
        let tag = sources::get_or_create_source_tag(&mut transaction, TenantId(mine.tenant_id), "J. Kenji Lopez-Alt").await.unwrap();
        sqlx::query("INSERT INTO recipe_tags (recipe_id, tag_id) VALUES ($1, $2)")
            .bind(old)
            .bind(tag)
            .execute(&mut *transaction)
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        let add = |alias: &'static str, source: &'static str| {
            let (app, token) = (app.clone(), mine.token.clone());
            async move {
                let body = json!({"alias": alias, "source": source});
                send(&app, Method::POST, "/sources/aliases", Some(&token), Some(APP), Some(body)).await
            }
        };

        let (status, saved) = add("j. kenji lopez-alt", "SeriousEats.com").await;
        let (_, later) = send(
            &app,
            Method::POST,
            "/recipes",
            Some(&mine.token),
            Some(APP),
            Some(json!({"title": "Stew", "source_originator": "J. Kenji Lopez-Alt"})),
        )
        .await;

        assert_eq!((status, &saved["source"], &saved["renamed"]), (StatusCode::CREATED, &json!("Serious Eats"), &json!(1)));
        assert_eq!(later["source_originator"], "Serious Eats", "a new recipe takes the real name");
        let names = |id: i32| {
            let pool = database.pool.clone();
            async move {
                let name: String =
                    sqlx::query_scalar("SELECT source_originator FROM recipes WHERE id = $1").bind(id).fetch_one(&pool).await.unwrap();
                name
            }
        };
        assert_eq!((names(old).await.as_str(), names(other).await.as_str()), ("Serious Eats", "J. Kenji López-Alt"));
        let tags: Vec<String> =
            sqlx::query_scalar("SELECT t.name FROM recipe_tags r JOIN tags t ON t.id = r.tag_id WHERE r.recipe_id = $1")
                .bind(old)
                .fetch_all(&database.pool)
                .await
                .unwrap();
        assert_eq!(tags, ["Serious Eats"], "the alias's source tag is merged into the real one");

        // An alias of the alias's target moves the first one along with it.
        add("Serious Eats", "The Food Lab").await;
        let (_, listed) = get(&app, "/sources/aliases", Some(&mine.token)).await;
        let sources: Vec<&Value> = listed.as_array().unwrap().iter().map(|item| &item["source"]).collect();
        assert_eq!(sources, [&json!("The Food Lab"), &json!("The Food Lab")]);
        assert_eq!(add("Same", "same").await.0, StatusCode::UNPROCESSABLE_ENTITY);

        let path = format!("/sources/aliases/{}", saved["id"]);
        assert_eq!(get(&app, "/sources/aliases", Some(&theirs.token)).await.1, json!([]));
        assert_eq!(send(&app, Method::DELETE, &path, Some(&theirs.token), Some(APP), None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(send(&app, Method::DELETE, &path, Some(&mine.token), Some(APP), None).await.0, StatusCode::NO_CONTENT);
        assert_eq!(get(&app, "/sources/aliases", None).await.0, StatusCode::UNAUTHORIZED);
    }
}
