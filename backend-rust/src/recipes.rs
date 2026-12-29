use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, QueryBuilder};

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::auto_tag;
use crate::error::{ApiError, FieldIssue};
use crate::extract::{ValidJson, ValidPath, ValidQuery, present};
use crate::images::storage_unavailable;
use crate::recipe_photos;
use crate::source_aliases;
use crate::storage::StoredImages;
use crate::tags::{TagOut, tags_by_recipe};
use crate::wire::naive_timestamp;

/// `RecipeBase.source_type` default.
const DEFAULT_SOURCE_TYPE: &str = "manual";
/// `list_recipes` defaults: `skip: int = 0, limit: int = 24`.
const DEFAULT_PAGE_LIMIT: i64 = 24;

// ai: claude-sonnet-5-5 | 2026-12-17
/// Every column the recipe responses are built from.
#[derive(sqlx::FromRow)]
pub struct RecipeRow {
    id: i32,
    title: String,
    description: Option<String>,
    ingredients: Option<String>,
    instructions: Option<String>,
    servings: Option<String>,
    prep_time: Option<String>,
    cook_time: Option<String>,
    source_url: Option<String>,
    source_type: String,
    source_originator: Option<String>,
    notes: Option<String>,
    image_key: Option<String>,
    image_url: Option<String>,
    thumbnail_key: Option<String>,
    thumbnail_url: Option<String>,
    image_pending: bool,
    created_at: NaiveDateTime,
    updated_at: NaiveDateTime,
}

pub const RECIPE_COLUMNS: &str = "id, title, description, ingredients, instructions, servings, prep_time, \
    cook_time, source_url, source_type, source_originator, notes, image_key, image_url, thumbnail_key, thumbnail_url, \
    image_pending, created_at, updated_at";

