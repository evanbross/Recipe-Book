use std::collections::HashMap;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::error::{ApiError, FieldIssue, is_unique_violation};
use crate::extract::{ValidJson, ValidPath, ValidQuery, present};
use crate::slug::slugify;
use crate::tagger::{self, TagSuggestResponse};

/// Matches `TagName` in backend/app/schemas.py and the `String(100)` columns.
const NAME_MAX_CHARS: usize = 100;

// ai: claude-sonnet-5-5 | 2026-12-17
/// Same fields, names and order as `TagCategoryOut` in backend/app/schemas.py.
#[derive(Debug, Serialize)]
pub struct TagCategoryOut {
    id: i32,
    name: String,
    slug: String,
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Same fields, names and order as `TagOut` in backend/app/schemas.py.
#[derive(Debug, Serialize)]
pub struct TagOut {
    id: i32,
    name: String,
    slug: String,
    category_id: Option<i32>,
    category: Option<TagCategoryOut>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// A tag joined with its category's columns (aliased so the two `id`s stay apart).
#[derive(sqlx::FromRow)]
struct TagRow {
    id: i32,
    name: String,
    slug: String,
    category_id: Option<i32>,
    category_name: Option<String>,
    category_slug: Option<String>,
}

impl TagOut {
    pub fn id(&self) -> i32 {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The name of the tag's category, if it has one.
    pub fn category_name(&self) -> Option<&str> {
        self.category.as_ref().map(|category| category.name.as_str())
    }

    #[cfg(test)]
    pub fn for_prompt_tests(id: i32, name: &str, category: Option<&str>) -> Self {
        let category = category.map(|name| TagCategoryOut { id: 0, name: name.to_owned(), slug: String::new() });
        Self { id, name: name.to_owned(), slug: String::new(), category_id: category.as_ref().map(|c| c.id), category }
    }
}

impl From<TagRow> for TagOut {
    fn from(row: TagRow) -> Self {
        // A tag's category_id is a foreign key, so the joined name and slug are present
        // exactly when category_id is.
        let category = match (row.category_id, row.category_name, row.category_slug) {
            (Some(id), Some(name), Some(slug)) => Some(TagCategoryOut { id, name, slug }),
            _ => None,
        };
        Self { id: row.id, name: row.name, slug: row.slug, category_id: row.category_id, category }
    }
}

// Macros, not consts: `concat!` builds a `&'static str`, which sqlx accepts without the
// "dynamic SQL" audit a `format!` string would need. Nothing here is ever user input.
macro_rules! tag_columns {
    () => {
        "t.id, t.name, t.slug, t.category_id, c.name AS category_name, c.slug AS category_slug"
    };
}

macro_rules! tag_join {
    () => {
        " FROM tags t LEFT JOIN tag_categories c ON c.id = t.category_id AND c.tenant_id = t.tenant_id"
    };
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub struct TagCategoryRepository<'a> {
    pool: &'a PgPool,
}

impl<'a> TagCategoryRepository<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    /// The household's categories, by name. `ORDER BY name` runs in the database exactly as
    /// the Python backend's does, so both order by the same collation.
    pub async fn list(&self, tenant: TenantId) -> Result<Vec<TagCategoryOut>, sqlx::Error> {
        let rows: Vec<(i32, String, String)> = sqlx::query_as(
            "SELECT id, name, slug FROM tag_categories WHERE tenant_id = $1 ORDER BY name",
        )
        .bind(tenant.0)
        .fetch_all(self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id, name, slug)| TagCategoryOut { id, name, slug }).collect())
    }

