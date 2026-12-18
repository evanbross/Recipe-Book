use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use crate::claude::{ClaudeClient, ClaudeError};
use crate::claude_json::parse_json_reply;
use crate::tags::TagOut;

/// Only this much of the ingredients goes into the prompt (`ingredients[:1500]`, characters).
const INGREDIENTS_PROMPT_CHARS: usize = 1500;

// ai: claude-sonnet-5-5 | 2026-12-17
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SuggestedNewTag {
    pub name: String,
    pub category_name: Option<String>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Same fields and names as `TagSuggestResponse` in backend/app/schemas.py.
#[derive(Debug, Serialize, Default, PartialEq, Eq)]
pub struct TagSuggestResponse {
    pub existing_tag_ids: Vec<i64>,
    pub new_tags: Vec<SuggestedNewTag>,
}

#[derive(Debug)]
pub enum SuggestError {
    Claude(ClaudeError),
    /// The reply parsed, but isn't the object the prompt asked for.
    BadReply(String),
}

impl std::fmt::Display for SuggestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Claude(error) => error.fmt(formatter),
            Self::BadReply(detail) => write!(formatter, "unusable tag suggestion: {detail}"),
        }
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// The prompt of `suggest_tags` in backend/app/services/tagger.py, word for word.
/// `existing_tags` is the household's tags with their categories attached.
fn build_prompt(title: &str, description: Option<&str>, ingredients: Option<&str>, existing_tags: &[TagOut]) -> String {
    let mut by_category: BTreeMap<&str, Vec<&TagOut>> = BTreeMap::new();
    let mut uncategorized: Vec<&TagOut> = Vec::new();
    for tag in existing_tags {
        match tag.category_name() {
            Some(category) => by_category.entry(category).or_default().push(tag),
            None => uncategorized.push(tag),
        }
    }
    let list = |tags: &[&TagOut]| {
        tags.iter().map(|tag| format!("{} (id:{})", tag.name(), tag.id())).collect::<Vec<_>>().join(", ")
    };
    let mut tag_lines: Vec<String> =
        by_category.iter().map(|(category, tags)| format!("{category}: {}", list(tags))).collect();
    if !uncategorized.is_empty() {
        tag_lines.push(format!("Uncategorized: {}", list(&uncategorized)));
    }
    let existing_section = if tag_lines.is_empty() { "(none yet)".to_owned() } else { tag_lines.join("\n") };

    let mut recipe_lines = vec![format!("Title: {title}")];
    if let Some(description) = description.filter(|text| !text.is_empty()) {
        recipe_lines.push(format!("Description: {description}"));
    }
    if let Some(ingredients) = ingredients.filter(|text| !text.is_empty()) {
        let clipped: String = ingredients.chars().take(INGREDIENTS_PROMPT_CHARS).collect();
        recipe_lines.push(format!("Ingredients:\n{clipped}"));
    }

    format!(
        "You are a recipe tagging assistant. Suggest appropriate tags for the recipe below.\n\n\
         Existing tag categories and their tags:\n{existing_section}\n\n\
         Recipe:\n{recipe}\n\n\
         Return a JSON object with exactly these two fields:\n\
         {{\n\
         \x20 \"existing_tag_ids\": [integer IDs from the list above that apply],\n\
         \x20 \"new_tags\": [{{\"name\": \"Tag Name\", \"category_name\": \"Category or null\"}}]\n\
         }}\n\n\
         Rules:\n\
         - Only include existing tags that genuinely apply; do not over-tag.\n\
         - For new_tags, only suggest tags meaningfully absent from the existing list.\n\
         - Tag names use title case: capitalize major words, lowercase articles/conjunctions.\n\
         - Suggest 2 to 6 tags total across both lists.\n\
         - Return ONLY valid JSON \u{2014} no markdown fences, no explanation.",
        recipe = recipe_lines.join("\n"),
    )
}

