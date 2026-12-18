use serde_json::Value;

// ai: claude-sonnet-5-5 | 2026-12-17
/// Port of `parse_json_reply` in backend/app/services/claude_json.py: strips an optional
/// ```json / ``` code fence from a Claude reply and parses it. Prompts ask for bare JSON,
/// but models sometimes wrap it in a fence anyway.
pub fn parse_json_reply(text: &str) -> Result<Value, serde_json::Error> {
    // Sequential, like the Python's chained removeprefix: a "```json" prefix is removed and
    // then a bare "```" is looked for again.
    let clean = text.trim();
    let clean = clean.strip_prefix("```json").unwrap_or(clean);
    let clean = clean.strip_prefix("```").unwrap_or(clean);
    let clean = clean.strip_suffix("```").unwrap_or(clean).trim();
    serde_json::from_str(clean)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_bare_and_fenced_replies() {
        let expected = json!({"a": [1, 2]});
        for reply in [
            r#"{"a": [1, 2]}"#,
            "  {\"a\": [1, 2]}\n",
            "```json\n{\"a\": [1, 2]}\n```",
            "```\n{\"a\": [1, 2]}\n```",
            "```json{\"a\": [1, 2]}```",
        ] {
            assert_eq!(parse_json_reply(reply).unwrap(), expected, "{reply:?}");
        }
    }

    #[test]
    fn refuses_text_that_is_not_json() {
        assert!(parse_json_reply("Sure! Here are some tags").is_err());
        assert!(parse_json_reply("").is_err());
    }
}