    /// Fails with a unique violation if the household has a category with this name or slug.
    pub async fn create(&self, tenant: TenantId, name: &str, slug: &str) -> Result<TagCategoryOut, sqlx::Error> {
        let (id,): (i32,) = sqlx::query_as(
            "INSERT INTO tag_categories (tenant_id, name, slug) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(tenant.0)
        .bind(name)
        .bind(slug)
        .fetch_one(self.pool)
        .await?;
        Ok(TagCategoryOut { id, name: name.to_owned(), slug: slug.to_owned() })
    }

    // ai: claude-sonnet-5-5 | 2026-12-20
    /// The renamed category, or `None` if the household has no such category. Fails with a
    /// unique violation if another category already has this name or slug.
    pub async fn rename(
        &self,
        tenant: TenantId,
        category_id: i32,
        name: &str,
        slug: &str,
    ) -> Result<Option<TagCategoryOut>, sqlx::Error> {
        let row: Option<(i32, String, String)> = sqlx::query_as(
            "UPDATE tag_categories SET name = $3, slug = $4 WHERE id = $1 AND tenant_id = $2 RETURNING id, name, slug",
        )
        .bind(category_id)
        .bind(tenant.0)
        .bind(name)
        .bind(slug)
        .fetch_optional(self.pool)
        .await?;
        Ok(row.map(|(id, name, slug)| TagCategoryOut { id, name, slug }))
    }

    pub async fn exists(&self, tenant: TenantId, category_id: i32) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tag_categories WHERE id = $1 AND tenant_id = $2)")
            .bind(category_id)
            .bind(tenant.0)
            .fetch_one(self.pool)
            .await
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub struct TagRepository<'a> {
    pool: &'a PgPool,
}

impl<'a> TagRepository<'a> {
    pub fn new(pool: &'a PgPool) -> Self {
        Self { pool }
    }

    /// The household's tags by name, optionally only one category's.
    pub async fn list(&self, tenant: TenantId, category_id: Option<i32>) -> Result<Vec<TagOut>, sqlx::Error> {
        let rows: Vec<TagRow> = sqlx::query_as(concat!(
            "SELECT ", tag_columns!(), tag_join!(),
            " WHERE t.tenant_id = $1 AND ($2::int IS NULL OR t.category_id = $2) ORDER BY t.name"
        ))
        .bind(tenant.0)
        .bind(category_id)
        .fetch_all(self.pool)
        .await?;
        Ok(rows.into_iter().map(TagOut::from).collect())
    }