/// `_ServesStoredImages`: a stored image (key present) is always served through the API; the
/// URL column only matters when nothing was stored. The keys themselves stay internal.
fn served_url(prefix: &str, key: Option<&str>, external_url: Option<String>) -> Option<String> {
    match key {
        Some(key) if !key.is_empty() => Some(format!("{prefix}/images/{key}")),
        _ => external_url,
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Same fields, names and order as `RecipeOut` in backend/app/schemas.py.
#[derive(Debug, Serialize)]
pub struct RecipeOut {
    image_url: Option<String>,
    thumbnail_url: Option<String>,
    title: String,
    description: Option<String>,
    ingredients: Option<String>,
    instructions: Option<String>,
    servings: Option<String>,
    prep_time: Option<String>,
    cook_time: Option<String>,
    source_url: Option<String>,
    source_type: String,
    source_originator: Option<String>,
    notes: Option<String>,
    id: i32,
    image_pending: bool,
    tags: Vec<TagOut>,
    #[serde(serialize_with = "naive_timestamp")]
    created_at: NaiveDateTime,
    #[serde(serialize_with = "naive_timestamp")]
    updated_at: NaiveDateTime,
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Same fields, names and order as `RecipeListOut` in backend/app/schemas.py.
#[derive(Debug, Serialize)]
pub struct RecipeListOut {
    image_url: Option<String>,
    thumbnail_url: Option<String>,
    id: i32,
    title: String,
    description: Option<String>,
    image_pending: bool,
    source_url: Option<String>,
    source_type: String,
    source_originator: Option<String>,
    tags: Vec<TagOut>,
    #[serde(serialize_with = "naive_timestamp")]
    created_at: NaiveDateTime,
}

impl RecipeRow {
    fn into_out(self, prefix: &str, tags: Vec<TagOut>) -> RecipeOut {
        RecipeOut {
            image_url: served_url(prefix, self.image_key.as_deref(), self.image_url),
            thumbnail_url: served_url(prefix, self.thumbnail_key.as_deref(), self.thumbnail_url),
            title: self.title,
            description: self.description,
            ingredients: self.ingredients,
            instructions: self.instructions,
            servings: self.servings,
            prep_time: self.prep_time,
            cook_time: self.cook_time,
            source_url: self.source_url,
            source_type: self.source_type,
            source_originator: self.source_originator,
            notes: self.notes,
            id: self.id,
            image_pending: self.image_pending,
            tags,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }

    fn into_list_out(self, prefix: &str, tags: Vec<TagOut>) -> RecipeListOut {
        RecipeListOut {
            image_url: served_url(prefix, self.image_key.as_deref(), self.image_url),
            thumbnail_url: served_url(prefix, self.thumbnail_key.as_deref(), self.thumbnail_url),
            id: self.id,
            title: self.title,
            description: self.description,
            image_pending: self.image_pending,
            source_url: self.source_url,
            source_type: self.source_type,
            source_originator: self.source_originator,
            tags,
            created_at: self.created_at,
        }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Attaches each recipe's tags and image URLs: one extra query however many recipes.
pub async fn list_outs(pool: &PgPool, tenant: TenantId, prefix: &str, rows: Vec<RecipeRow>) -> Result<Vec<RecipeListOut>, sqlx::Error> {
    let ids: Vec<i32> = rows.iter().map(|row| row.id).collect();
    let mut tags = tags_by_recipe(pool, tenant, &ids).await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let recipe_tags = tags.remove(&row.id).unwrap_or_default();
            row.into_list_out(prefix, recipe_tags)
        })
        .collect())
}

/// The fields a create sets; `None` is stored as NULL.
pub struct NewRecipe {
    pub title: String,
    pub description: Option<String>,
    pub ingredients: Option<String>,
    pub instructions: Option<String>,
    pub servings: Option<String>,
    pub prep_time: Option<String>,
    pub cook_time: Option<String>,
    pub source_url: Option<String>,
    pub source_type: String,
    /// Who it came from (a site or a sender), as the dashboard card names it.
    pub source_originator: Option<String>,
    /// The household's own notes on the recipe.
    pub notes: Option<String>,
    /// A stored image (original and thumbnail keys), or an external `image_url` to link when
    /// nothing was stored. The API's create route sets none of them.
    pub image_key: Option<String>,
    pub thumbnail_key: Option<String>,
    pub image_url: Option<String>,
}

/// The fields of a PATCH. Outer `None`: not sent, leave alone. `Some(None)`: sent as null.
#[derive(Default)]
pub struct RecipeChanges {
    pub title: Option<String>,
    pub description: Option<Option<String>>,
    pub ingredients: Option<Option<String>>,
    pub instructions: Option<Option<String>>,
    pub servings: Option<Option<String>>,
    pub prep_time: Option<Option<String>>,
    pub cook_time: Option<Option<String>>,
    pub notes: Option<Option<String>>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub struct RecipeRepository<'a> {
    pool: &'a PgPool,
}

impl<'a> RecipeRepository<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    pub async fn list(&self, tenant: TenantId, skip: i64, limit: i64) -> Result<Vec<RecipeRow>, sqlx::Error> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(RECIPE_COLUMNS).push(" FROM recipes WHERE tenant_id = ").push_bind(tenant.0);
        query.push(" ORDER BY created_at DESC, id DESC OFFSET ").push_bind(skip);
        query.push(" LIMIT ").push_bind(limit);
        query.build_query_as().fetch_all(self.pool).await
    }

    pub async fn get(&self, tenant: TenantId, recipe_id: i32) -> Result<Option<RecipeRow>, sqlx::Error> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query.push(RECIPE_COLUMNS).push(" FROM recipes WHERE id = ").push_bind(recipe_id);
        query.push(" AND tenant_id = ").push_bind(tenant.0);
        query.build_query_as().fetch_optional(self.pool).await
    }

    /// Creates the recipe and links the household's tags among `tag_ids` (ids that aren't
    /// this household's tags are dropped, as the Python route does), as one transaction.
    pub async fn create(&self, tenant: TenantId, new: &NewRecipe, tag_ids: &[i32]) -> Result<i32, sqlx::Error> {
        let mut transaction = self.pool.begin().await?;
        let recipe_id = Self::create_in(&mut transaction, tenant, new, tag_ids).await?;
        transaction.commit().await?;
        Ok(recipe_id)
    }

    /// `create` inside the caller's transaction, for a flow that has other rows to write with
    /// it (capture creates the source tag too). The caller commits.
    pub async fn create_in(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        tenant: TenantId,
        new: &NewRecipe,
        tag_ids: &[i32],
    ) -> Result<i32, sqlx::Error> {
        // ai: claude-sonnet-5-6 | 2026-12-28
        // Every way of adding a recipe comes through here, so aliases are applied here.
        let originator = match new.source_originator.as_deref() {
            Some(name) => Some(source_aliases::canonical(transaction, tenant, name).await?),
            None => None,
        };
        // `created_at`, `updated_at` and `image_pending` have no database defaults.
        let (recipe_id,): (i32,) = sqlx::query_as(
            "INSERT INTO recipes (tenant_id, title, description, ingredients, instructions, servings, \
             prep_time, cook_time, source_url, source_type, source_originator, notes, image_key, thumbnail_key, image_url, \
             image_pending, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, false, \
             now() AT TIME ZONE 'UTC', now() AT TIME ZONE 'UTC') RETURNING id",
        )
        .bind(tenant.0)
        .bind(&new.title)
        .bind(&new.description)
        .bind(&new.ingredients)
        .bind(&new.instructions)
        .bind(&new.servings)
        .bind(&new.prep_time)
        .bind(&new.cook_time)
        .bind(&new.source_url)
        .bind(&new.source_type)
        .bind(&originator)
        .bind(&new.notes)
        .bind(&new.image_key)
        .bind(&new.thumbnail_key)
        .bind(&new.image_url)
        .fetch_one(&mut **transaction)
        .await?;
        // ai: claude-sonnet-5-6 | 2026-12-29
        if let (Some(image_key), Some(thumbnail_key)) = (&new.image_key, &new.thumbnail_key) {
            let stored = StoredImages { image_key: image_key.clone(), thumbnail_key: thumbnail_key.clone() };
            recipe_photos::insert(transaction, tenant, recipe_id, &stored, None, None).await?;
        }
        link_tags(transaction, tenant, recipe_id, tag_ids).await?;
        Ok(recipe_id)
    }

    /// Applies the changes; false if the household has no such recipe. `updated_at` moves
    /// only if a column's value really changed (what SQLAlchemy's `onupdate` did: no net
    /// change, no UPDATE), so re-saving unchanged text or only changing tags leaves it.
    pub async fn update(
        &self,
        tenant: TenantId,
        recipe_id: i32,
        changes: &RecipeChanges,
        tag_ids: Option<&[i32]>,
    ) -> Result<bool, sqlx::Error> {
        let mut transaction = self.pool.begin().await?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM recipes WHERE id = $1 AND tenant_id = $2) ")
            .bind(recipe_id)
            .bind(tenant.0)
            .fetch_one(&mut *transaction)
            .await?;
        if !exists {
            return Ok(false);
        }
        let columns: [(&str, Option<Option<&str>>); 8] = [
            ("title", changes.title.as_deref().map(Some)),
            ("description", changes.description.as_ref().map(|v| v.as_deref())),
            ("ingredients", changes.ingredients.as_ref().map(|v| v.as_deref())),
            ("instructions", changes.instructions.as_ref().map(|v| v.as_deref())),
            ("servings", changes.servings.as_ref().map(|v| v.as_deref())),
            ("prep_time", changes.prep_time.as_ref().map(|v| v.as_deref())),
            ("cook_time", changes.cook_time.as_ref().map(|v| v.as_deref())),
            ("notes", changes.notes.as_ref().map(|v| v.as_deref())),
        ];
        let sent: Vec<(&str, Option<&str>)> = columns.into_iter().filter_map(|(name, value)| value.map(|value| (name, value))).collect();
        if !sent.is_empty() {
            // Column names come from the fixed list above, never from the request.
            let mut update = QueryBuilder::<Postgres>::new("UPDATE recipes SET updated_at = CASE WHEN (");
            update.push(sent.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", "));
            update.push(") IS DISTINCT FROM (");
            let mut separated = update.separated(", ");
            for (_, value) in &sent {
                separated.push_bind(value.map(str::to_owned));
            }
            update.push(") THEN now() AT TIME ZONE 'UTC' ELSE updated_at END");
            for (name, value) in &sent {
                update.push(", ").push(*name).push(" = ").push_bind(value.map(str::to_owned));
            }
            update.push(" WHERE id = ").push_bind(recipe_id);
            update.push(" AND tenant_id = ").push_bind(tenant.0);
            update.build().execute(&mut *transaction).await?;
        }
        if let Some(tag_ids) = tag_ids {
            sqlx::query("DELETE FROM recipe_tags WHERE recipe_id = $1").bind(recipe_id).execute(&mut *transaction).await?;
            link_tags(&mut transaction, tenant, recipe_id, tag_ids).await?;
        }
        transaction.commit().await?;
        Ok(true)
    }

    pub async fn exists(&self, tenant: TenantId, recipe_id: i32) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM recipes WHERE id = $1 AND tenant_id = $2)")
            .bind(recipe_id)
            .bind(tenant.0)
            .fetch_one(self.pool)
            .await
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    /// Every storage key of the recipe's pictures; `None` if the household has no such recipe.
    pub async fn image_keys(&self, tenant: TenantId, recipe_id: i32) -> Result<Option<Vec<String>>, sqlx::Error> {
        if !self.exists(tenant, recipe_id).await? {
            return Ok(None);
        }
        sqlx::query_scalar(
            "SELECT k FROM (SELECT image_key, thumbnail_key FROM recipes WHERE id = $1 AND tenant_id = $2 \
             UNION SELECT pho_image_key, pho_thumbnail_key FROM recipe_photos WHERE pho_recipe_id = $1 AND tenant_id = $2) \
             AS pictures, unnest(ARRAY[image_key, thumbnail_key]) AS k WHERE k IS NOT NULL",
        )
        .bind(recipe_id)
        .bind(tenant.0)
        .fetch_all(self.pool)
        .await
        .map(Some)
    }

    /// The recipe's title; `None` if the household has no such recipe.
    pub async fn title(&self, tenant: TenantId, recipe_id: i32) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar("SELECT title FROM recipes WHERE id = $1 AND tenant_id = $2")
            .bind(recipe_id)
            .bind(tenant.0)
            .fetch_optional(self.pool)
            .await
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    /// Adds `stored` to the recipe's photos and makes it the main one: marks which candidate
    /// was picked, clears the "pick an image" flag, and records the choice as the sender's
    /// preference, in one transaction. False if the household has no such recipe.
    pub async fn select_image(
        &self,
        tenant: TenantId,
        recipe_id: i32,
        picked_url: &str,
        stored: &StoredImages,
    ) -> Result<bool, sqlx::Error> {
        let mut transaction = self.pool.begin().await?;
        if !recipe_photos::insert(&mut transaction, tenant, recipe_id, stored, Some(picked_url), None).await? {
            return Ok(false);
        }

        // The URL columns are cleared: a stored image is served through the API from its key.
        sqlx::query(
            "UPDATE recipes SET image_key = $3, image_url = NULL, thumbnail_key = $4, thumbnail_url = NULL, \
             image_pending = false, updated_at = now() AT TIME ZONE 'UTC' WHERE id = $1 AND tenant_id = $2",
        )
        .bind(recipe_id)
        .bind(tenant.0)
        .bind(&stored.image_key)
        .bind(&stored.thumbnail_key)
        .execute(&mut *transaction)
        .await?;

        sqlx::query("UPDATE recipe_image_candidates SET selected = (image_url = $3) WHERE recipe_id = $1 AND tenant_id = $2")
            .bind(recipe_id)
            .bind(tenant.0)
            .bind(picked_url)
            .execute(&mut *transaction)
            .await?;

        // The candidate that was picked, if the URL is one of them (it may be any URL). If
        // two share a URL the later one wins, as in Python's loop.
        let picked: Option<(i32, Option<String>)> = sqlx::query_as(
            "SELECT rank, sender_domain FROM recipe_image_candidates \
             WHERE recipe_id = $1 AND tenant_id = $2 AND image_url = $3 ORDER BY rank DESC, id DESC LIMIT 1",
        )
        .bind(recipe_id)
        .bind(tenant.0)
        .bind(picked_url)
        .fetch_optional(&mut *transaction)
        .await?;
        if let Some((rank, Some(sender_domain))) = picked
            && !sender_domain.is_empty()
        {
            // One atomic upsert: two quick picks for a new sender must not both insert.
            sqlx::query(
                "INSERT INTO email_image_preferences \
                 (tenant_id, sender_domain, url_domain, preferred_rank, selection_count, last_used_at) \
                 VALUES ($1, $2, $3, $4, 1, now() AT TIME ZONE 'UTC') \
                 ON CONFLICT (tenant_id, sender_domain) DO UPDATE SET url_domain = EXCLUDED.url_domain, \
                 preferred_rank = EXCLUDED.preferred_rank, \
                 selection_count = email_image_preferences.selection_count + 1, \
                 last_used_at = EXCLUDED.last_used_at",
            )
            .bind(tenant.0)
            .bind(&sender_domain)
            .bind(url_domain(picked_url))
            .bind(rank)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(true)
    }

    /// Whether one of the household's recipes uses this storage key (as image or thumbnail).
    pub async fn references_image(&self, tenant: TenantId, key: &str) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM recipes WHERE tenant_id = $1 AND (image_key = $2 OR thumbnail_key = $2)) \
             OR EXISTS (SELECT 1 FROM recipe_photos WHERE tenant_id = $1 AND (pho_image_key = $2 OR pho_thumbnail_key = $2))",
        )
        .bind(tenant.0)
        .bind(key)
        .fetch_one(self.pool)
        .await
    }

    /// Clears the "pick an image" flag. `updated_at` moves only if the flag was set, as
    /// SQLAlchemy's `onupdate` did (no net change, no UPDATE). False if there is no such recipe.
    pub async fn clear_image_pending(&self, tenant: TenantId, recipe_id: i32) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE recipes SET updated_at = CASE WHEN image_pending THEN now() AT TIME ZONE 'UTC' \
             ELSE updated_at END, image_pending = false WHERE id = $1 AND tenant_id = $2",
        )
        .bind(recipe_id)
        .bind(tenant.0)
        .execute(self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    /// Marks the recipe as waiting for the user to pick one of its image candidates, inside the
    /// caller's transaction (the email scan sets it in the same commit as the candidates).
    pub async fn mark_image_pending(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        tenant: TenantId,
        recipe_id: i32,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE recipes SET image_pending = true WHERE id = $1 AND tenant_id = $2")
            .bind(recipe_id)
            .bind(tenant.0)
            .execute(&mut **transaction)
            .await?;
        Ok(())
    }

    /// Deletes the recipe row; its tag links and image candidates go with it. False if the
    /// household has no such recipe.
    pub async fn delete(&self, tenant: TenantId, recipe_id: i32) -> Result<bool, sqlx::Error> {
        let result =
            sqlx::query("DELETE FROM recipes WHERE id = $1 AND tenant_id = $2").bind(recipe_id).bind(tenant.0).execute(self.pool).await?;
        Ok(result.rows_affected() > 0)
    }
}

