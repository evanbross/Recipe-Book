use std::fmt;
use std::time::Duration;

use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::ClaudeConfig;

/// The API version the app was built against, so responses have the shape the app already
/// handles. (The API has newer versions; moving to one is a separate, tested change.)
const API_VERSION: &str = "2023-06-01";
/// Server-side refusal fallback: if a safety classifier declines, the API re-runs the same
/// request on a fallback model it picks by refusal category, inside the same call.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Non-streaming ceiling, as in `services/claude_client.py`: thinking tokens count toward
/// `max_tokens`, so a tight cap could cut a JSON reply off mid-way.
const MAX_TOKENS: u32 = 16_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A whole call, thinking included. The Python SDK's default is ten minutes; a recipe
/// extraction that takes five has failed in practice.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
/// Retries after the first attempt, for the failures where trying again can help (the Python
/// SDK's default is the same). Worst case: (1 + RETRIES) x REQUEST_TIMEOUT plus backoff.
const RETRIES: u32 = 2;
const BACKOFF_BASE: Duration = Duration::from_millis(500);
const BACKOFF_MAX: Duration = Duration::from_secs(8);

// ai: claude-sonnet-5-5 | 2026-12-17
/// Why a call to Claude gave no answer. Messages are safe to log (never the key).
#[derive(Debug)]
pub enum ClaudeError {
    /// Claude (and its fallback) declined the request; there is no answer text.
    Refused(Option<String>),
    /// The API answered with an error status.
    Api { status: u16, detail: String },
    /// The request never got an answer (connection, timeout, TLS).
    Transport(String),
    /// The answer wasn't the shape the API documents.
    Malformed(String),
}

impl fmt::Display for ClaudeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(category) => write!(formatter, "Claude declined the request (category: {category:?})"),
            Self::Api { status, detail } => write!(formatter, "Claude API error {status}: {detail}"),
            Self::Transport(detail) => write!(formatter, "could not reach the Claude API: {detail}"),
            Self::Malformed(detail) => write!(formatter, "unexpected reply from the Claude API: {detail}"),
        }
    }
}

impl std::error::Error for ClaudeError {}

#[derive(Deserialize)]
struct Reply {
    #[serde(default)]
    content: Vec<ReplyBlock>,
    stop_reason: Option<String>,
    stop_details: Option<StopDetails>,
}

#[derive(Deserialize)]
struct ReplyBlock {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
}

#[derive(Deserialize)]
struct StopDetails {
    category: Option<String>,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: Option<ErrorInner>,
}

