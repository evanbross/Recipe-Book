//! Putting new recipes into categories: Claude picks from the household's own tags (never the
//! "Source" ones), so editing the tag list changes what gets assigned. A recipe that already
//! has such a tag is left alone. `recipe-api categorize` does the recipes already in the book.

use std::collections::HashSet;

use sqlx::PgPool;

use crate::app::AppState;
use crate::auth::TenantId;
use crate::claude::ClaudeClient;
use crate::slug::slugify;
use crate::sources::SOURCE_CATEGORY_SLUG;
use crate::tagger;
use crate::tags::{TagOut, TagRepository};

/// What `categorize` gives a household that has no tags of its own yet.
const STARTER_TAGS: [(&str, &[&str]); 2] = [
    ("Main Ingredient", &["Chicken", "Beef", "Pork", "Seafood", "Vegetarian"]),
    ("Dish Type", &["Soup", "Stew", "Salad", "Noodles & Pasta", "Appetizer", "Side", "Dessert", "Bread & Baking"]),
];

/// One at a time, so a scan that imports dozens of recipes doesn't call Claude all at once.
static QUEUE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ai: claude-sonnet-5-6 | 2026-12-28
/// Categorizes just-saved recipes in the background. A failure is only logged: the recipe is
/// saved either way and can be tagged by hand.
pub fn spawn(state: &AppState, tenant: TenantId, recipe_ids: Vec<i32>) {
    let (pool, claude) = (state.pool.clone(), state.claude.clone());
    tokio::spawn(async move {
        let _turn = QUEUE.lock().await;
        for recipe_id in recipe_ids {
            if let Err(error) = categorize(&pool, &claude, tenant, recipe_id).await {
                tracing::warn!("Could not categorize recipe {recipe_id}: {error}");
            }
        }
    });
}

