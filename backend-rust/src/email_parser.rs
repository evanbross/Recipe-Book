//! Reading a recipe out of an email, or out of a page an email links to. Port of
//! `backend/app/services/recipe_email_parser.py`: the whole text goes to Claude with the
//! prompt below; the answer says whether there is a recipe and, if so, what it is.

use serde_json::Value;

use crate::claude::{ClaudeClient, ClaudeError};
use crate::claude_json::parse_json_reply;
use crate::extraction::{CaptureResult, PhotoRef};
use crate::page_parser::title_case;

/// How much of an email or page is sent (characters), as in Python.
const MAX_BODY_CHARS: usize = 40_000;

/// The scan runs over many emails, so it asks for the model's quickest setting.
const SCAN_EFFORT: &str = "low";

/// What Claude is asked to do with one email.
const PROMPT: &str = r#"You are a recipe extraction assistant. Analyze the provided email and:
1. Determine whether the email contains a recipe (must have at least ingredients AND instructions or steps).
2. If it does, extract the recipe details.

Respond with a single JSON object — no markdown, no explanation:

If the email contains a recipe:
{
  "has_recipe": true,
  "title": "Recipe name (use email subject as fallback if not in body)",
  "description": "Brief description or null",
  "ingredients": "Full ingredients list, one per line, or null",
  "instructions": "Step-by-step instructions, one step per line, or null",
  "servings": "e.g. 4 servings, or null",
  "prep_time": "e.g. 15 minutes, or null",
  "cook_time": "e.g. 30 minutes, or null",
  "notes": "The author's notes, comments and tips about this recipe (often at the end), word for word, one per line, or null",
  "main_photo": "Number of the [photo N] that best shows the finished dish, or null",
  "photos": [{"photo": 1, "step": "Number of the instruction line it shows (the first line is 1), or null"}]
}

The text marks pictures as [photo N]. List every picture of this recipe, its ingredients or
its steps. Leave out logos, buttons, portraits, advertising and pictures of other recipes.

If the email does NOT contain a recipe (it's a newsletter without recipe content,
a promotional email, a reminder, etc.):
{"has_recipe": false}

A recipe MUST have both ingredients and instructions/steps. Marketing copy that
mentions food without providing ingredients/instructions is NOT a recipe."#;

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

/// A string or null; anything else makes the reply unusable (pydantic's `Optional[str]`).
fn optional_text(data: &serde_json::Map<String, Value>, key: &str) -> Option<Option<String>> {
    match data.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(_) => None,
    }
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Claude's reply as a recipe, or `None` if it holds no usable one: not JSON, not an object,
/// `has_recipe` false, or a field of the wrong type. Shared by the email and page paths so
/// their parsing rules can't drift apart.
fn to_capture_result(reply: &str, fallback_title: &str, source: &str) -> Option<CaptureResult> {
    let parsed = match parse_json_reply(reply) {
        Ok(parsed) => parsed,
        Err(error) => {
            let shown: String = reply.chars().take(200).collect();
            tracing::warn!("Claude returned non-JSON for {source}: {error} — raw: {shown}");
            return None;
        }
    };
    let Value::Object(data) = parsed else { return None };
    if !data.get("has_recipe").is_some_and(is_truthy) {
        return None;
    }
    let title = match data.get("title") {
        Some(value) if is_truthy(value) => value.as_str().map(str::to_owned),
        _ => Some(fallback_title.to_owned()),
    };
    let result = (|| {
        Some(CaptureResult {
            title: title?,
            description: optional_text(&data, "description")?,
            ingredients: optional_text(&data, "ingredients")?,
            instructions: optional_text(&data, "instructions")?,
            servings: optional_text(&data, "servings")?,
            prep_time: optional_text(&data, "prep_time")?,
            cook_time: optional_text(&data, "cook_time")?,
            notes: optional_text(&data, "notes")?,
            photos: Vec::new(),
        })
    })();
    if result.is_none() {
        tracing::warn!("Failed to build a recipe for {source}: a field has the wrong type");
    }
    result
}

