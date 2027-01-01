//! Getting a recipe out of a page or a photo. Port of `backend/app/services/vision.py`: a
//! page's JSON-LD is used as is when it is complete; otherwise (and for images) Claude reads
//! the content and answers with a JSON object.

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use regex::Regex;
use serde_json::{Value, json};

use crate::claude::{ClaudeClient, ClaudeError};
use crate::claude_json::parse_json_reply;
use crate::page_parser;
use crate::rich_text;

/// What Claude is asked to do with a page or a photo.
const EXTRACTION_PROMPT: &str = r#"You are a recipe extraction assistant. Extract the recipe from the provided content and return
a JSON object with exactly these fields (use null for any field you cannot find):

{
  "title": "Recipe name",
  "description": "Brief description or notes",
  "ingredients": "Full ingredients list, one per line",
  "instructions": "Step-by-step instructions, one step per line",
  "servings": "e.g. 4 servings",
  "prep_time": "e.g. 15 minutes",
  "cook_time": "e.g. 30 minutes",
  "notes": "The author's notes, comments and tips about the recipe, word for word, one per line"
}

Return ONLY the JSON object. No markdown, no explanation, no extra text."#;

/// How much page text Claude is sent (characters), as in Python.
const MAX_PAGE_CHARS: usize = 8000;
const UNTITLED: &str = "Untitled Recipe";

// ai: claude-sonnet-5-5 | 2026-12-18
/// A recipe as read from a page or photo (`CaptureResult` in schemas.py).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CaptureResult {
    pub title: String,
    pub description: Option<String>,
    pub ingredients: Option<String>,
    pub instructions: Option<String>,
    pub servings: Option<String>,
    pub prep_time: Option<String>,
    pub cook_time: Option<String>,
    /// The source's own notes and tips.
    pub notes: Option<String>,
    /// Pictures of the recipe at the source, the main one first.
    pub photos: Vec<PhotoRef>,
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// A picture at the source, and the instruction step (from 1) it shows, if any.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PhotoRef {
    pub url: String,
    pub step: Option<i32>,
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Why no recipe came out of Claude's answer. Messages are for the log, not the client.
#[derive(Debug)]
pub enum ExtractionError {
    Claude(ClaudeError),
    /// Claude answered, but not with the JSON object the prompt asked for.
    Unusable(String),
}

impl fmt::Display for ExtractionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Claude(error) => error.fmt(formatter),
            Self::Unusable(reason) => write!(formatter, "unusable reply from Claude: {reason}"),
        }
    }
}