/// The household's tags a recipe can be categorized with: all but the source names.
async fn category_tags(pool: &PgPool, tenant: TenantId) -> Result<Vec<TagOut>, sqlx::Error> {
    let sources: HashSet<i32> = sqlx::query_scalar(
        "SELECT t.id FROM tags t JOIN tag_categories c ON c.id = t.category_id WHERE t.tenant_id = $1 AND c.slug = $2",
    )
    .bind(tenant.0)
    .bind(SOURCE_CATEGORY_SLUG)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    let mut tags = TagRepository::new(pool).list(tenant, None).await?;
    tags.retain(|tag| !sources.contains(&tag.id()));
    Ok(tags)
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// Tags one recipe; returns how many tags it was given.
pub async fn categorize(pool: &PgPool, claude: &ClaudeClient, tenant: TenantId, recipe_id: i32) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    let tags = category_tags(pool, tenant).await?;
    let allowed: Vec<i32> = tags.iter().map(TagOut::id).collect();
    let recipe: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT title, description, ingredients FROM recipes WHERE id = $1 AND tenant_id = $2 \
         AND NOT EXISTS (SELECT 1 FROM recipe_tags WHERE recipe_id = recipes.id AND tag_id = ANY($3))",
    )
    .bind(recipe_id)
    .bind(tenant.0)
    .bind(&allowed)
    .fetch_optional(pool)
    .await?;
    let Some((title, description, ingredients)) = recipe.filter(|_| !allowed.is_empty()) else {
        return Ok(0);
    };

    let suggestion = tagger::suggest_tags(claude, &title, description.as_deref(), ingredients.as_deref(), &tags)
        .await
        .map_err(|error| error.to_string())?;
    // Only tags offered above are accepted; suggestions for new ones are ignored.
    let chosen: Vec<i32> = allowed.iter().copied().filter(|id| suggestion.existing_tag_ids.contains(&i64::from(*id))).collect();
    let added = sqlx::query("INSERT INTO recipe_tags (recipe_id, tag_id) SELECT $1, unnest($2::int[]) ON CONFLICT DO NOTHING")
        .bind(recipe_id)
        .bind(&chosen)
        .execute(pool)
        .await?;
    Ok(added.rows_affected() as usize)
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// Gives a household with no category tags the starter set.
async fn seed_starter_tags(pool: &PgPool, tenant: TenantId) -> Result<(), sqlx::Error> {
    if !category_tags(pool, tenant).await?.is_empty() {
        return Ok(());
    }
    for (category, names) in STARTER_TAGS {
        sqlx::query("INSERT INTO tag_categories (tenant_id, name, slug) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(tenant.0)
            .bind(category)
            .bind(slugify(category))
            .execute(pool)
            .await?;
        for name in names {
            sqlx::query(
                "INSERT INTO tags (tenant_id, name, slug, category_id) \
                 SELECT $1, $2, $3, id FROM tag_categories WHERE tenant_id = $1 AND slug = $4 ON CONFLICT DO NOTHING",
            )
            .bind(tenant.0)
            .bind(name)
            .bind(slugify(name))
            .bind(slugify(category))
            .execute(pool)
            .await?;
        }
    }
    Ok(())
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// `recipe-api categorize`: every household with recipes gets category tags (the starter set
/// if it has none), and each recipe without one is categorized. Safe to run again.
pub async fn categorize_all(pool: &PgPool, claude: &ClaudeClient) -> Result<(), sqlx::Error> {
    let recipes: Vec<(i32, i32)> = sqlx::query_as("SELECT tenant_id, id FROM recipes ORDER BY tenant_id, id").fetch_all(pool).await?;
    let (mut tagged, mut failed, mut seeded) = (0, 0, HashSet::new());
    for (tenant_id, recipe_id) in recipes {
        let tenant = TenantId(tenant_id);
        if seeded.insert(tenant_id) {
            seed_starter_tags(pool, tenant).await?;
        }
        match categorize(pool, claude, tenant, recipe_id).await {
            Ok(0) => {}
            Ok(_) => tagged += 1,
            Err(error) => {
                tracing::warn!("Could not categorize recipe {recipe_id}: {error}");
                failed += 1;
            }
        }
    }
    println!("Categorized {tagged} recipe(s); {failed} failed.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{TestDatabase, claude_at, fake_api};

    // ai: claude-sonnet-5-6 | 2026-12-28
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn tags_a_recipe_only_from_the_households_own_non_source_tags_and_only_once() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let kind = database.category(me.tenant_id, "Dish Type", "dish-type").await;
        let source = database.category(me.tenant_id, "Source", "source").await;
        let soup = database.tag(me.tenant_id, Some(kind), "Soup", "soup").await;
        let site = database.tag(me.tenant_id, Some(source), "Milk Street", "milk-street").await;
        let foreign = database.tag(other.tenant_id, None, "Foreign", "foreign").await;
        let recipe = database.recipe(me.tenant_id, "Minestrone", Some("beans"), &[]).await;
        let reply = json!({
            "content": [{"type": "text", "text": format!("{{\"existing_tag_ids\": [{soup}, {site}, {foreign}]}}")}],
            "stop_reason": "end_turn"
        });
        let (url, seen) = fake_api(vec![(200, reply)]).await;
        let claude = claude_at(&url);
        let tenant = TenantId(me.tenant_id);

        assert_eq!(categorize(&database.pool, &claude, tenant, recipe).await.unwrap(), 1);
        assert_eq!(categorize(&database.pool, &claude, tenant, recipe).await.unwrap(), 0);

        let tagged: Vec<i32> = sqlx::query_scalar("SELECT tag_id FROM recipe_tags WHERE recipe_id = $1")
            .bind(recipe)
            .fetch_all(&database.pool)
            .await
            .unwrap();
        assert_eq!(tagged, [soup]);
        assert_eq!(seen.lock().unwrap().len(), 1, "an already categorized recipe costs nothing");
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn the_starter_set_is_given_once_and_only_to_a_household_without_tags() {
        let database = TestDatabase::fresh().await;
        let bare = TenantId(database.signed_in("bare", false).await.tenant_id);
        let own = database.signed_in("own", false).await;
        database.tag(own.tenant_id, None, "Mine", "mine").await;

        for tenant in [bare, bare, TenantId(own.tenant_id)] {
            seed_starter_tags(&database.pool, tenant).await.unwrap();
        }

        assert_eq!(category_tags(&database.pool, bare).await.unwrap().len(), 13);
        assert_eq!(category_tags(&database.pool, TenantId(own.tenant_id)).await.unwrap().len(), 1);
    }
}
