use std::iter::Peekable;
use std::sync::LazyLock;
use std::vec::IntoIter;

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
/// Only this much of a query is read, which also bounds how deeply its parentheses can nest.
const MAX_TOKENS: usize = 64;

static TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[()&|!]|\w+\*?").expect("valid regex"));

fn is_word(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// A hyphen not preceded by a word character and followed by one means NOT (`-nuts`, but not
/// `well-known`); the regex crate has no lookbehind to express that.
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

// ai: claude-sonnet-5-6 | 2026-12-29
#[derive(Debug, PartialEq, Eq)]
enum Token {
    Open,
    Close,
    And,
    Or,
    Not,
    /// Lowercased, with whether it was written `word*`.
    Word(String, bool),
}

// ai: claude-sonnet-5-6 | 2026-12-29
fn tokenize(raw: &str) -> Vec<Token> {
    TOKEN
        .find_iter(&dash_to_not(raw))
        .take(MAX_TOKENS)
        .map(|found| match found.as_str().to_lowercase().as_str() {
            "(" => Token::Open,
            ")" => Token::Close,
            "&" | "and" => Token::And,
            "|" | "or" => Token::Or,
            "!" | "not" => Token::Not,
            word => Token::Word(word.trim_end_matches('*').to_owned(), word.ends_with('*')),
        })
        .collect()
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// A boolean search: what a recipe's title, ingredients or instructions must contain.
#[derive(Debug, PartialEq, Eq)]
enum Expr {
    Term(String),
    Not(Box<Expr>),
    All(Vec<Expr>),
    Any(Vec<Expr>),
}

/// `None` for no operands, the operand itself for one.
fn combine(mut parts: Vec<Expr>, join: fn(Vec<Expr>) -> Expr) -> Option<Expr> {
    if parts.len() > 1 { Some(join(parts)) } else { parts.pop() }
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// NOT binds tightest, then AND (also implied between neighbours), then OR. Half-typed input
/// (an unclosed or stray parenthesis, a dangling operator) is read as far as it makes sense.
struct Parser {
    tokens: Peekable<IntoIter<Token>>,
    depth: usize,
}

impl Parser {
    fn any(&mut self) -> Option<Expr> {
        let mut parts: Vec<Expr> = self.all().into_iter().collect();
        while self.tokens.next_if_eq(&Token::Or).is_some() {
            parts.extend(self.all());
        }
        combine(parts, Expr::Any)
    }

    fn all(&mut self) -> Option<Expr> {
        let mut parts = Vec::new();
        loop {
            match self.tokens.peek() {
                None | Some(Token::Or) => break,
                Some(Token::Close) if self.depth > 0 => break,
                Some(Token::Close | Token::And) => {
                    self.tokens.next();
                }
                Some(Token::Open | Token::Not | Token::Word(..)) => parts.extend(self.unary()),
            }
        }
        combine(parts, Expr::All)
    }

    fn unary(&mut self) -> Option<Expr> {
        match self.tokens.next_if(|token| matches!(token, Token::Open | Token::Not | Token::Word(..)))? {
            Token::Not => self.unary().map(|inner| Expr::Not(Box::new(inner))),
            Token::Open => {
                self.depth += 1;
                let inner = self.any();
                self.tokens.next_if_eq(&Token::Close);
                self.depth -= 1;
                inner
            }
            // A lone letter would match nearly everything, unless asked for as `x*`.
            Token::Word(word, starred) => (starred || word.chars().nth(1).is_some()).then_some(Expr::Term(word)),
            Token::Close | Token::And | Token::Or => None,
        }
    }
}

/// The search a query text asks for, or `None` if it holds no usable word.
fn parse_query(raw: &str) -> Option<Expr> {
    Parser { tokens: tokenize(raw).into_iter().peekable(), depth: 0 }.any()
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

/// A substring pattern; `_` is a word character but also a LIKE wildcard, so it is escaped.
fn like_pattern(word: &str) -> String {
    format!("%{}%", word.replace('_', "\\_"))
}

// ai: claude-sonnet-5-6 | 2026-12-29
fn push_expr(query: &mut QueryBuilder<Postgres>, expr: &Expr) {
    let (parts, joiner) = match expr {
        Expr::Term(word) => {
            let pattern = like_pattern(word);
            // coalesce: a missing column must read as "doesn't contain", or NOT would drop the row.
            query.push("(title ILIKE ").push_bind(pattern.clone());
            query.push(" OR coalesce(ingredients, '') ILIKE ").push_bind(pattern.clone());
            query.push(" OR coalesce(instructions, '') ILIKE ").push_bind(pattern).push(")");
            return;
        }
        Expr::Not(inner) => {
            query.push("NOT ");
            push_expr(query, inner);
            return;
        }
        Expr::All(parts) => (parts, " AND "),
        Expr::Any(parts) => (parts, " OR "),
    };
    query.push("(");
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            query.push(joiner);
        }
        push_expr(query, part);
    }
    query.push(")");
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// `SELECT <what> FROM recipes WHERE <household, text, tags>`; the caller adds ordering and paging.
fn search_query(what: &str, tenant: TenantId, text: Option<&Expr>, narrow: Narrowing<'_>) -> QueryBuilder<Postgres> {
    let Narrowing { tag_ids, mode, source } = narrow;
    let mut query = QueryBuilder::<Postgres>::new("SELECT ");
    query.push(what).push(" FROM recipes WHERE tenant_id = ").push_bind(tenant.0);

    if let Some(expr) = text {
        query.push(" AND ");
        push_expr(&mut query, expr);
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
    text: Option<&Expr>,
    narrow: Narrowing<'_>,
    sort: Sort,
    page: i64,
    page_size: i64,
) -> Result<(i64, Vec<RecipeRow>), sqlx::Error> {
    let total: i64 = search_query("count(*)", tenant, text, narrow).build_query_scalar().fetch_one(pool).await?;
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
    let tag_ids = parse_tag_ids(params.tag_ids.as_deref().unwrap_or_default());
    let tenant = auth.tenant_id;
    let source = params.source.as_deref().map(str::trim).filter(|name| !name.is_empty());

    let filter = parse_query(params.q.as_deref().unwrap_or_default());
    let narrow = Narrowing { tag_ids: &tag_ids, mode, source };
    let (total, rows) = run_search(&state.pool, tenant, filter.as_ref(), narrow, sort, page, page_size).await?;
    let results = list_outs(&state.pool, tenant, &state.config.api_public_prefix, rows).await?;
    Ok(Json(SearchResult { total, page, page_size, results }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(word: &str) -> Expr {
        Expr::Term(word.to_owned())
    }

    fn not(inner: Expr) -> Expr {
        Expr::Not(Box::new(inner))
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[test]
    fn parses_boolean_queries_with_parentheses() {
        use Expr::{All, Any};
        for (input, expected) in [
            ("pasta", term("pasta")),
            ("(Chicken or Duck) and Noodle*", All(vec![Any(vec![term("chicken"), term("duck")]), term("noodle")])),
            ("aa or bb cc", Any(vec![term("aa"), All(vec![term("bb"), term("cc")])])),
            ("((aa OR bb) cc) OR dd", Any(vec![All(vec![Any(vec![term("aa"), term("bb")]), term("cc")]), term("dd")])),
            ("NOT (aa or bb)", not(Any(vec![term("aa"), term("bb")]))),
            ("-nuts pasta", All(vec![not(term("nuts")), term("pasta")])),
            ("well-known", All(vec![term("well"), term("known")])),
            ("(aa or bb", Any(vec![term("aa"), term("bb")])),
            ("aa) bb", All(vec![term("aa"), term("bb")])),
            ("aa and () or", term("aa")),
            ("a x* rice", All(vec![term("x"), term("rice")])),
        ] {
            assert_eq!(parse_query(input), Some(expected), "parse_query({input:?})");
        }
        for empty in ["", "and", "()", ")))", "NOT", "-", "???", "a"] {
            assert_eq!(parse_query(empty), None, "parse_query({empty:?})");
        }
    }

    #[test]
    fn reads_only_the_first_tokens_of_a_very_long_query() {
        assert_eq!(parse_query(&"(".repeat(100_000)), None);
        assert_eq!(tokenize(&"not ".repeat(100_000)).len(), MAX_TOKENS);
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

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[tokio::test]
    #[ignore = "needs TEST_DATABASE_URL (a *_test Postgres) and uv"]
    async fn groups_boolean_text_with_parentheses() {
        let database = TestDatabase::fresh().await;
        let me = database.signed_in("ours", false).await;
        database.recipe(me.tenant_id, "Chicken Noodles", None, &[]).await;
        database.recipe(me.tenant_id, "Duck Noodles", Some("duck, peanuts"), &[]).await;
        database.recipe(me.tenant_id, "Chicken Rice", Some("rice"), &[]).await;
        database.recipe(me.tenant_id, "Beef Noodles", Some("beef"), &[]).await;
        let app = database.app();
        let token = Some(me.token.as_str());

        for (query, expected) in [
            // (chicken or duck) and noodle*
            ("%28chicken%20or%20duck%29%20and%20noodle%2A", vec!["Duck Noodles", "Chicken Noodles"]),
            // chicken or duck and noodle*: AND binds first
            ("chicken%20or%20duck%20and%20noodle%2A", vec!["Chicken Rice", "Duck Noodles", "Chicken Noodles"]),
            // noodle -peanuts, where one recipe has no ingredients at all
            ("noodle%20-peanuts", vec!["Beef Noodles", "Chicken Noodles"]),
            // not (chicken or duck)
            ("not%20%28chicken%20or%20duck%29", vec!["Beef Noodles"]),
            // half-typed
            ("%28duck%20or", vec!["Duck Noodles"]),
        ] {
            let (status, found) = get(&app, &format!("/search?q={query}"), token).await;
            assert_eq!(status, StatusCode::OK, "{query}");
            assert_eq!(titles(&found), expected, "{query}");
        }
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