impl std::error::Error for ExtractionError {}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// `str(value)` for a JSON scalar, as Python prints it.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        other => other.to_string(),
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// `PT1H30M` as "1 hour 30 minutes". Anything that isn't an ISO duration is kept as written.
fn parse_iso_duration(value: Option<&Value>) -> Option<String> {
    let value = value.filter(|value| is_truthy(value))?;
    let text = python_str(value).trim().to_owned();
    let pattern = Regex::new(r"^P(?:(\d+)D)?T(?:(\d+)H)?(?:(\d+)M)?(?:(\d+)S)?$").expect("constant pattern");
    let Some(captures) = pattern.captures(&text) else {
        return Some(text);
    };
    let units = [("day", 1), ("hour", 2), ("minute", 3), ("second", 4)];
    let parts: Vec<String> = units
        .iter()
        .filter_map(|(unit, group)| {
            let amount = captures.get(*group)?.as_str();
            let plural = if amount.parse::<u64>().ok() == Some(1) { "" } else { "s" };
            Some(format!("{amount} {unit}{plural}"))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn jsonld_ingredients(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(rich_text::plain(text.trim())).filter(|text| !text.is_empty()),
        Value::Array(items) => {
            Some(items.iter().map(|item| rich_text::line(&python_str(item))).collect::<Vec<_>>().join("\n")).filter(|text| !text.is_empty())
        }
        _ => None,
    }
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// Steps numbered by their position among all items, as in Python, even ones that give no text.
/// A section (`HowToSection`) becomes a heading line ending in ":" followed by its own steps,
/// numbered from 1.
fn instruction_lines(items: &[Value]) -> Vec<String> {
    let mut lines = Vec::new();
    for (index, step) in items.iter().enumerate() {
        let number = index + 1;
        let text_of = |fields: &serde_json::Map<String, Value>, key: &str| fields.get(key).filter(|value| is_truthy(value)).map(python_str);
        match step {
            Value::String(text) => lines.push(format!("{number}. {}", rich_text::line(text))),
            Value::Object(fields) => {
                match fields.get("itemListElement").and_then(Value::as_array).filter(|children| !children.is_empty()) {
                    Some(children) => {
                        let name = rich_text::line(&text_of(fields, "name").unwrap_or_default());
                        let heading = name.trim().trim_end_matches([':', '.', ' ']);
                        if !heading.is_empty() {
                            lines.push(format!("{heading}:"));
                        }
                        lines.extend(instruction_lines(children));
                    }
                    None => {
                        let text = text_of(fields, "text").or_else(|| text_of(fields, "name")).unwrap_or_default();
                        lines.push(format!("{number}. {}", rich_text::line(&text)));
                    }
                }
            }
            _ => {}
        }
    }
    lines
}

fn jsonld_instructions(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(rich_text::plain(text.trim())).filter(|text| !text.is_empty()),
        Value::Array(items) => Some(instruction_lines(items).join("\n")).filter(|text| !text.is_empty()),
        _ => None,
    }
}

// ai: claude-sonnet-5-6 | 2026-12-28
/// What the reader made of a page's steps before it looked inside sections (see `repair`).
pub fn flat_instructions(recipe: &Value) -> Option<String> {
    let mut steps = recipe.get("recipeInstructions")?.clone();
    for step in steps.as_array_mut().into_iter().flatten() {
        if let Some(fields) = step.as_object_mut() {
            fields.remove("itemListElement");
        }
    }
    jsonld_instructions(Some(&steps))
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// The pictures JSON-LD steps carry. Steps are counted as the recipe page lists them: every
/// line `instruction_lines` gives except the section headings.
fn step_photos(value: Option<&Value>) -> Vec<PhotoRef> {
    fn walk(items: &[Value], step: &mut i32, found: &mut Vec<PhotoRef>) {
        for item in items {
            if let Some(children) = item.get("itemListElement").and_then(Value::as_array).filter(|children| !children.is_empty()) {
                walk(children, step, found);
            } else if item.is_string() || item.is_object() {
                *step += 1;
                if let Some(url) = page_parser::extract_jsonld_image_url(item) {
                    found.push(PhotoRef { url, step: Some(*step) });
                }
            }
        }
    }
    let mut found = Vec::new();
    if let Some(Value::Array(items)) = value {
        walk(items, &mut 0, &mut found);
    }
    found
}

fn jsonld_servings(value: Option<&Value>) -> Option<String> {
    let value = value.filter(|value| is_truthy(value))?;
    match value {
        Value::Array(items) => items.first().map(|item| rich_text::line(&python_str(item))),
        other => Some(rich_text::line(python_str(other).trim())).filter(|text| !text.is_empty()),
    }
}

fn text_field(recipe: &Value, key: &str) -> Option<String> {
    recipe.get(key).and_then(Value::as_str).map(str::to_owned)
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// A recipe straight from a JSON-LD Recipe: no Claude call, the structured data is
/// authoritative.
pub fn extract_from_jsonld(recipe: &Value) -> CaptureResult {
    let name = recipe.get("name").and_then(Value::as_str).unwrap_or("unknown");
    tracing::info!("[extraction] Extracting from JSON-LD: {name}");
    CaptureResult {
        title: text_field(recipe, "name")
            .map(|name| rich_text::line(&name))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| UNTITLED.to_owned()),
        description: text_field(recipe, "description").map(|text| rich_text::marked(&text)), // ai: claude-sonnet-5-6 | 2027-01-01
        ingredients: jsonld_ingredients(recipe.get("recipeIngredient")),
        instructions: jsonld_instructions(recipe.get("recipeInstructions")),
        servings: jsonld_servings(recipe.get("recipeYield")),
        prep_time: parse_iso_duration(recipe.get("prepTime")),
        cook_time: parse_iso_duration(recipe.get("cookTime")),
        notes: None,
        photos: step_photos(recipe.get("recipeInstructions")),
    }
}

/// An optional text field of Claude's answer: absent or null is `None`; anything but a
/// string is refused (pydantic's `Optional[str]` takes no numbers or lists).
fn optional_text(data: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, ExtractionError> {
    match data.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(ExtractionError::Unusable(format!("'{key}' is not text"))),
    }
}

// ai: claude-sonnet-5-5 | 2026-12-18
fn parse_claude_response(reply: &str) -> Result<CaptureResult, ExtractionError> {
    let parsed = parse_json_reply(reply).map_err(|error| ExtractionError::Unusable(error.to_string()))?;
    let Value::Object(data) = parsed else {
        return Err(ExtractionError::Unusable("the reply is not a JSON object".to_owned()));
    };
    let title = match data.get("title") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(value) if is_truthy(value) => return Err(ExtractionError::Unusable("'title' is not text".to_owned())),
        _ => UNTITLED.to_owned(),
    };
    Ok(CaptureResult {
        title,
        description: optional_text(&data, "description")?,
        ingredients: optional_text(&data, "ingredients")?,
        instructions: optional_text(&data, "instructions")?,
        servings: optional_text(&data, "servings")?,
        prep_time: optional_text(&data, "prep_time")?,
        cook_time: optional_text(&data, "cook_time")?,
        notes: optional_text(&data, "notes")?,
        photos: Vec::new(),
    })
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Reads a recipe from a photo or scan: the image goes to Claude directly.
pub async fn extract_from_image(claude: &ClaudeClient, image: &[u8], media_type: &str) -> Result<CaptureResult, ExtractionError> {
    tracing::info!("[extraction] Calling Claude vision for image ({media_type}, {} bytes)", image.len());
    let content = json!([
        {"type": "image", "source": {"type": "base64", "media_type": media_type, "data": STANDARD.encode(image)}},
        {"type": "text", "text": EXTRACTION_PROMPT},
    ]);
    let reply = claude.request_text(content).await.map_err(ExtractionError::Claude)?;
    let result = parse_claude_response(&reply)?;
    tracing::info!("[extraction] Claude vision extraction successful: {}", result.title);
    Ok(result)
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Reads a recipe from a PDF: the document goes to Claude directly, which reads its text and
/// its page images alike (so a scanned recipe card works too).
pub async fn extract_from_pdf(claude: &ClaudeClient, pdf: &[u8]) -> Result<CaptureResult, ExtractionError> {
    tracing::info!("[extraction] Calling Claude for a PDF ({} bytes)", pdf.len());
    let content = json!([
        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": STANDARD.encode(pdf)}},
        {"type": "text", "text": EXTRACTION_PROMPT},
    ]);
    let reply = claude.request_text(content).await.map_err(ExtractionError::Claude)?;
    let result = parse_claude_response(&reply)?;
    tracing::info!("[extraction] Claude PDF extraction successful: {}", result.title);
    Ok(result)
}

// ai: claude-sonnet-5-5 | 2026-12-18
/// Reads a recipe from a page's text (its first 8000 characters).
pub async fn extract_from_text(claude: &ClaudeClient, page_text: &str) -> Result<CaptureResult, ExtractionError> {
    tracing::info!("[extraction] Calling Claude text extraction ({} chars)", page_text.chars().count());
    let clipped: String = page_text.chars().take(MAX_PAGE_CHARS).collect();
    let reply = claude
        .request_text(Value::String(format!("{EXTRACTION_PROMPT}\n\nContent to extract from:\n\n{clipped}")))
        .await
        .map_err(ExtractionError::Claude)?;
    let result = parse_claude_response(&reply)?;
    tracing::info!("[extraction] Claude text extraction successful: {}", result.title);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{claude_at, fake_api};

    fn answer(text: &str) -> (u16, Value) {
        (200, json!({"content": [{"type": "text", "text": text}], "stop_reason": "end_turn"}))
    }

    #[test]
    fn durations_read_like_the_python_ones() {
        let parse = |value: Value| parse_iso_duration(Some(&value));

        assert_eq!(parse(json!("PT1H30M")).as_deref(), Some("1 hour 30 minutes"));
        assert_eq!(parse(json!("PT45M")).as_deref(), Some("45 minutes"));
        assert_eq!(parse(json!("P1DT2H")).as_deref(), Some("1 day 2 hours"));
        assert_eq!(parse(json!("PT1S")).as_deref(), Some("1 second"));
        assert_eq!(parse(json!("PT0M")).as_deref(), Some("0 minutes"));
        assert_eq!(parse(json!("PT")).as_deref(), None, "a duration with no parts");
        assert_eq!(parse(json!("  about 30 minutes ")).as_deref(), Some("about 30 minutes"));
        assert_eq!(parse(json!("P1D")).as_deref(), Some("P1D"), "no T: not matched, kept as written");
        assert_eq!(parse(json!("")).as_deref(), None);
        assert_eq!(parse_iso_duration(None), None);
    }

    #[test]
    fn json_ld_becomes_a_recipe_the_way_python_builds_it() {
        let recipe = json!({
            "name": "Pie",
            "description": "Good",
            "recipeIngredient": ["2 cups flour", "1 cup sugar"],
            "recipeInstructions": [
                "Mix.",
                {"@type": "HowToStep", "text": "Bake."},
                {"@type": "HowToSection", "name": "Serve"},
                42,
                {"@type": "HowToStep"}
            ],
            "recipeYield": ["8", "8 servings"],
            "prepTime": "PT15M",
            "cookTime": "PT1H",
        });

        let result = extract_from_jsonld(&recipe);

        assert_eq!(result.title, "Pie");
        assert_eq!(result.ingredients.as_deref(), Some("2 cups flour\n1 cup sugar"));
        assert_eq!(
            result.instructions.as_deref(),
            Some("1. Mix.\n2. Bake.\n3. Serve\n5. "),
            "numbered by position; a non-step is skipped, an empty one kept"
        );
        assert_eq!(
            (result.servings.as_deref(), result.prep_time.as_deref(), result.cook_time.as_deref()),
            (Some("8"), Some("15 minutes"), Some("1 hour"))
        );
    }

    #[test]
    fn json_ld_with_missing_or_odd_fields_does_not_fail() {
        let sparse = extract_from_jsonld(&json!({"@type": "Recipe"}));
        assert_eq!(
            sparse,
            CaptureResult {
                title: "Untitled Recipe".to_owned(),
                description: None,
                ingredients: None,
                instructions: None,
                servings: None,
                prep_time: None,
                cook_time: None,
                ..CaptureResult::default()
            }
        );

        let odd = extract_from_jsonld(
            &json!({"name": 7, "recipeIngredient": 3, "recipeInstructions": {"text": "x"}, "recipeYield": 4, "description": ["a"]}),
        );
        assert_eq!(
            (odd.title.as_str(), odd.ingredients, odd.instructions, odd.servings.as_deref(), odd.description),
            ("Untitled Recipe", None, None, Some("4"), None)
        );

        let strings = extract_from_jsonld(
            &json!({"name": "A", "recipeIngredient": "  a\nb ", "recipeInstructions": " do it ", "recipeYield": " 6 servings "}),
        );
        assert_eq!(
            (strings.ingredients.as_deref(), strings.instructions.as_deref(), strings.servings.as_deref()),
            (Some("a\nb"), Some("do it"), Some("6 servings"))
        );
    }

    #[test]
    fn reads_claudes_answer_and_refuses_one_that_is_not_a_recipe_object() {
        let ok = parse_claude_response("```json\n{\"title\": \"Soup\", \"ingredients\": \"water\", \"servings\": null, \"extra\": 1}\n```")
            .unwrap();
        assert_eq!((ok.title.as_str(), ok.ingredients.as_deref(), ok.servings), ("Soup", Some("water"), None));
        assert_eq!(parse_claude_response(r#"{"title": null}"#).unwrap().title, "Untitled Recipe");
        assert_eq!(parse_claude_response("{}").unwrap().title, "Untitled Recipe");

        for bad in [
            "Sorry, no recipe here.",
            "[1, 2]",
            r#"{"title": ["a"]}"#,
            r#"{"title": "x", "servings": 4}"#,
            r#"{"title": "x", "ingredients": ["a"]}"#,
            "",
        ] {
            assert!(matches!(parse_claude_response(bad), Err(ExtractionError::Unusable(_))), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn sends_page_text_clipped_to_8000_characters_after_the_prompt() {
        let (base_url, seen) = fake_api(vec![answer(r#"{"title": "Soup"}"#)]).await;
        let page = "é".repeat(9000);

        let result = extract_from_text(&claude_at(&base_url), &page).await.unwrap();

        assert_eq!(result.title, "Soup");
        let sent = seen.lock().unwrap()[0].1["messages"][0]["content"].as_str().unwrap().to_owned();
        assert!(sent.starts_with(EXTRACTION_PROMPT));
        assert!(sent.contains("\n\nContent to extract from:\n\n"));
        assert_eq!(sent.matches('é').count(), 8000);
    }

    #[tokio::test]
    async fn sends_an_image_as_a_base64_block_before_the_prompt() {
        let (base_url, seen) = fake_api(vec![answer(r#"{"title": "Photo pie"}"#)]).await;

        let result = extract_from_image(&claude_at(&base_url), &[1, 2, 3, 255], "image/png").await.unwrap();

        assert_eq!(result.title, "Photo pie");
        let content = seen.lock().unwrap()[0].1["messages"][0]["content"].clone();
        assert_eq!(content[0], json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AQID/w=="}}));
        assert_eq!(content[1], json!({"type": "text", "text": EXTRACTION_PROMPT}));
    }

    #[tokio::test]
    async fn a_claude_failure_is_reported_as_one() {
        let (base_url, _) = fake_api(vec![(401, json!({"error": {"message": "bad key"}}))]).await;

        let error = extract_from_text(&claude_at(&base_url), "text").await.unwrap_err();

        assert!(matches!(error, ExtractionError::Claude(ClaudeError::Api { status: 401, .. })), "{error}");
    }
}

#[cfg(test)]
mod photo_tests {
    use serde_json::json;

    use super::*;

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[test]
    fn step_pictures_are_numbered_like_the_listed_steps() {
        let recipe = json!({"recipeInstructions": [
            {"@type": "HowToSection", "name": "Mix", "itemListElement": [{"text": "Combine."}, {"text": "Rest.", "image": "/rest.jpg"}]},
            {"@type": "HowToStep", "text": "Smoke.", "image": {"url": "https://x.test/smoke.jpg"}},
        ]});

        let photos = extract_from_jsonld(&recipe).photos;

        assert_eq!(
            photos,
            [
                PhotoRef { url: "/rest.jpg".to_owned(), step: Some(2) },
                PhotoRef { url: "https://x.test/smoke.jpg".to_owned(), step: Some(3) },
            ]
        );
    }
}