/// An id as `int(i)` reads it: a whole number, or a string holding one.
fn as_id(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| number.as_f64().map(|float| float.trunc() as i64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Reads Claude's reply the way `suggest_tags` does: a JSON object whose `existing_tag_ids`
/// are integers and whose `new_tags` each have a `name`. Anything else is an error, and the
/// route turns every error into "no suggestions".
fn parse_reply(reply: &str) -> Result<TagSuggestResponse, SuggestError> {
    let bad = |detail: &str| SuggestError::BadReply(detail.to_owned());
    let data = parse_json_reply(reply).map_err(|error| SuggestError::BadReply(error.to_string()))?;
    let object = data.as_object().ok_or_else(|| bad("reply is not a JSON object"))?;

    let existing_tag_ids = match object.get("existing_tag_ids") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(ids)) => {
            ids.iter().map(|id| as_id(id).ok_or_else(|| bad("an existing tag id is not an integer"))).collect::<Result<_, _>>()?
        }
        Some(_) => return Err(bad("existing_tag_ids is not a list")),
    };
    let new_tags = match object.get("new_tags") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(tags)) => tags
            .iter()
            .map(|tag| {
                let name = tag.get("name").and_then(Value::as_str).ok_or_else(|| bad("a new tag has no name"))?;
                let category_name = match tag.get("category_name") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(category)) => Some(category.clone()),
                    Some(_) => return Err(bad("a new tag's category_name is not text")),
                };
                Ok(SuggestedNewTag { name: name.to_owned(), category_name })
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(bad("new_tags is not a list")),
    };
    Ok(TagSuggestResponse { existing_tag_ids, new_tags })
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// Asks Claude to suggest existing and new tags for a recipe. Any failure is an `Err`; the
/// route decides the fallback response.
pub async fn suggest_tags(
    claude: &ClaudeClient,
    title: &str,
    description: Option<&str>,
    ingredients: Option<&str>,
    existing_tags: &[TagOut],
) -> Result<TagSuggestResponse, SuggestError> {
    let prompt = build_prompt(title, description, ingredients, existing_tags);
    let reply = claude.request_text(Value::String(prompt)).await.map_err(SuggestError::Claude)?;
    parse_reply(&reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(id: i32, name: &str, category: Option<&str>) -> TagOut {
        TagOut::for_prompt_tests(id, name, category)
    }

    // The expected text is what the Python `suggest_tags` builds for the same inputs.
    #[test]
    fn builds_the_python_prompt_with_tags_grouped_by_sorted_category() {
        let tags = [
            tag(3, "Italian", Some("Cuisine")),
            tag(1, "Soup", None),
            tag(2, "Dinner", Some("Course")),
            tag(4, "French", Some("Cuisine")),
        ];

        let prompt = build_prompt("Minestrone", Some("A hearty soup"), Some("beans\ncarrots"), &tags);

        assert_eq!(
            prompt,
            "You are a recipe tagging assistant. Suggest appropriate tags for the recipe below.\n\n\
             Existing tag categories and their tags:\n\
             Course: Dinner (id:2)\n\
             Cuisine: Italian (id:3), French (id:4)\n\
             Uncategorized: Soup (id:1)\n\n\
             Recipe:\n\
             Title: Minestrone\nDescription: A hearty soup\nIngredients:\nbeans\ncarrots\n\n\
             Return a JSON object with exactly these two fields:\n\
             {\n  \"existing_tag_ids\": [integer IDs from the list above that apply],\n  \
             \"new_tags\": [{\"name\": \"Tag Name\", \"category_name\": \"Category or null\"}]\n}\n\n\
             Rules:\n\
             - Only include existing tags that genuinely apply; do not over-tag.\n\
             - For new_tags, only suggest tags meaningfully absent from the existing list.\n\
             - Tag names use title case: capitalize major words, lowercase articles/conjunctions.\n\
             - Suggest 2 to 6 tags total across both lists.\n\
             - Return ONLY valid JSON \u{2014} no markdown fences, no explanation."
        );
    }

    #[test]
    fn says_none_yet_leaves_out_empty_fields_and_clips_long_ingredients() {
        let prompt = build_prompt("Toast", Some(""), Some(&"é".repeat(2000)), &[]);

        assert!(prompt.contains("Existing tag categories and their tags:\n(none yet)\n\n"));
        assert!(prompt.contains("Recipe:\nTitle: Toast\nIngredients:\n"));
        assert!(!prompt.contains("Description:"));
        assert_eq!(prompt.matches('é').count(), 1500, "clipped by characters, not bytes");
    }

    #[test]
    fn reads_a_well_formed_reply_including_a_fenced_one() {
        let reply = "```json\n{\"existing_tag_ids\": [2, \"3\"], \"new_tags\": [{\"name\": \"Hearty\", \"category_name\": null}, {\"name\": \"Vegan\", \"category_name\": \"Diet\"}]}\n```";

        let parsed = parse_reply(reply).unwrap();

        assert_eq!(parsed.existing_tag_ids, [2, 3]);
        assert_eq!(
            parsed.new_tags,
            [
                SuggestedNewTag { name: "Hearty".to_owned(), category_name: None },
                SuggestedNewTag { name: "Vegan".to_owned(), category_name: Some("Diet".to_owned()) },
            ]
        );
        assert_eq!(parse_reply("{}").unwrap(), TagSuggestResponse::default());
    }

    #[test]
    fn refuses_replies_that_are_not_what_the_prompt_asked_for() {
        for reply in [
            "Sure! Here you go",
            "[1, 2]",
            r#"{"existing_tag_ids": "2"}"#,
            r#"{"existing_tag_ids": ["x"]}"#,
            r#"{"existing_tag_ids": [null]}"#,
            r#"{"new_tags": [{"category_name": "Diet"}]}"#,
            r#"{"new_tags": [{"name": "Vegan", "category_name": 5}]}"#,
            r#"{"new_tags": "Vegan"}"#,
        ] {
            assert!(parse_reply(reply).is_err(), "{reply}");
        }
    }
}
