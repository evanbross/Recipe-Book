use std::sync::LazyLock;

use axum::Json;
use axum::extract::State;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, QueryBuilder};

use crate::app::AppState;
use crate::auth::{AuthContext, TenantId};
use crate::error::{ApiError, FieldIssue};
use crate::extract::ValidQuery;
use crate::recipes::{RECIPE_COLUMNS, RecipeListOut, RecipeRow, list_outs};

/// `Query(default=24, ge=1, le=100)` on `page_size`.
const DEFAULT_PAGE_SIZE: i64 = 24;
const MAX_PAGE_SIZE: i64 = 100;
/// The ILIKE fallback only looks at this many content words.
const MAX_CONTENT_WORDS: usize = 8;

static AND_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bAND\b").expect("valid regex"));
static OR_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bOR\b").expect("valid regex"));
static NOT_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bNOT\b").expect("valid regex"));
static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[()&|!]|\w+\*?").expect("valid regex"));
static CONTENT_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\w{2,}\b").expect("valid regex"));

fn is_word(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// `re.sub(r'(?<!\w)-(\w)', r'!\1', q)`, which the regex crate can't express (no lookbehind):
/// a hyphen not preceded by a word character and followed by one becomes `!`.
fn dash_to_not(query: &str) -> String {
    let characters: Vec<char> = query.chars().collect();
    let mut out = String::with_capacity(query.len());
    for (index, &character) in characters.iter().enumerate() {
        let after_word = index > 0 && is_word(characters[index - 1]);
        let before_word = characters.get(index + 1).is_some_and(|next| is_word(*next));
        out.push(if character == '-' && !after_word && before_word { '!' } else { character });
    }
    out
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Port of `_parse_tsquery` in backend/app/routes/search.py: a natural-language boolean query
/// (AND, OR, NOT, `-word`, `word*`, parentheses) to a PostgreSQL `to_tsquery` string.
fn parse_tsquery(raw: &str) -> String {
    let query = AND_WORD.replace_all(raw, "&");
    let query = OR_WORD.replace_all(&query, "|");
    let query = NOT_WORD.replace_all(&query, "!");
    let query = dash_to_not(&query);

    let mut parts: Vec<String> = Vec::new();
    // True when the previous token was a term or ')', so the next term needs an implicit '&'.
    let mut need_operator = false;
    for token in TOKEN.find_iter(&query).map(|found| found.as_str()) {
        match token {
            "&" | "|" => {
                parts.push(token.to_owned());
                need_operator = false;
            }
            "!" => {
                if need_operator {
                    parts.push("&".to_owned());
                }
                parts.push("!".to_owned());
                need_operator = false;
            }
            "(" => {
                if need_operator {
                    parts.push("&".to_owned());
                }
                parts.push("(".to_owned());
                need_operator = false;
            }
            ")" => {
                parts.push(")".to_owned());
                need_operator = true;
            }
            _ => {
                if need_operator {
                    parts.push("&".to_owned());
                }
                if let Some(word) = token.strip_suffix('*') {
                    if !word.is_empty() {
                        parts.push(format!("{}:*", word.to_lowercase()));
                        need_operator = true;
                    }
                } else {
                    parts.push(token.to_lowercase());
                    need_operator = true;
                }
            }
        }
    }
    parts.join(" ")
}

/// The words the ILIKE fallback requires (two or more word characters, boolean keywords
/// skipped, at most eight).
fn content_words(text: &str) -> Vec<&str> {
    CONTENT_WORD
        .find_iter(text)
        .map(|found| found.as_str())
        .filter(|word| !["and", "or", "not"].contains(&word.to_lowercase().as_str()))
        .take(MAX_CONTENT_WORDS)
        .collect()
}

/// Tag ids from `tag_ids=1,2,x,3`: the entries that are plain digits, as Python's
/// `i.strip().isdigit()` keeps them. One too big for an id can't match any tag, so it is
/// dropped like a non-number.
fn parse_tag_ids(raw: &str) -> Vec<i32> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty() && entry.chars().all(|c| c.is_ascii_digit()))
        .filter_map(|entry| entry.parse().ok())
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagMode {
    All,
    Any,
}

// ai: claude-sonnet-5-6 | 2026-12-27
/// What a search is narrowed by, apart from its text.
#[derive(Clone, Copy)]
struct Narrowing<'a> {
    tag_ids: &'a [i32],
    mode: TagMode,
    source: Option<&'a str>,
}