    /// Fails with a unique violation if the category (or no category) already has this slug.
    pub async fn create(
        &self,
        tenant: TenantId,
        name: &str,
        slug: &str,
        category_id: Option<i32>,
    ) -> Result<TagOut, sqlx::Error> {
        let (id,): (i32,) = sqlx::query_as(
            "INSERT INTO tags (tenant_id, name, slug, category_id) VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(tenant.0)
        .bind(name)
        .bind(slug)
        .bind(category_id)
        .fetch_one(self.pool)
        .await?;
        let row: TagRow = sqlx::query_as(concat!(
            "SELECT ", tag_columns!(), tag_join!(), " WHERE t.id = $1 AND t.tenant_id = $2"
        ))
        .bind(id)
        .bind(tenant.0)
        .fetch_one(self.pool)
        .await?;
        Ok(row.into())
    }

    // ai: claude-sonnet-5-5 | 2026-12-20
    /// Changes a tag's name (with its slug) and/or category; `None` leaves a field alone and
    /// `Some(None)` for the category takes the tag out of its category. The updated tag, or
    /// `None` if the household has no such tag. Fails with a unique violation if the tag would
    /// collide with another in the category it ends up in.
    pub async fn update(
        &self,
        tenant: TenantId,
        tag_id: i32,
        name_and_slug: Option<(&str, &str)>,
        category_id: Option<Option<i32>>,
    ) -> Result<Option<TagOut>, sqlx::Error> {
        let (name, slug) = name_and_slug.unzip();
        let result = sqlx::query(
            "UPDATE tags SET name = COALESCE($3, name), slug = COALESCE($4, slug), \
             category_id = CASE WHEN $5 THEN $6 ELSE category_id END \
             WHERE id = $1 AND tenant_id = $2",
        )
        .bind(tag_id)
        .bind(tenant.0)
        .bind(name)
        .bind(slug)
        .bind(category_id.is_some())
        .bind(category_id.flatten())
        .execute(self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        let row: TagRow = sqlx::query_as(concat!(
            "SELECT ", tag_columns!(), tag_join!(), " WHERE t.id = $1 AND t.tenant_id = $2"
        ))
        .bind(tag_id)
        .bind(tenant.0)
        .fetch_one(self.pool)
        .await?;
        Ok(Some(row.into()))
    }

    /// False if the household has no such tag. Its links to recipes go with it (the foreign
    /// key cascades).
    pub async fn delete(&self, tenant: TenantId, tag_id: i32) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("DELETE FROM tags WHERE id = $1 AND tenant_id = $2")
            .bind(tag_id)
            .bind(tenant.0)
            .execute(self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
#[derive(sqlx::FromRow)]
struct RecipeTagRow {
    recipe_id: i32,
    #[sqlx(flatten)]
    tag: TagRow,
}

/// Each of these recipes' tags (with category), keyed by recipe id. Recipes with no tags have
/// no entry. Tags that don't belong to the household are never returned.
pub async fn tags_by_recipe(
    pool: &PgPool,
    tenant: TenantId,
    recipe_ids: &[i32],
) -> Result<HashMap<i32, Vec<TagOut>>, sqlx::Error> {
    let rows: Vec<RecipeTagRow> = sqlx::query_as(concat!(
        "SELECT rt.recipe_id, ", tag_columns!(),
        " FROM recipe_tags rt JOIN tags t ON t.id = rt.tag_id",
        " LEFT JOIN tag_categories c ON c.id = t.category_id AND c.tenant_id = t.tenant_id",
        " WHERE rt.recipe_id = ANY($1) AND t.tenant_id = $2 ORDER BY rt.recipe_id, t.id"
    ))
    .bind(recipe_ids)
    .bind(tenant.0)
    .fetch_all(pool)
    .await?;
    let mut by_recipe: HashMap<i32, Vec<TagOut>> = HashMap::new();
    for row in rows {
        by_recipe.entry(row.recipe_id).or_default().push(row.tag.into());
    }
    Ok(by_recipe)
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// A create payload's name, as `TagName` validates it (stripped, 1-100 characters), and the
/// slug derived from it. The client never sends a slug.
fn name_and_slug(raw: &str) -> Result<(String, String), ApiError> {
    let name = raw.trim();
    let length = name.chars().count();
    if length == 0 {
        return Err(ApiError::Validation(vec![FieldIssue::body_field(
            "name",
            "String should have at least 1 character",
        )]));
    }
    if length > NAME_MAX_CHARS {
        return Err(ApiError::Validation(vec![FieldIssue::body_field(
            "name",
            "String should have at most 100 characters",
        )]));
    }
    let slug = slugify(name);
    if slug.is_empty() {
        return Err(ApiError::Detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Name must contain at least one letter or digit (A-Z, 0-9)".to_owned(),
        ));
    }
    Ok((name.to_owned(), slug))
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// `GET /tags/categories` (reached as `/api/tags/categories` through Caddy).
pub async fn list_categories(
    State(state): State<AppState>,
    auth: AuthContext,
) -> Result<Json<Vec<TagCategoryOut>>, ApiError> {
    Ok(Json(TagCategoryRepository::new(&state.pool).list(auth.tenant_id).await?))
}

#[derive(Deserialize)]
pub struct TagCategoryCreate {
    name: String,
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn create_category(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<TagCategoryCreate>,
) -> Result<(StatusCode, Json<TagCategoryOut>), ApiError> {
    let (name, slug) = name_and_slug(&payload.name)?;
    match TagCategoryRepository::new(&state.pool).create(auth.tenant_id, &name, &slug).await {
        Ok(category) => Ok((StatusCode::CREATED, Json(category))),
        // tag_categories is unique on (household, name) and (household, slug).
        Err(error) if is_unique_violation(&error) => {
            Err(ApiError::conflict("A category with this name already exists"))
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Deserialize)]
pub struct TagCategoryUpdate {
    name: String,
}

// ai: claude-sonnet-5-5 | 2026-12-20
/// `PATCH /tags/categories/{id}`: rename a category. Its tags keep it.
pub async fn update_category(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(category_id): ValidPath<i32>,
    ValidJson(payload): ValidJson<TagCategoryUpdate>,
) -> Result<Json<TagCategoryOut>, ApiError> {
    let (name, slug) = name_and_slug(&payload.name)?;
    match TagCategoryRepository::new(&state.pool).rename(auth.tenant_id, category_id, &name, &slug).await {
        Ok(Some(category)) => Ok(Json(category)),
        Ok(None) => Err(ApiError::not_found("Category not found")),
        Err(error) if is_unique_violation(&error) => {
            Err(ApiError::conflict("A category with this name already exists"))
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Deserialize)]
pub struct ListTagsQuery {
    category_id: Option<i32>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn list_tags(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidQuery(query): ValidQuery<ListTagsQuery>,
) -> Result<Json<Vec<TagOut>>, ApiError> {
    // `if category_id:` in the Python route: 0 means "no filter", like a missing parameter.
    let category_id = query.category_id.filter(|id| *id != 0);
    Ok(Json(TagRepository::new(&state.pool).list(auth.tenant_id, category_id).await?))
}

#[derive(Deserialize)]
pub struct TagCreate {
    name: String,
    category_id: Option<i32>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn create_tag(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<TagCreate>,
) -> Result<(StatusCode, Json<TagOut>), ApiError> {
    let (name, slug) = name_and_slug(&payload.name)?;
    if let Some(category_id) = payload.category_id
        && !TagCategoryRepository::new(&state.pool).exists(auth.tenant_id, category_id).await?
    {
        return Err(ApiError::not_found("Category not found"));
    }
    match TagRepository::new(&state.pool).create(auth.tenant_id, &name, &slug, payload.category_id).await {
        Ok(tag) => Ok((StatusCode::CREATED, Json(tag))),
        // The category was checked above, so this is the (household, category, slug) unique
        // constraint, which treats "no category" as one group.
        Err(error) if is_unique_violation(&error) => {
            Err(ApiError::conflict("A tag with this name already exists in that category"))
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Deserialize)]
pub struct TagSuggestRequest {
    title: String,
    description: Option<String>,
    ingredients: Option<String>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// `POST /tags/suggest`. Like the Python route, a failure of any kind (Claude down, refused,
/// or an unusable reply) is not an error to the caller: they get no suggestions and can tag
/// by hand. The cause goes to the log.
pub async fn suggest_tags(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidJson(payload): ValidJson<TagSuggestRequest>,
) -> Result<Json<TagSuggestResponse>, ApiError> {
    let existing_tags = TagRepository::new(&state.pool).list(auth.tenant_id, None).await?;
    let suggestion = tagger::suggest_tags(
        &state.claude,
        &payload.title,
        payload.description.as_deref(),
        payload.ingredients.as_deref(),
        &existing_tags,
    )
    .await;
    match suggestion {
        Ok(suggestion) => Ok(Json(suggestion)),
        Err(error) => {
            tracing::warn!("Tag suggestion failed, returning empty result: {error}");
            Ok(Json(TagSuggestResponse::default()))
        }
    }
}

#[derive(Deserialize)]
pub struct TagUpdate {
    name: Option<String>,
    /// Absent: leave the category. Null: take the tag out of its category.
    #[serde(default, deserialize_with = "present")]
    category_id: Option<Option<i32>>,
}

// ai: claude-sonnet-5-5 | 2026-12-20
/// `PATCH /tags/{id}`: rename a tag and/or move it to another category (or none). Recipes that
/// carry the tag keep it.
pub async fn update_tag(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(tag_id): ValidPath<i32>,
    ValidJson(payload): ValidJson<TagUpdate>,
) -> Result<Json<TagOut>, ApiError> {
    let renamed = payload.name.as_deref().map(name_and_slug).transpose()?;
    if let Some(Some(category_id)) = payload.category_id
        && !TagCategoryRepository::new(&state.pool).exists(auth.tenant_id, category_id).await?
    {
        return Err(ApiError::not_found("Category not found"));
    }
    let name_and_slug = renamed.as_ref().map(|(name, slug)| (name.as_str(), slug.as_str()));
    match TagRepository::new(&state.pool).update(auth.tenant_id, tag_id, name_and_slug, payload.category_id).await {
        Ok(Some(tag)) => Ok(Json(tag)),
        Ok(None) => Err(ApiError::not_found("Tag not found")),
        Err(error) if is_unique_violation(&error) => {
            Err(ApiError::conflict("A tag with this name already exists in that category"))
        }
        Err(error) => Err(error.into()),
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
pub async fn delete_tag(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidPath(tag_id): ValidPath<i32>,
) -> Result<StatusCode, ApiError> {
    if TagRepository::new(&state.pool).delete(auth.tenant_id, tag_id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found("Tag not found"))
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use serde_json::json;

    use crate::test_support::{TestDatabase, claude_at, fake_api, get, send};

    // These cross the database boundary: they run the real SQL against a schema built by
    // Alembic. Run with `TEST_DATABASE_URL=<a *_test database> cargo test -- --ignored`.

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn lists_only_the_signed_in_households_categories_ordered_by_name() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let theirs = database.household("theirs").await;
        let course = database.category(me.tenant_id, "Course", "course").await;
        let cuisine = database.category(me.tenant_id, "Cuisine", "cuisine").await;
        database.category(theirs, "Diet", "diet").await;

        let (status, body) = get(&database.app(), "/tags/categories", Some(&me.token)).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!([
                {"id": course, "name": "Course", "slug": "course"},
                {"id": cuisine, "name": "Cuisine", "slug": "cuisine"},
            ])
        );
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn creates_categories_and_refuses_duplicates_and_names_without_a_slug() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let app = database.app();
        let post = |token: String, body: serde_json::Value| {
            let app = app.clone();
            async move { send(&app, Method::POST, "/tags/categories", Some(&token), None, Some(body)).await }
        };

        let (status, body) = post(me.token.clone(), json!({"name": "  Cuisine "})).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!((&body["name"], &body["slug"]), (&json!("Cuisine"), &json!("cuisine")));

        let (status, body) = post(me.token.clone(), json!({"name": "Cuisine"})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body, json!({"detail": "A category with this name already exists"}));

        // A different spelling with the same slug is a duplicate too.
        let (status, _) = post(me.token.clone(), json!({"name": "cuisine!"})).await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, body) = post(me.token.clone(), json!({"name": "日本語"})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body, json!({"detail": "Name must contain at least one letter or digit (A-Z, 0-9)"}));

        let (status, body) = post(me.token.clone(), json!({"name": "   "})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["detail"][0]["loc"], json!(["body", "name"]));

        let (status, _) = post(me.token.clone(), json!({"name": "x".repeat(101)})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (status, _) = post(me.token.clone(), json!({})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Another household may use the same name.
        let (status, _) = post(other.token.clone(), json!({"name": "Cuisine"})).await;
        assert_eq!(status, StatusCode::CREATED);
    }

    // ai: claude-sonnet-5-5 | 2026-12-20
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn renames_and_moves_a_tag_and_renames_a_category_within_the_household() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let cuisine = database.category(me.tenant_id, "Cuisine", "cuisine").await;
        let diet = database.category(me.tenant_id, "Diet", "diet").await;
        let their_category = database.category(other.tenant_id, "Theirs", "theirs").await;
        let their_tag = database.tag(other.tenant_id, None, "Theirs", "theirs").await;
        let italian = database.tag(me.tenant_id, Some(cuisine), "Italian", "italian").await;
        database.tag(me.tenant_id, Some(diet), "Vegan", "vegan").await;
        let app = database.app();
        let patch = |path: String, body| {
            let app = app.clone();
            let token = me.token.clone();
            async move { send(&app, Method::PATCH, &path, Some(&token), None, Some(body)).await }
        };

        // A new name changes the slug; the category stays.
        let (status, tag) = patch(format!("/tags/{italian}"), json!({"name": "Italian Food"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((&tag["name"], &tag["slug"], &tag["category_id"]), (&json!("Italian Food"), &json!("italian-food"), &json!(cuisine)));

        // A new category alone leaves the name; null takes it out of any category.
        let (_, tag) = patch(format!("/tags/{italian}"), json!({"category_id": diet})).await;
        assert_eq!((&tag["name"], &tag["category"]["name"]), (&json!("Italian Food"), &json!("Diet")));
        let (_, tag) = patch(format!("/tags/{italian}"), json!({"category_id": null})).await;
        assert_eq!((&tag["category_id"], &tag["category"]), (&json!(null), &json!(null)));

        // The same name as another tag in the category it ends up in is refused, and nothing changes.
        let (status, _) = patch(format!("/tags/{italian}"), json!({"name": "vegan", "category_id": diet})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (_, tags) = get(&app, "/tags", Some(&me.token)).await;
        assert!(tags.as_array().unwrap().iter().any(|tag| tag["name"] == "Italian Food" && tag["category_id"].is_null()));

        // Unknown or another household's tag or category: 404. An empty name: 422.
        let (status, _) = patch(format!("/tags/{their_tag}"), json!({"name": "Mine now"})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = patch(format!("/tags/{italian}"), json!({"category_id": their_category})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = patch(format!("/tags/{italian}"), json!({"name": "  "})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // A category is renamed, its tags keep it, and a taken name is refused.
        let (status, category) = patch(format!("/tags/categories/{cuisine}"), json!({"name": "World Cuisine"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(category, json!({"id": cuisine, "name": "World Cuisine", "slug": "world-cuisine"}));
        let (status, _) = patch(format!("/tags/categories/{cuisine}"), json!({"name": "diet"})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = patch(format!("/tags/categories/{their_category}"), json!({"name": "Mine now"})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn creates_lists_and_deletes_tags_within_the_household() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let cuisine = database.category(me.tenant_id, "Cuisine", "cuisine").await;
        let their_category = database.category(other.tenant_id, "Diet", "diet").await;
        database.tag(other.tenant_id, None, "Theirs", "theirs").await;
        let app = database.app();
        let tags = "/tags";

        let (status, italian) = send(
            &app, Method::POST, tags, Some(&me.token), None,
            Some(json!({"name": "Italian", "category_id": cuisine})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(italian["category"], json!({"id": cuisine, "name": "Cuisine", "slug": "cuisine"}));
        assert_eq!(italian["category_id"], json!(cuisine));

        let (status, uncategorised) =
            send(&app, Method::POST, tags, Some(&me.token), None, Some(json!({"name": "Soup"}))).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!((&uncategorised["category_id"], &uncategorised["category"]), (&json!(null), &json!(null)));

        // The same slug twice in one category, or twice with no category, is refused.
        for body in [json!({"name": "ITALIAN", "category_id": cuisine}), json!({"name": "soup"})] {
            let (status, _) = send(&app, Method::POST, tags, Some(&me.token), None, Some(body)).await;
            assert_eq!(status, StatusCode::CONFLICT);
        }
        // A category that doesn't exist, or belongs to another household, is a 404.
        for category_id in [999_999, their_category] {
            let (status, body) = send(
                &app, Method::POST, tags, Some(&me.token), None,
                Some(json!({"name": "Pasta", "category_id": category_id})),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body, json!({"detail": "Category not found"}));
        }

        // Listing: by name, only this household's, optionally one category's (0 means all).
        let (_, all) = get(&app, tags, Some(&me.token)).await;
        let names: Vec<_> = all.as_array().unwrap().iter().map(|tag| tag["name"].clone()).collect();
        assert_eq!(names, [json!("Italian"), json!("Soup")]);
        let (_, only) = get(&app, &format!("/tags?category_id={cuisine}"), Some(&me.token)).await;
        assert_eq!(only.as_array().unwrap().len(), 1);
        let (_, zero) = get(&app, "/tags?category_id=0", Some(&me.token)).await;
        assert_eq!(zero.as_array().unwrap().len(), 2);
        let (status, _) = get(&app, "/tags?category_id=abc", Some(&me.token)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Deleting: someone else's tag is a 404 and survives; your own goes.
        let their_tag: i32 = database.tag(other.tenant_id, None, "Other", "other").await;
        let (status, body) =
            send(&app, Method::DELETE, &format!("/tags/{their_tag}"), Some(&me.token), None, None).await;
        assert_eq!((status, body), (StatusCode::NOT_FOUND, json!({"detail": "Tag not found"})));
        let (status, _) = send(
            &app, Method::DELETE, &format!("/tags/{}", italian["id"]), Some(&me.token), None, None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, remaining) = get(&app, tags, Some(&me.token)).await;
        assert_eq!(remaining.as_array().unwrap().len(), 1);
        let (status, _) = send(&app, Method::DELETE, "/tags/not-a-number", Some(&me.token), None, None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn suggests_tags_from_the_households_own_tags_and_claudes_reply() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let cuisine = database.category(me.tenant_id, "Cuisine", "cuisine").await;
        let italian = database.tag(me.tenant_id, Some(cuisine), "Italian", "italian").await;
        database.tag(other.tenant_id, None, "SecretOther", "secretother").await;
        let reply = json!({
            "content": [{"type": "text", "text": format!("```json\n{{\"existing_tag_ids\": [{italian}], \"new_tags\": [{{\"name\": \"Hearty\", \"category_name\": null}}]}}\n```")}],
            "stop_reason": "end_turn"
        });
        let (url, seen) = fake_api(vec![(200, reply)]).await;
        let app = database.app_with_claude(claude_at(&url));

        let (status, body) = send(
            &app, Method::POST, "/tags/suggest", Some(&me.token), None,
            Some(json!({"title": "Minestrone", "ingredients": "beans"})),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"existing_tag_ids": [italian], "new_tags": [{"name": "Hearty", "category_name": null}]})
        );
        let prompt = seen.lock().unwrap()[0].1["messages"][0]["content"].as_str().unwrap().to_owned();
        assert!(prompt.contains(&format!("Cuisine: Italian (id:{italian})")), "{prompt}");
        assert!(prompt.contains("Title: Minestrone"));
        assert!(!prompt.contains("SecretOther"), "another household's tags never reach the prompt");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn suggestions_fail_soft_to_an_empty_result() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let nonsense = json!({"content": [{"type": "text", "text": "I would suggest Italian."}], "stop_reason": "end_turn"});
        let refusal = json!({"content": [], "stop_reason": "refusal", "stop_details": {"type": "refusal", "category": "cyber"}});
        let (nonsense_url, _) = fake_api(vec![(200, nonsense)]).await;
        let (refusal_url, _) = fake_api(vec![(200, refusal)]).await;
        let (rejecting_url, _) = fake_api(vec![(401, json!({"error": {"message": "invalid x-api-key"}}))]).await;
        let empty = json!({"existing_tag_ids": [], "new_tags": []});

        for url in [nonsense_url, refusal_url, rejecting_url, "http://127.0.0.1:1".to_owned()] {
            let app = database.app_with_claude(claude_at(&url));

            let (status, body) =
                send(&app, Method::POST, "/tags/suggest", Some(&me.token), None, Some(json!({"title": "Soup"}))).await;

            assert_eq!((status, &body), (StatusCode::OK, &empty), "{url}");
        }
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn every_tag_route_needs_a_session() {
        let database = TestDatabase::fresh().await;
        let app = database.app();

        for (method, path) in [
            (Method::GET, "/tags"),
            (Method::GET, "/tags/categories"),
            (Method::POST, "/tags"),
            (Method::POST, "/tags/categories"),
            (Method::POST, "/tags/suggest"),
            (Method::DELETE, "/tags/1"),
        ] {
            let (status, body) = send(&app, method.clone(), path, None, None, Some(json!({"name": "x"}))).await;

            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
            assert_eq!(body, json!({"detail": "Not signed in."}));
        }
    }
}