#[derive(Deserialize)]
struct ErrorInner {
    message: Option<String>,
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// The one place this app calls Claude (port of `services/claude_client.py`): every service
/// sends its prompt through `request_text`, so the model, refusal fallback and reply
/// handling are defined once. There is no Rust SDK, so this is the documented HTTP API.
#[derive(Clone)]
pub struct ClaudeClient {
    http: reqwest::Client,
    api_key: String,
    model: String,
    scan_model: String,
    base_url: String,
}

impl ClaudeClient {
    pub fn new(config: &ClaudeConfig) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT).timeout(REQUEST_TIMEOUT).build()?;
        Ok(Self {
            http,
            api_key: config.api_key.clone(),
            model: config.model.clone(),
            scan_model: config.scan_model.clone(),
            base_url: config.base_url.trim_end_matches('/').to_owned(),
        })
    }

    /// Sends one user message (a string, or a list of content blocks such as images) and
    /// returns the reply's text. Thinking blocks are skipped; text blocks are joined.
    pub async fn request_text(&self, content: Value) -> Result<String, ClaudeError> {
        self.request_text_with_effort(content, None).await
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    /// `request_text` with an `effort` ("low" ... "max") that trades thinking depth for speed
    /// and cost; `None` keeps the model's default. Bulk callers such as the email scan pass "low".
    pub async fn request_text_with_effort(&self, content: Value, effort: Option<&str>) -> Result<String, ClaudeError> {
        self.request(&self.model, content, effort).await
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    /// For the email scan, which reads many messages and only has to pick a recipe out of
    /// each: the cheaper scan model, at its quickest setting.
    pub async fn request_scan_text(&self, content: Value) -> Result<String, ClaudeError> {
        self.request(&self.scan_model, content, Some("low")).await
    }

    async fn request(&self, model: &str, content: Value, effort: Option<&str>) -> Result<String, ClaudeError> {
        let mut body = json!({
            "model": model,
            "max_tokens": MAX_TOKENS,
            "messages": [{"role": "user", "content": content}],
        });
        // Haiku models aren't among those the API offers server-side fallback for.
        if !model.starts_with("claude-haiku") {
            body["fallbacks"] = json!("default");
        }
        if let Some(effort) = effort {
            body["output_config"] = json!({"effort": effort});
        }
        let reply = self.send_with_retries(&body).await?;

        if reply.stop_reason.as_deref() == Some("refusal") {
            return Err(ClaudeError::Refused(reply.stop_details.and_then(|details| details.category)));
        }
        if reply.stop_reason.as_deref() == Some("max_tokens") {
            tracing::warn!("Claude reply hit max_tokens ({MAX_TOKENS}); it is likely truncated");
        }
        Ok(reply.content.into_iter().filter(|block| block.kind == "text").filter_map(|block| block.text).collect())
    }

    async fn send_with_retries(&self, body: &Value) -> Result<Reply, ClaudeError> {
        let mut attempt = 0;
        loop {
            let outcome = self.send_once(body).await;
            let retry_after = match &outcome {
                Err(error) if attempt < RETRIES => retry_delay(error, attempt),
                _ => None,
            };
            match retry_after {
                Some(delay) => {
                    tracing::warn!("Claude call failed, retrying in {delay:?}: {}", outcome.err().expect("an error"));
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                None => return outcome,
            }
        }
    }

    async fn send_once(&self, body: &Value) -> Result<Reply, ClaudeError> {
        let response = self
            .http
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", API_VERSION)
            .header("anthropic-beta", FALLBACK_BETA)
            .json(body)
            .send()
            .await
            .map_err(|error| ClaudeError::Transport(error.without_url().to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            let detail = serde_json::from_str::<ErrorBody>(&text)
                .ok()
                .and_then(|body| body.error)
                .and_then(|error| error.message)
                .unwrap_or_else(|| text.chars().take(200).collect());
            return Err(ClaudeError::Api { status: status.as_u16(), detail });
        }
        response.json::<Reply>().await.map_err(|error| ClaudeError::Malformed(error.without_url().to_string()))
    }
}

/// How long to wait before trying again, or `None` if trying again can't help: rate limits,
/// overload and server errors (and a request that never got through) can pass; a 400, 401 or
/// 403 will fail the same way every time.
fn retry_delay(error: &ClaudeError, attempt: u32) -> Option<Duration> {
    let worth_retrying = match error {
        ClaudeError::Transport(_) => true,
        ClaudeError::Api { status, .. } => {
            matches!(StatusCode::from_u16(*status), Ok(code) if code == StatusCode::TOO_MANY_REQUESTS
                || code == StatusCode::REQUEST_TIMEOUT || code == StatusCode::CONFLICT || code.is_server_error())
        }
        ClaudeError::Refused(_) | ClaudeError::Malformed(_) => false,
    };
    worth_retrying.then(|| (BACKOFF_BASE * 2u32.pow(attempt)).min(BACKOFF_MAX))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::fake_api;

    fn client(base_url: &str) -> ClaudeClient {
        ClaudeClient::new(&ClaudeConfig {
            api_key: "sk-test".to_owned(),
            model: "claude-test-model".to_owned(),
            scan_model: "claude-haiku-test".to_owned(),
            base_url: base_url.to_owned(),
        })
        .unwrap()
    }

    fn ok(text: &str) -> (u16, Value) {
        (200, json!({"content": [{"type": "text", "text": text}], "stop_reason": "end_turn"}))
    }

    #[tokio::test]
    async fn sends_the_documented_request_and_joins_only_the_text_blocks() {
        let reply = json!({
            "content": [
                {"type": "thinking", "thinking": "hmm"},
                {"type": "text", "text": "Hello, "},
                {"type": "text", "text": "world"}
            ],
            "stop_reason": "end_turn"
        });
        let (url, seen) = fake_api(vec![(200, reply)]).await;

        let text = client(&url).request_text(json!("Say hi")).await.unwrap();

        assert_eq!(text, "Hello, world");
        let seen = seen.lock().unwrap();
        let (headers, body) = &seen[0];
        assert_eq!(headers["x-api-key"], "sk-test");
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert_eq!(headers["anthropic-beta"], "server-side-fallback-2026-07-01");
        assert_eq!(
            *body,
            json!({
                "model": "claude-test-model",
                "max_tokens": 16000,
                "fallbacks": "default",
                "messages": [{"role": "user", "content": "Say hi"}]
            })
        );
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[tokio::test]
    async fn a_scan_request_uses_the_scan_model_at_low_effort_without_fallbacks_for_haiku() {
        let (url, seen) = fake_api(vec![ok("a")]).await;

        client(&url).request_scan_text(json!("hi")).await.unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].1["model"], "claude-haiku-test");
        assert_eq!(seen[0].1["output_config"], json!({"effort": "low"}));
        assert!(seen[0].1.get("fallbacks").is_none());
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[tokio::test]
    async fn an_effort_is_sent_as_output_config_and_left_out_when_none_is_given() {
        let (url, seen) = fake_api(vec![ok("a"), ok("b")]).await;
        let claude = client(&url);

        claude.request_text_with_effort(json!("hi"), Some("low")).await.unwrap();
        claude.request_text(json!("hi")).await.unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].1["output_config"], json!({"effort": "low"}));
        assert!(seen[1].1.get("output_config").is_none());
    }

    #[tokio::test]
    async fn a_refusal_is_an_error_with_its_category_not_empty_text() {
        let reply = json!({"content": [], "stop_reason": "refusal", "stop_details": {"type": "refusal", "category": "cyber"}});
        let (url, _) = fake_api(vec![(200, reply)]).await;

        let error = client(&url).request_text(json!("hi")).await.unwrap_err();

        assert!(matches!(error, ClaudeError::Refused(Some(ref category)) if category == "cyber"), "{error}");
    }

    #[tokio::test]
    async fn retries_a_rate_limit_then_succeeds() {
        let limited = (429, json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}}));
        let (url, seen) = fake_api(vec![limited, ok("fine")]).await;

        let text = client(&url).request_text(json!("hi")).await.unwrap();

        assert_eq!(text, "fine");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn gives_up_after_the_retries_and_does_not_retry_a_bad_key() {
        let down = (529, json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}));
        let (url, seen) = fake_api(vec![down]).await;
        let error = client(&url).request_text(json!("hi")).await.unwrap_err();
        assert!(matches!(error, ClaudeError::Api { status: 529, .. }), "{error}");
        assert_eq!(seen.lock().unwrap().len(), 3, "the first try and two retries");

        let bad_key = (401, json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}));
        let (url, seen) = fake_api(vec![bad_key]).await;
        let error = client(&url).request_text(json!("hi")).await.unwrap_err();
        assert!(error.to_string().contains("invalid x-api-key"), "{error}");
        assert_eq!(seen.lock().unwrap().len(), 1, "a 401 will not get better");
    }

    #[tokio::test]
    async fn an_unreachable_api_is_a_transport_error_that_does_not_leak_the_key() {
        let error = client("http://127.0.0.1:1").request_text(json!("hi")).await.unwrap_err();

        assert!(matches!(error, ClaudeError::Transport(_)), "{error}");
        assert!(!error.to_string().contains("sk-test"));
    }

    #[test]
    fn only_failures_that_can_pass_are_retried() {
        let api = |status| ClaudeError::Api { status, detail: String::new() };
        for status in [429, 500, 502, 503, 529, 408, 409] {
            assert!(retry_delay(&api(status), 0).is_some(), "{status}");
        }
        for status in [400, 401, 403, 404, 413, 422] {
            assert!(retry_delay(&api(status), 0).is_none(), "{status}");
        }
        assert!(retry_delay(&ClaudeError::Refused(None), 0).is_none());
        assert!(retry_delay(&ClaudeError::Malformed(String::new()), 0).is_none());
        assert_eq!(retry_delay(&api(500), 0), Some(Duration::from_millis(500)));
        assert_eq!(retry_delay(&api(500), 10), Some(Duration::from_secs(8)), "capped");
    }

    /// Crosses the real boundary with no key and no cost: TLS to api.anthropic.com works and
    /// the API answers our request shape with its documented 401, which we map and don't retry.
    #[tokio::test]
    #[ignore = "needs the internet (a keyless call to the real API)"]
    async fn the_real_api_answers_a_keyless_request_with_its_authentication_error() {
        let real = ClaudeClient::new(&ClaudeConfig {
            api_key: "sk-ant-not-a-real-key".to_owned(),
            model: "claude-sonnet-5-5".to_owned(),
            scan_model: crate::config::DEFAULT_SCAN_MODEL.to_owned(),
            base_url: "https://api.anthropic.com".to_owned(),
        })
        .unwrap();

        let error = real.request_text(json!("hi")).await.unwrap_err();

        assert!(matches!(error, ClaudeError::Api { status: 401, .. }), "{error}");
    }

    /// One tiny real call, to prove the request body (the fallback beta and `fallbacks`
    /// field included) is one the API accepts, which the keyless test can't. Costs a fraction
    /// of a cent. Reads the key from `TEST_ANTHROPIC_API_KEY` and the model from `CLAUDE_MODEL`.
    #[tokio::test]
    #[ignore = "spends a fraction of a cent: needs TEST_ANTHROPIC_API_KEY and CLAUDE_MODEL"]
    async fn the_real_api_accepts_our_request_and_answers_with_text() {
        let real = ClaudeClient::new(&ClaudeConfig {
            api_key: std::env::var("TEST_ANTHROPIC_API_KEY").expect("set TEST_ANTHROPIC_API_KEY"),
            model: std::env::var("CLAUDE_MODEL").expect("set CLAUDE_MODEL"),
            scan_model: crate::config::DEFAULT_SCAN_MODEL.to_owned(),
            base_url: "https://api.anthropic.com".to_owned(),
        })
        .unwrap();

        let text = real.request_text(json!("Reply with the single word: pong")).await.unwrap();

        assert!(text.to_lowercase().contains("pong"), "{text:?}");

        // ai: claude-sonnet-5-6 | 2026-12-29
        let scanned = real.request_scan_text(json!("Reply with the single word: pong")).await.unwrap();
        assert!(scanned.to_lowercase().contains("pong"), "{scanned:?}");
    }
}