// ai: claude-sonnet-5-6 | 2026-12-28
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Newest,
    Oldest,
}

/// What the text part of a search asks for.
enum TextFilter {
    None,
    /// The full-text query (`to_tsquery`) or the ILIKE words; a recipe matching either counts.
    Words { tsquery: String, words: Vec<String> },
    /// What the Python route falls back to when Postgres rejects the tsquery: the whole text
    /// as a title substring.
    TitleOnly(String),
}

fn text_filter(text: &str) -> TextFilter {
    let text = text.trim();
    if text.is_empty() {
        return TextFilter::None;
    }
    let tsquery = parse_tsquery(text);
    let words: Vec<String> = content_words(text).into_iter().map(str::to_owned).collect();
    if tsquery.is_empty() && words.is_empty() {
        return TextFilter::None;
    }
    TextFilter::Words { tsquery, words }
}

fn like_pattern(word: &str) -> String {
    format!("%{word}%")
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// `SELECT <what> FROM recipes WHERE <household, text, tags>`; the caller adds ordering and paging.
fn search_query(
    what: &str,
    tenant: TenantId,
    text: &TextFilter,
    narrow: Narrowing<'_>,
) -> QueryBuilder<Postgres> {
    let Narrowing { tag_ids, mode, source } = narrow;
    let mut query = QueryBuilder::<Postgres>::new("SELECT ");
    query.push(what).push(" FROM recipes WHERE tenant_id = ").push_bind(tenant.0);

    match text {
        TextFilter::None => {}
        TextFilter::TitleOnly(whole) => {
            query.push(" AND title ILIKE ").push_bind(like_pattern(whole));
        }
        TextFilter::Words { tsquery, words } => {
            query.push(" AND (");
            let mut any = false;
            if !tsquery.is_empty() {
                query.push("search_vector @@ to_tsquery('english', ").push_bind(tsquery.clone()).push(")");
                any = true;
            }
            if !words.is_empty() {
                if any {
                    query.push(" OR ");
                }
                query.push("(");
                for (index, word) in words.iter().enumerate() {
                    if index > 0 {
                        query.push(" AND ");
                    }
                    let pattern = like_pattern(word);
                    query.push("(title ILIKE ").push_bind(pattern.clone());
                    query.push(" OR ingredients ILIKE ").push_bind(pattern.clone());
                    query.push(" OR instructions ILIKE ").push_bind(pattern).push(")");
                }
                query.push(")");
            }
            query.push(")");
        }
    }

    // ai: claude-sonnet-5-6 | 2026-12-27
    if let Some(source) = source {
        query.push(" AND lower(trim(source_originator)) = lower(").push_bind(source.to_owned()).push(")");
    }

    // A tag counts only if it is the household's, so an id from elsewhere can never match.
    let has_tag = " AND EXISTS (SELECT 1 FROM recipe_tags rt JOIN tags t ON t.id = rt.tag_id \
                   WHERE rt.recipe_id = recipes.id AND t.tenant_id = recipes.tenant_id AND ";
    match (mode, tag_ids) {
        (_, []) => {}
        (TagMode::Any, ids) => {
            query.push(has_tag).push("rt.tag_id = ANY(").push_bind(ids.to_vec()).push("))");
        }
        (TagMode::All, ids) => {
            for id in ids {
                query.push(has_tag).push("rt.tag_id = ").push_bind(*id).push(")");
            }
        }
    }
    query
}

async fn run_search(
    pool: &PgPool,
    tenant: TenantId,
    text: &TextFilter,
    narrow: Narrowing<'_>,
    sort: Sort,
    page: i64,
    page_size: i64,
) -> Result<(i64, Vec<RecipeRow>), sqlx::Error> {
    let total: i64 = search_query("count(*)", tenant, text, narrow)
        .build_query_scalar()
        .fetch_one(pool)
        .await?;
    let mut query = search_query(RECIPE_COLUMNS, tenant, text, narrow);
    query.push(match sort {
        Sort::Newest => " ORDER BY created_at DESC, id DESC OFFSET ",
        Sort::Oldest => " ORDER BY created_at, id OFFSET ",
    });
    query.push_bind((page - 1) * page_size);
    query.push(" LIMIT ").push_bind(page_size);
    let rows = query.build_query_as().fetch_all(pool).await?;
    Ok((total, rows))
}

#[derive(Deserialize)]
pub struct SearchParams {
    q: Option<String>,
    tag_ids: Option<String>,
    tag_mode: Option<String>,
    source: Option<String>,
    sort: Option<String>,
    page: Option<i64>,
    page_size: Option<i64>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Same fields and names as `SearchResult` in backend/app/schemas.py.
#[derive(Debug, Serialize)]
pub struct SearchResult {
    total: i64,
    page: i64,
    page_size: i64,
    results: Vec<RecipeListOut>,
}

fn query_issue(message: &str) -> ApiError {
    ApiError::Validation(vec![FieldIssue::new("query", message)])
}

// ai: claude-sonnet-5-6 | 2026-12-27
/// `GET /search/sources`: who the household's recipes came from, for the source filter. Names
/// differing only in case are one entry.
pub async fn list_sources(State(state): State<AppState>, auth: AuthContext) -> Result<Json<Vec<String>>, ApiError> {
    let names = sqlx::query_scalar(
        "SELECT min(trim(source_originator)) FROM recipes \
         WHERE tenant_id = $1 AND trim(source_originator) <> '' \
         GROUP BY lower(trim(source_originator)) ORDER BY lower(trim(source_originator))",
    )
    .bind(auth.tenant_id.0)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(names))
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// `GET /search`: text (AND / OR / NOT, `-word`, `word*`, parentheses) and tags, newest first.
pub async fn search_recipes(
    State(state): State<AppState>,
    auth: AuthContext,
    ValidQuery(params): ValidQuery<SearchParams>,
) -> Result<Json<SearchResult>, ApiError> {
    let mode = match params.tag_mode.as_deref().unwrap_or("and") {
        "and" => TagMode::All,
        "or" => TagMode::Any,
        _ => return Err(query_issue("String should match pattern '^(and|or)$'")),
    };
    let sort = match params.sort.as_deref().unwrap_or("newest") {
        "newest" => Sort::Newest,
        "oldest" => Sort::Oldest,
        _ => return Err(query_issue("String should match pattern '^(newest|oldest)$'")),
    };
    let page = params.page.unwrap_or(1);
    if page < 1 {
        return Err(query_issue("Input should be greater than or equal to 1"));
    }
    let page_size = params.page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    if !(1..=MAX_PAGE_SIZE).contains(&page_size) {
        return Err(query_issue("Input should be between 1 and 100"));
    }
    let text = params.q.as_deref().unwrap_or_default();
    let tag_ids = parse_tag_ids(params.tag_ids.as_deref().unwrap_or_default());
    let tenant = auth.tenant_id;
    let source = params.source.as_deref().map(str::trim).filter(|name| !name.is_empty());

    let filter = text_filter(text);
    let narrow = Narrowing { tag_ids: &tag_ids, mode, source };
    let (total, rows) = match run_search(&state.pool, tenant, &filter, narrow, sort, page, page_size).await {
        Ok(found) => found,
        // Postgres refused the generated tsquery (a malformed one is possible from free
        // text): the Python route falls back to a title substring match, keeping the tags.
        Err(sqlx::Error::Database(error)) => {
            tracing::warn!("search query failed (malformed tsquery?): {error}");
            let fallback = TextFilter::TitleOnly(text.trim().to_owned());
            run_search(&state.pool, tenant, &fallback, narrow, sort, page, page_size).await?
        }
        Err(error) => return Err(error.into()),
    };
    let results = list_outs(&state.pool, tenant, &state.config.api_public_prefix, rows).await?;
    Ok(Json(SearchResult { total, page, page_size, results }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values are the output of the Python `_parse_tsquery` for the same input.
    #[test]
    fn parses_queries_like_the_python_route() {
        for (input, expected) in [
            ("pasta", "pasta"),
            ("chicken AND rice", "chicken & rice"),
            ("chicken or beef", "chicken | beef"),
            ("NOT nuts", "! nuts"),
            ("-nuts pasta", "! nuts & pasta"),
            ("pasta -nuts", "pasta & ! nuts"),
            ("(a OR b) c", "( a | b ) & c"),
            ("choc* cake", "choc:* & cake"),
            ("a-b", "a & b"),
            ("well-known -x", "well & known & ! x"),
            ("and", "&"),
            ("()", "( )"),
            ("a (b)(c)", "a & ( b ) & ( c )"),
            ("!x", "! x"),
            ("x  ,  y", "x & y"),
            ("Crème brûlée", "crème & brûlée"),
            ("a AND NOT b", "a & ! b"),
            ("-", ""),
            ("x -", "x"),
            ("- x", "x"),
            ("foo*bar", "foo:* & bar"),
            ("*", ""),
            ("ab-cd -ef-gh", "ab & cd & ! ef & gh"),
        ] {
            assert_eq!(parse_tsquery(input), expected, "parse_tsquery({input:?})");
        }
    }

    #[test]
    fn takes_up_to_eight_content_words_skipping_keywords_and_single_letters() {
        assert_eq!(content_words("Chicken AND a rice or NOT x"), ["Chicken", "rice"]);
        assert_eq!(content_words("a b c d e f g h i j kk ll mm nn oo pp qq rr").len(), 8);
    }

    #[test]
    fn keeps_only_plain_digit_tag_ids() {
        assert_eq!(parse_tag_ids("1, 2,x,,3,-4,5.5,99999999999"), [1, 2, 3]);
    }
}

#[cfg(test)]
mod database_tests {
    use axum::http::StatusCode;
    use serde_json::Value;

    use crate::test_support::{TestDatabase, get};

    fn titles(body: &Value) -> Vec<String> {
        body["results"].as_array().unwrap().iter().map(|r| r["title"].as_str().unwrap().to_owned()).collect()
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn finds_recipes_by_text_in_title_ingredients_or_instructions_within_the_household() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        database.recipe(me.tenant_id, "Tomato Soup", Some("tomatoes, basil"), &[]).await;
        database.recipe(me.tenant_id, "Pesto Pasta", Some("basil, pine nuts"), &[]).await;
        let by_steps = database.recipe(me.tenant_id, "Plain Rice", None, &[]).await;
        sqlx::query("UPDATE recipes SET instructions = 'Serve with fresh BASIL' WHERE id = $1")
            .bind(by_steps)
            .execute(&database.pool)
            .await
            .unwrap();
        database.recipe(other.tenant_id, "Basil Theirs", Some("basil"), &[]).await;
        let app = database.app();
        let token = Some(me.token.as_str());

        let (status, found) = get(&app, "/search?q=basil", token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(found["total"], 3);
        assert_eq!(titles(&found), ["Plain Rice", "Pesto Pasta", "Tomato Soup"], "newest first, case-insensitive");

        // Every word must appear somewhere; boolean keywords aren't words.
        let (_, both) = get(&app, "/search?q=basil%20AND%20pine", token).await;
        assert_eq!(titles(&both), ["Pesto Pasta"]);
        let (_, none) = get(&app, "/search?q=basil%20zucchini", token).await;
        assert_eq!((none["total"].clone(), none["results"].clone()), (0.into(), Value::Array(vec![])));
        let (_, all) = get(&app, "/search", token).await;
        assert_eq!(all["total"], 3, "no filter lists the household's recipes");

        let (_, page) = get(&app, "/search?page=2&page_size=2", token).await;
        assert_eq!((page["total"].clone(), page["page"].clone(), page["page_size"].clone()), (3.into(), 2.into(), 2.into()));
        assert_eq!(titles(&page), ["Tomato Soup"]);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn sorts_oldest_first_on_request() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        database.recipe(me.tenant_id, "First", None, &[]).await;
        database.recipe(me.tenant_id, "Second", None, &[]).await;
        let app = database.app();
        let token = Some(me.token.as_str());

        let (_, oldest) = get(&app, "/search?sort=oldest", token).await;
        assert_eq!(titles(&oldest), ["First", "Second"]);
        let (_, newest) = get(&app, "/search", token).await;
        assert_eq!(titles(&newest), ["Second", "First"]);
        let (status, _) = get(&app, "/search?sort=random", token).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn filters_by_source_ignoring_case_within_the_household() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        for (tenant, title, source) in [
            (me.tenant_id, "Dumplings", "Woks of Life"),
            (me.tenant_id, "Bao", "woks of life"),
            (me.tenant_id, "Ragu", "Serious Eats"),
            (other.tenant_id, "Theirs", "Milk Street"),
        ] {
            let id = database.recipe(tenant, title, None, &[]).await;
            sqlx::query("UPDATE recipes SET source_originator = $1 WHERE id = $2")
                .bind(source)
                .bind(id)
                .execute(&database.pool)
                .await
                .unwrap();
        }
        database.recipe(me.tenant_id, "Unsourced", None, &[]).await;
        let app = database.app();
        let token = Some(me.token.as_str());

        let (status, sources) = get(&app, "/search/sources", token).await;
        assert_eq!(status, StatusCode::OK);
        let names: Vec<String> = sources.as_array().unwrap().iter().map(|name| name.as_str().unwrap().to_lowercase()).collect();
        assert_eq!(names, ["serious eats", "woks of life"]);

        let (_, found) = get(&app, "/search?source=WOKS%20OF%20LIFE", token).await;
        assert_eq!(titles(&found), ["Bao", "Dumplings"]);
        let (_, foreign) = get(&app, "/search?source=Milk%20Street", token).await;
        assert_eq!(foreign["total"], 0);
        let (_, both) = get(&app, "/search?source=woks%20of%20life&q=bao", token).await;
        assert_eq!(titles(&both), ["Bao"]);
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn filters_by_tags_requiring_all_or_any_and_ignores_other_households_tags() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let other = database.signed_in("theirs", false).await;
        let quick = database.tag(me.tenant_id, None, "Quick", "quick").await;
        let veg = database.tag(me.tenant_id, None, "Veg", "veg").await;
        let foreign = database.tag(other.tenant_id, None, "Foreign", "foreign").await;
        database.recipe(me.tenant_id, "Both", None, &[quick, veg]).await;
        database.recipe(me.tenant_id, "OnlyQuick", None, &[quick]).await;
        database.recipe(me.tenant_id, "Neither", None, &[]).await;
        database.recipe(other.tenant_id, "Foreign recipe", None, &[foreign]).await;
        let app = database.app();
        let token = Some(me.token.as_str());

        let (_, all) = get(&app, &format!("/search?tag_ids={quick},{veg}"), token).await;
        assert_eq!(titles(&all), ["Both"], "and is the default");
        let (_, any) = get(&app, &format!("/search?tag_ids={quick},{veg}&tag_mode=or"), token).await;
        assert_eq!(titles(&any), ["OnlyQuick", "Both"]);
        let (_, one) = get(&app, &format!("/search?tag_ids={quick}"), token).await;
        assert_eq!(one["total"], 2);
        assert_eq!(one["results"][0]["tags"][0]["name"], "Quick");
        let (_, foreign_only) = get(&app, &format!("/search?tag_ids={foreign}&tag_mode=or"), token).await;
        assert_eq!(foreign_only["total"], 0, "another household's tag can't match");
        // Even if a link to another household's tag got in (the API can't make one), it
        // must neither match a search nor show up on the recipe.
        let linked = database.recipe(me.tenant_id, "Linked wrongly", None, &[foreign]).await;
        let (_, via_foreign) = get(&app, &format!("/search?tag_ids={foreign}"), token).await;
        assert_eq!(via_foreign["total"], 0);
        let (_, listed) = get(&app, &format!("/recipes/{linked}"), token).await;
        assert_eq!(listed["tags"], serde_json::json!([]));
        let (_, junk) = get(&app, "/search?tag_ids=x,,-1", token).await;
        assert_eq!(junk["total"], 4, "no valid ids means no tag filter");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn uses_the_full_text_vector_when_it_is_populated_and_survives_a_bad_tsquery() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let by_vector = database.recipe(me.tenant_id, "Mystery", None, &[]).await;
        database.recipe(me.tenant_id, "Soup (hot)", None, &[]).await;
        sqlx::query("UPDATE recipes SET search_vector = to_tsvector('english', 'simmered casserole') WHERE id = $1")
            .bind(by_vector)
            .execute(&database.pool)
            .await
            .unwrap();
        let app = database.app();
        let token = Some(me.token.as_str());

        // "casserole" appears in no text column; only the vector can match it. Stemming too.
        let (_, found) = get(&app, "/search?q=casseroles", token).await;
        assert_eq!(titles(&found), ["Mystery"]);
        let (_, prefix) = get(&app, "/search?q=casser*", token).await;
        assert_eq!(titles(&prefix), ["Mystery"]);

        // "a:*b" style garbage can make to_tsquery fail: the route still answers.
        let (status, bad) = get(&app, "/search?q=%3F%3F%3F%20%26%20%7C", token).await;
        assert_eq!(status, StatusCode::OK, "{bad}");
        let (status, parens) = get(&app, "/search?q=Soup%20(hot", token).await;
        assert_eq!(status, StatusCode::OK, "{parens}");
    }

    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn refuses_out_of_range_paging_and_an_unknown_tag_mode() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        let app = database.app();

        for query in ["page=0", "page_size=0", "page_size=101", "tag_mode=xor", "page=abc"] {
            let (status, _) = get(&app, &format!("/search?{query}"), Some(&me.token)).await;

            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        }
    }
}