async fn request_extraction(claude: &ClaudeClient, user_content: &str) -> Result<String, ClaudeError> {
    claude.request_text_with_effort(Value::String(format!("{PROMPT}\n\n{user_content}")), Some(SCAN_EFFORT)).await
}

fn clip(text: &str) -> String {
    text.chars().take(MAX_BODY_CHARS).collect()
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// A recipe from a page's text, for emails that only carry "Get the recipe" links. `None` if
/// the page has no recipe. A Claude failure is an error, as in Python.
pub async fn parse_recipe_from_page(claude: &ClaudeClient, url: &str, page_text: &str) -> Result<Option<CaptureResult>, ClaudeError> {
    let content = format!("Source URL: {url}\n\n{}", clip(page_text));
    let reply = request_extraction(claude, &format!("Web page content:\n{content}")).await.inspect_err(|error| {
        tracing::warn!("Claude API error parsing linked page {url:?}: {error}");
    })?;
    // The last path segment, as words, when the reply names no title.
    let slug = url.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
    let words = title_case(&slug.replace(['-', '_'], " "));
    let fallback_title = if words.is_empty() { "Recipe" } else { words.as_str() };
    Ok(to_capture_result(&reply, fallback_title, &format!("page {url:?}")))
}

/// A JSON number, or a string holding one.
fn number(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value.as_i64().or_else(|| value.as_str()?.trim().parse().ok())
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// The pictures the reply names, by their `[photo N]` numbers, the main one first. Numbers
/// the email doesn't have are ignored.
fn chosen_photos(reply: &str, urls: &[String]) -> Vec<PhotoRef> {
    let Ok(data) = parse_json_reply(reply) else { return Vec::new() };
    let url_of = |value: Option<&Value>| urls.get(usize::try_from(number(value)?).ok()?.checked_sub(1)?);
    let mut photos: Vec<PhotoRef> = Vec::new();
    if let Some(url) = url_of(data.get("main_photo")) {
        photos.push(PhotoRef { url: url.clone(), step: None });
    }
    for entry in data.get("photos").and_then(Value::as_array).into_iter().flatten() {
        let Some(url) = url_of(entry.get("photo")) else { continue };
        let step = number(entry.get("step")).and_then(|step| i32::try_from(step).ok()).filter(|step| *step > 0);
        match photos.iter_mut().find(|photo| photo.url == *url) {
            Some(known) => known.step = known.step.or(step),
            None => photos.push(PhotoRef { url: url.clone(), step }),
        }
    }
    photos
}

/// What to ask about a recipe that is already saved.
const ANNOTATE_PROMPT: &str = r#"A recipe was saved from the email below. Find what was left out. Respond with a single JSON
object, no markdown:
{
  "notes": "The author's notes, comments and tips about this recipe (often at the end), word for word, one per line, or null",
  "main_photo": "Number of the [photo N] that best shows the finished dish, or null",
  "photos": [{"photo": 1, "step": "Number of the saved step it shows, or null"}]
}
The text marks pictures as [photo N]. List every picture of this recipe, its ingredients or
its steps. Leave out logos, buttons, portraits, advertising and pictures of other recipes."#;

// ai: claude-sonnet-5-6 | 2026-12-29
/// The notes and pictures an email has for a saved recipe. `steps` are its numbered steps,
/// `marked_body` the email text with `[photo N]` markers for `urls`.
pub async fn annotate_recipe(
    claude: &ClaudeClient,
    title: &str,
    steps: &str,
    marked_body: &str,
    urls: &[String],
) -> Result<(Option<String>, Vec<PhotoRef>), ClaudeError> {
    let content = format!("{ANNOTATE_PROMPT}\n\nSaved recipe: {title}\nSaved steps:\n{steps}\n\nEmail:\n{}", clip(marked_body));
    let reply = claude.request_text_with_effort(Value::String(content), Some(SCAN_EFFORT)).await?;
    let notes = parse_json_reply(&reply).ok().and_then(|data| data.get("notes")?.as_str().map(str::to_owned));
    Ok((notes.filter(|notes| !notes.trim().is_empty()), chosen_photos(&reply, urls)))
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// A recipe from an email's text, or `None` if the email has none. `photo_urls` are the
/// pictures `body` marks as `[photo N]`.
pub async fn parse_recipe_from_email(
    claude: &ClaudeClient,
    subject: &str,
    sender: &str,
    body: &str,
    photo_urls: &[String],
) -> Result<Option<CaptureResult>, ClaudeError> {
    let email_text = format!("From: {sender}\nSubject: {subject}\n\n{}", clip(body));
    let reply = request_extraction(claude, &format!("Email:\n{email_text}")).await.inspect_err(|error| {
        tracing::warn!("Claude API error parsing email {subject:?}: {error}");
    })?;
    let fallback_title = if subject.is_empty() { "Recipe from Email" } else { subject };
    Ok(to_capture_result(&reply, fallback_title, &format!("email {subject:?}"))
        .map(|result| CaptureResult { photos: chosen_photos(&reply, photo_urls), ..result }))
}

/// What a message with this reply would look like to Claude, for tests of what is sent.
#[cfg(test)]
pub fn recipe_reply(overrides: Value) -> Value {
    use serde_json::json;
    let mut reply = json!({
        "has_recipe": true,
        "title": "Pancakes",
        "description": "Fluffy",
        "ingredients": "flour\neggs",
        "instructions": "Mix.\nCook.",
        "servings": "4 servings",
        "prep_time": "10 minutes",
        "cook_time": "15 minutes",
    });
    for (key, value) in overrides.as_object().expect("an object") {
        reply[key] = value.clone();
    }
    reply
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::ClaudeConfig;
    use crate::test_support::fake_api;

    async fn claude_replying(text: &str) -> (ClaudeClient, crate::test_support::Seen) {
        let reply = json!({"content": [{"type": "text", "text": text}], "stop_reason": "end_turn"});
        let (url, seen) = fake_api(vec![(200, reply)]).await;
        let claude =
            ClaudeClient::new(&ClaudeConfig { api_key: "sk-test".to_owned(), model: "claude-test-model".to_owned(), base_url: url })
                .unwrap();
        (claude, seen)
    }

    fn sent(seen: &crate::test_support::Seen) -> (String, Value) {
        let seen = seen.lock().unwrap();
        let body = &seen[0].1;
        (body["messages"][0]["content"].as_str().unwrap().to_owned(), body.clone())
    }

    #[tokio::test]
    async fn an_email_with_a_recipe_gives_it_and_asks_at_low_effort() {
        let (claude, seen) = claude_replying(&recipe_reply(json!({})).to_string()).await;

        let result = parse_recipe_from_email(&claude, "Weekend brunch", "a@b.com", "body", &[]).await.unwrap().unwrap();

        assert_eq!(result.title, "Pancakes");
        assert_eq!(result.ingredients.as_deref(), Some("flour\neggs"));
        let (prompt, body) = sent(&seen);
        assert!(prompt.starts_with(PROMPT), "{prompt}");
        assert!(prompt.ends_with("Email:\nFrom: a@b.com\nSubject: Weekend brunch\n\nbody"), "{prompt}");
        assert_eq!(body["output_config"], json!({"effort": "low"}));
    }

    #[tokio::test]
    async fn an_email_without_a_recipe_gives_none() {
        let (claude, _) = claude_replying(r#"{"has_recipe": false}"#).await;

        assert!(parse_recipe_from_email(&claude, "Sale!", "a@b.com", "body", &[]).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_missing_or_empty_title_falls_back_to_the_subject_then_a_generic_one() {
        for (reply, subject, expected) in [
            (recipe_reply(json!({"title": null})), "Grandma's stew", "Grandma's stew"),
            (recipe_reply(json!({"title": ""})), "", "Recipe from Email"),
        ] {
            let (claude, _) = claude_replying(&reply.to_string()).await;

            let result = parse_recipe_from_email(&claude, subject, "a@b.com", "body", &[]).await.unwrap().unwrap();

            assert_eq!(result.title, expected);
        }
    }

    #[tokio::test]
    async fn a_reply_that_is_not_a_recipe_object_gives_none() {
        for reply in ["not json at all", "[1, 2, 3]", "\"just a string\"", ""] {
            let (claude, _) = claude_replying(reply).await;

            assert!(parse_recipe_from_email(&claude, "s", "a@b.com", "body", &[]).await.unwrap().is_none(), "{reply:?}");
        }
    }

    #[tokio::test]
    async fn a_field_of_the_wrong_type_gives_none() {
        for overrides in [json!({"servings": {"n": 4}}), json!({"ingredients": ["flour"]}), json!({"title": 7}), json!({"prep_time": 10})] {
            let (claude, _) = claude_replying(&recipe_reply(overrides.clone()).to_string()).await;

            assert!(parse_recipe_from_email(&claude, "s", "a@b.com", "body", &[]).await.unwrap().is_none(), "{overrides}");
        }
    }

    #[tokio::test]
    async fn only_the_first_forty_thousand_characters_of_the_body_are_sent() {
        let (claude, seen) = claude_replying(r#"{"has_recipe": false}"#).await;

        parse_recipe_from_email(&claude, "s", "a@b.com", &"~".repeat(50_000), &[]).await.unwrap();

        assert_eq!(sent(&seen).0.matches('~').count(), 40_000);
    }

    #[tokio::test]
    async fn a_claude_failure_is_an_error_not_no_recipe() {
        let (url, _) = fake_api(vec![(401, json!({"type": "error", "error": {"message": "bad key"}}))]).await;
        let claude = ClaudeClient::new(&ClaudeConfig { api_key: "x".to_owned(), model: "m".to_owned(), base_url: url }).unwrap();

        assert!(parse_recipe_from_email(&claude, "s", "a@b.com", "body", &[]).await.is_err());
        assert!(parse_recipe_from_page(&claude, "https://a.com/x", "text").await.is_err());
    }

    #[tokio::test]
    async fn a_page_without_a_title_is_named_after_its_url_and_the_source_is_sent() {
        let (claude, seen) = claude_replying(&recipe_reply(json!({"title": null})).to_string()).await;

        let result = parse_recipe_from_page(&claude, "https://a.com/recipes/spicy_tofu-bowl/", "page text").await.unwrap().unwrap();

        assert_eq!(result.title, "Spicy Tofu Bowl");
        assert!(sent(&seen).0.ends_with("Web page content:\nSource URL: https://a.com/recipes/spicy_tofu-bowl/\n\npage text"));
    }

    #[tokio::test]
    async fn a_fenced_reply_is_read_and_a_page_without_a_recipe_gives_none() {
        let (claude, _) = claude_replying(&format!("```json\n{}\n```", recipe_reply(json!({})))).await;
        assert_eq!(parse_recipe_from_page(&claude, "https://a.com/r/1", "t").await.unwrap().unwrap().title, "Pancakes");

        let (claude, _) = claude_replying(r#"{"has_recipe": false}"#).await;
        assert!(parse_recipe_from_page(&claude, "https://a.com/x", "t").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_url_with_no_usable_last_segment_falls_back_to_recipe() {
        let (claude, _) = claude_replying(&recipe_reply(json!({"title": null})).to_string()).await;

        let result = parse_recipe_from_page(&claude, "", "t").await.unwrap().unwrap();

        assert_eq!(result.title, "Recipe");
    }
}

#[cfg(test)]
mod photo_tests {
    use super::*;

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[test]
    fn pictures_are_taken_by_number_main_first_and_marked_where_they_appear() {
        let urls: Vec<String> = ["https://x.test/a.jpg", "https://x.test/b.jpg"].map(str::to_owned).to_vec();
        let reply = r#"{"main_photo": "2", "photos": [{"photo": 1, "step": 3}, {"photo": 2, "step": null}, {"photo": 9}]}"#;

        assert_eq!(
            chosen_photos(reply, &urls),
            [PhotoRef { url: urls[1].clone(), step: None }, PhotoRef { url: urls[0].clone(), step: Some(3) },]
        );
        let html = r#"<p>Mix.</p><img src="https://x.test/b.jpg"><p>Notes</p><img src="https://x.test/logo.png">"#;
        let text = crate::gmail::html_to_marked_text(html, &urls);
        assert!(text.find("Mix.") < text.find("[photo 2]") && text.find("[photo 2]") < text.find("Notes"), "{text}");
        assert!(!text.contains("logo"), "{text}");
    }
}