async fn link_tags(
    transaction: &mut sqlx::Transaction<'_, Postgres>,
    tenant: TenantId,
    recipe_id: i32,
    tag_ids: &[i32],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO recipe_tags (recipe_id, tag_id) \
         SELECT $1, id FROM tags WHERE id = ANY($2) AND tenant_id = $3",
    )
    .bind(recipe_id)
    .bind(tag_ids)
    .bind(tenant.0)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Python's `urlparse(url).netloc.lower()` for the image's host, without any credentials the
/// URL carried. Empty when the URL has no host.
pub(crate) fn url_domain(picked_url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(picked_url) else {
        return String::new();
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

fn recipe_not_found() -> ApiError {
    ApiError::not_found("Recipe not found")
}

pub async fn recipe_out(state: &AppState, tenant: TenantId, recipe_id: i32) -> Result<RecipeOut, ApiError> {
    let row = RecipeRepository::new(&state.pool).get(tenant, recipe_id).await?.ok_or_else(recipe_not_found)?;
    let tags = tags_by_recipe(&state.pool, tenant, &[recipe_id]).await?.remove(&recipe_id).unwrap_or_default();
    Ok(row.into_out(&state.config.api_public_prefix, tags))
}

#[derive(Deserialize)]
pub struct ListQuery {
    skip: Option<i64>,
    limit: Option<i64>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn list_recipes(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidQuery(query): ValidQuery<ListQuery>,
) -> Result<Json<Vec<RecipeListOut>>, ApiError> {
    let skip = query.skip.unwrap_or(0);
    let limit = query.limit.unwrap_or(DEFAULT_PAGE_LIMIT);
    // Python passes these straight to SQL, where a negative one is a 500; say what's wrong.
    for (name, value) in [("skip", skip), ("limit", limit)] {
        if value < 0 {
            return Err(ApiError::Validation(vec![FieldIssue::new("query", format!("{name} must not be negative"))]));
        }
    }
    let rows = RecipeRepository::new(&state.pool).list(auth.tenant_id, skip, limit).await?;
    let recipes = list_outs(&state.pool, auth.tenant_id, &state.config.api_public_prefix, rows).await?;
    Ok(Json(recipes))
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn get_recipe(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(recipe_id): ValidPath<i32>,
) -> Result<Json<RecipeOut>, ApiError> {
    Ok(Json(recipe_out(&state, auth.tenant_id, recipe_id).await?))
}

#[derive(Deserialize)]
pub struct RecipeCreate {
    title: String,
    description: Option<String>,
    ingredients: Option<String>,
    instructions: Option<String>,
    servings: Option<String>,
    prep_time: Option<String>,
    cook_time: Option<String>,
    source_url: Option<String>,
    #[serde(default = "default_source_type")]
    source_type: String,
    source_originator: Option<String>,
    notes: Option<String>,
    #[serde(default)]
    tag_ids: Vec<i32>,
}

fn default_source_type() -> String {
    DEFAULT_SOURCE_TYPE.to_owned()
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn create_recipe(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<RecipeCreate>,
) -> Result<(StatusCode, Json<RecipeOut>), ApiError> {
    let new = NewRecipe {
        title: payload.title,
        description: payload.description,
        ingredients: payload.ingredients,
        instructions: payload.instructions,
        servings: payload.servings,
        prep_time: payload.prep_time,
        cook_time: payload.cook_time,
        source_url: payload.source_url,
        source_type: payload.source_type,
        source_originator: payload.source_originator,
        notes: payload.notes,
        image_key: None,
        thumbnail_key: None,
        image_url: None,
    };
    let recipe_id = RecipeRepository::new(&state.pool).create(auth.tenant_id, &new, &payload.tag_ids).await?;
    auto_tag::spawn(&state, auth.tenant_id, vec![recipe_id]);
    Ok((StatusCode::CREATED, Json(recipe_out(&state, auth.tenant_id, recipe_id).await?)))
}

/// A field that is absent is left alone; one sent as null is cleared (`exclude_unset`).
#[derive(Deserialize)]
pub struct RecipeUpdate {
    #[serde(default, deserialize_with = "present")]
    title: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    description: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    ingredients: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    instructions: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    servings: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    prep_time: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    cook_time: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    notes: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    tag_ids: Option<Option<Vec<i32>>>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn update_recipe(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(recipe_id): ValidPath<i32>,
    ValidJson(payload): ValidJson<RecipeUpdate>,
) -> Result<Json<RecipeOut>, ApiError> {
    // `title` and `tag_ids` can't be null; Python would store the null and fail in the
    // database (a 500) or crash on it, so refuse it up front.
    let title = match payload.title {
        Some(None) => return Err(ApiError::invalid_field("title", "Input should be a valid string")),
        Some(Some(title)) => Some(title),
        None => None,
    };
    let tag_ids = match payload.tag_ids {
        Some(None) => return Err(ApiError::invalid_field("tag_ids", "Input should be a valid list")),
        Some(Some(ids)) => Some(ids),
        None => None,
    };
    let changes = RecipeChanges {
        title,
        description: payload.description,
        ingredients: payload.ingredients,
        instructions: payload.instructions,
        servings: payload.servings,
        prep_time: payload.prep_time,
        cook_time: payload.cook_time,
        notes: payload.notes,
    };
    if !RecipeRepository::new(&state.pool).update(auth.tenant_id, recipe_id, &changes, tag_ids.as_deref()).await? {
        return Err(recipe_not_found());
    }
    Ok(Json(recipe_out(&state, auth.tenant_id, recipe_id).await?))
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Deletes the recipe and its stored images. The images go first, as in Python: if storage
/// is down the recipe stays and the delete can be retried, instead of leaving objects
/// nobody references (and nobody can find to clean up).
pub async fn delete_recipe(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(recipe_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    let recipes = RecipeRepository::new(&state.pool);
    let stored = recipes.image_keys(auth.tenant_id, recipe_id).await?.ok_or_else(recipe_not_found)?;
    let keys: Vec<&str> = stored.iter().map(String::as_str).collect();
    if let Err(error) = state.storage.delete(&keys).await {
        tracing::error!("recipe {recipe_id} not deleted: could not remove its images {keys:?}: {error}");
        return Err(storage_unavailable());
    }
    if recipes.delete(auth.tenant_id, recipe_id).await? { Ok(StatusCode::NO_CONTENT) } else { Err(recipe_not_found()) }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use serde_json::{Value, json};

    use crate::test_support::{TestDatabase, get, send};

    fn names(tags: &Value) -> Vec<Value> {
        tags.as_array().unwrap().iter().map(|tag| tag["name"].clone()).collect()
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn creates_a_recipe_with_only_the_households_tags_and_reads_it_back() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let cuisine = database.category(me.tenant_id, "Cuisine", "cuisine").await;
        let italian = database.tag(me.tenant_id, Some(cuisine), "Italian", "italian").await;
        let foreign = database.tag(other.tenant_id, None, "Foreign", "foreign").await;
        let app = database.app();
        let token = Some(me.token.as_str());

        let (status, created) = send(
            &app,
            Method::POST,
            "/recipes",
            token,
            None,
            Some(json!({"title": "Lasagne", "ingredients": "pasta", "tag_ids": [italian, foreign, 999999, italian]})),
        )
        .await;

        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created["title"], "Lasagne");
        assert_eq!(created["source_type"], "manual", "default");
        assert_eq!(created["source_originator"], json!(null), "default");
        assert_eq!(created["image_pending"], false);
        assert_eq!((&created["image_url"], &created["description"]), (&json!(null), &json!(null)));
        assert_eq!(names(&created["tags"]), [json!("Italian")], "another household's tag is dropped");
        assert_eq!(created["tags"][0]["category"]["name"], "Cuisine");
        assert!(!created["created_at"].as_str().unwrap().ends_with('Z'));
        assert_eq!(created["created_at"], created["updated_at"]);

        let id = created["id"].as_i64().unwrap();
        let (status, fetched) = get(&app, &format!("/recipes/{id}"), token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched, created);

        let (status, body) = send(&app, Method::POST, "/recipes", token, None, Some(json!({"description": "x"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "title is required: {body}");
        let (status, _) = send(&app, Method::POST, "/recipes", token, None, Some(json!({"title": null}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn lists_newest_first_pages_and_serves_stored_images_through_the_api() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let tag = database.tag(me.tenant_id, None, "Quick", "quick").await;
        let first = database.recipe(me.tenant_id, "First", None, &[]).await;
        let second = database.recipe(me.tenant_id, "Second", None, &[tag]).await;
        let third = database.recipe(me.tenant_id, "Third", None, &[]).await;
        database.recipe(other.tenant_id, "Theirs", None, &[]).await;
        sqlx::query("UPDATE recipes SET image_key = 'k/img.jpg', thumbnail_key = 'k/thumb.jpg', image_url = 'http://old/x' WHERE id = $1")
            .bind(second)
            .execute(&database.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE recipes SET image_url = 'https://example.com/pic.jpg' WHERE id = $1")
            .bind(first)
            .execute(&database.pool)
            .await
            .unwrap();
        let app = database.app();
        let token = Some(me.token.as_str());

        let (status, all) = get(&app, "/recipes", token).await;
        assert_eq!(status, StatusCode::OK);
        let ids: Vec<_> = all.as_array().unwrap().iter().map(|r| r["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, [third as i64, second as i64, first as i64]);
        let by_title = |title: &str| all.as_array().unwrap().iter().find(|r| r["title"] == title).unwrap().clone();
        assert_eq!(by_title("Second")["image_url"], "/api/images/k/img.jpg", "a stored image wins over the url column");
        assert_eq!(by_title("Second")["thumbnail_url"], "/api/images/k/thumb.jpg");
        assert_eq!(by_title("First")["image_url"], "https://example.com/pic.jpg", "an external url is kept");
        assert!(by_title("Second").get("image_key").is_none(), "storage keys stay internal");
        assert!(by_title("Second").get("ingredients").is_none(), "list rows are the short form");
        assert_eq!(names(&by_title("Second")["tags"]), [json!("Quick")]);

        let (_, page) = get(&app, "/recipes?skip=1&limit=1", token).await;
        assert_eq!(page.as_array().unwrap().len(), 1);
        assert_eq!(page[0]["id"], second);
        let (status, _) = get(&app, "/recipes?limit=-1", token).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn patch_changes_only_what_is_sent_replaces_tags_and_bumps_updated_at_only_on_a_real_change() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let one = database.tag(me.tenant_id, None, "One", "one").await;
        let two = database.tag(me.tenant_id, None, "Two", "two").await;
        let id = database.recipe(me.tenant_id, "Soup", Some("water"), &[one]).await;
        sqlx::query("UPDATE recipes SET description = 'warm', updated_at = updated_at - interval '1 day' WHERE id = $1")
            .bind(id)
            .execute(&database.pool)
            .await
            .unwrap();
        let app = database.app();
        let token = Some(me.token.as_str());
        let path = format!("/recipes/{id}");
        let patch = |body: Value| {
            let app = app.clone();
            let path = path.clone();
            let token = token.map(str::to_owned);
            async move { send(&app, Method::PATCH, &path, token.as_deref(), None, Some(body)).await }
        };
        let (_, before) = get(&app, &path, token).await;

        // Re-saving the same text, or only changing tags, leaves updated_at alone.
        let (status, same) = patch(json!({"title": "Soup", "description": "warm"})).await;
        assert_eq!((status, &same["updated_at"]), (StatusCode::OK, &before["updated_at"]));
        let (_, tagged) = patch(json!({"tag_ids": [two, 999999]})).await;
        assert_eq!(names(&tagged["tags"]), [json!("Two")], "tags are replaced; unknown ids dropped");
        assert_eq!(tagged["updated_at"], before["updated_at"]);

        // A real change moves it; absent fields stay, null clears.
        let (_, changed) = patch(json!({"ingredients": null, "servings": "4"})).await;
        assert_eq!((&changed["ingredients"], &changed["servings"]), (&json!(null), &json!("4")));
        assert_eq!((&changed["title"], &changed["description"]), (&json!("Soup"), &json!("warm")));
        assert_ne!(changed["updated_at"], before["updated_at"]);
        assert_eq!(changed["created_at"], before["created_at"]);
        assert_eq!(names(&changed["tags"]), [json!("Two")], "tags untouched when tag_ids is absent");

        let (_, cleared) = patch(json!({"tag_ids": []})).await;
        assert_eq!(cleared["tags"], json!([]));

        for bad in [json!({"title": null}), json!({"tag_ids": null}), json!({"title": 5})] {
            let (status, _) = patch(bad.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        }
        let (status, missing) = send(&app, Method::PATCH, "/recipes/999999", token, None, Some(json!({}))).await;
        assert_eq!((status, missing), (StatusCode::NOT_FOUND, json!({"detail": "Recipe not found"})));
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn a_household_keeps_its_own_notes_on_a_recipe_and_they_do_not_reach_the_list_or_another_household() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let app = database.app();
        let token = Some(me.token.as_str());

        let (status, created) =
            send(&app, Method::POST, "/recipes", token, None, Some(json!({"title": "Stew", "notes": "Grandma's recipe"}))).await;
        assert_eq!((status, &created["notes"]), (StatusCode::CREATED, &json!("Grandma's recipe")));
        let id = created["id"].as_i64().unwrap();
        let path = format!("/recipes/{id}");
        let (_, fresh) = send(&app, Method::POST, "/recipes", token, None, Some(json!({"title": "Plain"}))).await;
        assert_eq!(fresh["notes"], json!(null), "no notes until one is written");

        let (status, edited) =
            send(&app, Method::PATCH, &path, token, None, Some(json!({"notes": "Use less vinegar.\nAdd a pinch of MSG."}))).await;
        assert_eq!((status, &edited["notes"]), (StatusCode::OK, &json!("Use less vinegar.\nAdd a pinch of MSG.")), "lines are kept");
        let (_, untouched) = send(&app, Method::PATCH, &path, token, None, Some(json!({"servings": "4"}))).await;
        assert_eq!(untouched["notes"], edited["notes"], "a patch that leaves notes out leaves them alone");
        let (_, read) = get(&app, &path, token).await;
        assert_eq!(read["notes"], edited["notes"], "and they are read back");

        let (_, list) = get(&app, "/recipes", token).await;
        let listed = list.as_array().unwrap().iter().find(|recipe| recipe["id"] == id).unwrap();
        assert!(listed.get("notes").is_none(), "the dashboard list does not carry them");
        let (status, _) = send(&app, Method::PATCH, &path, Some(other.token.as_str()), None, Some(json!({"notes": "Not yours"}))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "another household cannot write them");

        let (_, cleared) = send(&app, Method::PATCH, &path, token, None, Some(json!({"notes": null}))).await;
        assert_eq!(cleared["notes"], json!(null), "null clears them");
        let (status, _) = send(&app, Method::PATCH, &path, token, None, Some(json!({"notes": 5}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "a number is not a note");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn another_households_recipe_cannot_be_read_changed_or_deleted() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let theirs = database.recipe(other.tenant_id, "Secret", None, &[]).await;
        let app = database.app();
        let token = Some(me.token.as_str());
        let missing = json!({"detail": "Recipe not found"});

        for (method, body) in [(Method::GET, None), (Method::PATCH, Some(json!({"title": "Mine"}))), (Method::DELETE, None)] {
            let (status, found) = send(&app, method.clone(), &format!("/recipes/{theirs}"), token, None, body).await;
            assert_eq!((status, found), (StatusCode::NOT_FOUND, missing.clone()), "{method}");
        }
        let (_, still) = get(&app, &format!("/recipes/{theirs}"), Some(other.token.as_str())).await;
        assert_eq!(still["title"], "Secret");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn deleting_removes_the_recipe_and_its_tag_links_but_not_the_tag() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let tag = database.tag(me.tenant_id, None, "Keep", "keep").await;
        let id = database.recipe(me.tenant_id, "Gone", None, &[tag]).await;
        let app = database.app();
        let token = Some(me.token.as_str());

        let (status, _) = send(&app, Method::DELETE, &format!("/recipes/{id}"), token, None, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = get(&app, &format!("/recipes/{id}"), token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, tags) = get(&app, "/tags", token).await;
        assert_eq!(tags.as_array().unwrap().len(), 1);
        let links: i64 = sqlx::query_scalar("SELECT count(*) FROM recipe_tags").fetch_one(&database.pool).await.unwrap();
        assert_eq!(links, 0);
        let (status, _) = send(&app, Method::DELETE, &format!("/recipes/{id}"), token, None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn every_recipe_route_needs_a_session() {
        let database = TestDatabase::fresh().await;
        let app = database.app();

        for (method, path) in [
            (Method::GET, "/recipes"),
            (Method::GET, "/recipes/1"),
            (Method::POST, "/recipes"),
            (Method::PATCH, "/recipes/1"),
            (Method::DELETE, "/recipes/1"),
            (Method::GET, "/search"),
        ] {
            let (status, _) = send(&app, method.clone(), path, None, None, Some(json!({"title": "x"}))).await;

            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        }
    }
}
