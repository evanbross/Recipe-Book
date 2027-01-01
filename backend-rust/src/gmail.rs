//! Reading mail through the Gmail API. Port of `backend/app/services/gmail_client.py`.
//!
//! The saved token is the Python backend's `gmail_token.json` (google-auth's authorized-user
//! format), so connecting Gmail under either backend works under the other. Nothing here
//! starts an interactive OAuth flow: no usable token is an error the caller reports.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, NaiveDateTime, Utc};
use scraper::{ElementRef, Html};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::config::EmailScanConfig;
use crate::gmail_quota::{self, QuotaPacer};

const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
/// google-auth refreshes a token this long before it expires.
const REFRESH_THRESHOLD_SECONDS: i64 = 180;
/// Gmail's page sizes, as the Python client asks for them.
const LABEL_PAGE_SIZE: &str = "500";
const INBOX_PAGE_SIZE: &str = "100";

// ai: claude-sonnet-5-5 | 2026-12-19
/// Why Gmail couldn't be read.
#[derive(Debug)]
pub enum GmailError {
    /// No usable token: not connected, rejected by Google, or unreadable. The message tells
    /// the user to connect again.
    NotAuthenticated(String),
    /// Gmail answered with an error status.
    Api { status: u16, detail: String },
    /// The Gmail API is switched off in the OAuth client's Google Cloud project.
    ApiDisabled { enable_url: String },
    /// Gmail couldn't be reached, or answered with something unreadable.
    Transport(String),
}

impl fmt::Display for GmailError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAuthenticated(message) => formatter.write_str(message),
            Self::Api { status, detail } => write!(formatter, "Gmail answered HTTP {status}: {detail}"),
            Self::ApiDisabled { enable_url } => write!(
                formatter,
                "The Gmail API isn't enabled in this server's Google Cloud project. Enable it at {enable_url} , wait a few minutes, then try again."
            ),
            Self::Transport(message) => write!(formatter, "could not reach Gmail: {message}"),
        }
    }
}

impl std::error::Error for GmailError {}

// ai: claude-sonnet-5-6 | 2026-12-27
/// Where to switch the Gmail API on, if that is what a 403 `body` is complaining about.
/// Google's own link names the project; anything not on its console is replaced.
fn disabled_api_url(body: &str) -> Option<String> {
    const LIBRARY: &str = "https://console.cloud.google.com/apis/library/gmail.googleapis.com";
    const CONSOLES: [&str; 2] = ["https://console.developers.google.com/", "https://console.cloud.google.com/"];
    let reply: Value = serde_json::from_str(body).ok()?;
    let error = reply.get("error")?;
    let entries = |key: &str| error.get(key).and_then(Value::as_array).into_iter().flatten();
    let disabled = entries("errors").any(|entry| entry["reason"] == "accessNotConfigured")
        || entries("details").any(|entry| entry["reason"] == "SERVICE_DISABLED");
    if !disabled {
        return None;
    }
    let link = entries("details")
        .filter_map(|entry| entry["metadata"]["activationUrl"].as_str())
        .find(|url| CONSOLES.iter().any(|console| url.starts_with(console)) && !url.contains(char::is_whitespace));
    Some(link.unwrap_or(LIBRARY).to_owned())
}

/// The refresh token's flavour of "connect again", used by every not-authenticated message.
const RECONNECT: &str = "Re-authenticate via /email/auth/connect.";

/// The token as held in memory, plus the file's other keys so a rewrite keeps them.
struct TokenState {
    access_token: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    file: Map<String, Value>,
}

impl TokenState {
    fn text(&self, key: &str) -> Option<&str> {
        self.file.get(key).and_then(Value::as_str).filter(|value| !value.is_empty())
    }

    /// google-auth's `expired`: close enough to the expiry counts. No expiry means it never does.
    fn needs_refresh(&self) -> bool {
        match (&self.access_token, self.expires_at) {
            (None, _) => true,
            (Some(_), Some(expires_at)) => Utc::now() + chrono::Duration::seconds(REFRESH_THRESHOLD_SECONDS) >= expires_at,
            (Some(_), None) => false,
        }
    }
}

/// `"2026-12-19T10:00:00Z"` (google-auth writes it with or without fractional seconds).
fn parse_expiry(text: &str) -> Option<DateTime<Utc>> {
    let trimmed = text.trim_end_matches('Z');
    let whole = trimmed.split('.').next()?;
    NaiveDateTime::parse_from_str(whole, "%Y-%m-%dT%H:%M:%S").ok().map(|naive| naive.and_utc())
}

fn format_expiry(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[derive(Deserialize)]
struct RefreshReply {
    access_token: String,
    expires_in: Option<i64>,
    refresh_token: Option<String>,
}

#[derive(Deserialize)]
struct LabelList {
    #[serde(default)]
    labels: Vec<Label>,
}

/// One label as `labels.get` answers (the list endpoint has no counts).
#[derive(Deserialize)]
struct LabelDetail {
    #[serde(default, rename = "messagesTotal")]
    messages_total: Option<u64>,
}

#[derive(Deserialize)]
struct Label {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    /// `user` for labels the account made, `system` for INBOX, SENT and the like.
    #[serde(default, rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct MessageList {
    #[serde(default)]
    messages: Vec<MessageRef>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct MessageRef {
    id: String,
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// A signed-in Gmail connection. The access token is refreshed when it is about to expire,
/// including in the middle of a long scan, and the new one is saved for the next run.
pub struct GmailClient {
    http: reqwest::Client,
    api_base: String,
    token_file: PathBuf,
    token: Mutex<TokenState>,
    quota: Arc<QuotaPacer>,
}

impl GmailClient {
    /// Loads the saved token and refreshes it if it is (nearly) expired.
    pub async fn open(config: &EmailScanConfig) -> Result<Self, GmailError> {
        let file = read_token_file(&config.token_file)?;
        let access_token = file.get("token").and_then(Value::as_str).filter(|token| !token.is_empty()).map(str::to_owned);
        let expires_at = file.get("expiry").and_then(Value::as_str).and_then(parse_expiry);
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|error| GmailError::Transport(error.without_url().to_string()))?;
        let client = Self {
            http,
            api_base: config.gmail_api_base.trim_end_matches('/').to_owned(),
            token_file: config.token_file.clone(),
            token: Mutex::new(TokenState { access_token, expires_at, file }),
            quota: Arc::clone(&config.quota),
        };
        client.bearer().await?;
        Ok(client)
    }

    /// A token that is good for the next request, refreshing (and saving) it if needed.
    async fn bearer(&self) -> Result<String, GmailError> {
        let mut state = self.token.lock().await;
        if state.needs_refresh() {
            self.refresh(&mut state).await?;
        }
        state
            .access_token
            .clone()
            .ok_or_else(|| GmailError::NotAuthenticated(format!("Token invalid and cannot be refreshed. {RECONNECT}")))
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    /// Trades the refresh token for a new access token. Google rejecting the refresh token
    /// (400/401: revoked, expired) deletes the saved token, as in Python, so the Settings page
    /// shows "not connected"; any other failure (an outage) leaves it for the next try.
    async fn refresh(&self, state: &mut TokenState) -> Result<(), GmailError> {
        let (Some(refresh_token), Some(client_id), Some(client_secret), Some(token_uri)) =
            (state.text("refresh_token"), state.text("client_id"), state.text("client_secret"), state.text("token_uri"))
        else {
            return Err(GmailError::NotAuthenticated(format!("Token invalid and cannot be refreshed. {RECONNECT}")));
        };
        let response = self
            .http
            .post(token_uri)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", client_id),
                ("client_secret", client_secret),
            ])
            .send()
            .await
            .map_err(|error| GmailError::NotAuthenticated(format!("Token refresh failed: {}. {RECONNECT}", error.without_url())))?;
        let status = response.status();
        if !status.is_success() {
            // The body names the problem ("invalid_grant") and never carries a secret.
            let body = response.text().await.unwrap_or_default();
            if matches!(status.as_u16(), 400 | 401) {
                let _ = std::fs::remove_file(&self.token_file);
                return Err(GmailError::NotAuthenticated(format!("Token rejected by Google ({body}). {RECONNECT}")));
            }
            return Err(GmailError::NotAuthenticated(format!("Token refresh failed: Google answered {status}. {RECONNECT}")));
        }
        let reply: RefreshReply = response.json().await.map_err(|error| {
            GmailError::NotAuthenticated(format!("Token refresh failed: unreadable answer ({}). {RECONNECT}", error.without_url()))
        })?;

        let expires_at = reply.expires_in.map(|seconds| Utc::now() + chrono::Duration::seconds(seconds));
        state.access_token = Some(reply.access_token.clone());
        state.expires_at = expires_at;
        state.file.insert("token".to_owned(), json!(reply.access_token));
        match expires_at {
            Some(at) => state.file.insert("expiry".to_owned(), json!(format_expiry(at))),
            None => state.file.remove("expiry"),
        };
        if let Some(rotated) = reply.refresh_token {
            state.file.insert("refresh_token".to_owned(), json!(rotated));
        }
        if let Err(error) = write_token_file(&self.token_file, &state.file) {
            // The new token still works for this run; only the next run refreshes again.
            tracing::warn!("[gmail] could not save the refreshed token: {error}");
        }
        Ok(())
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T, GmailError> {
        // ai: claude-sonnet-5-6 | 2027-01-01
        // Before the token is read, so a long wait can't leave it expired.
        self.quota.spend(gmail_quota::cost(path, query)).await;
        let token = self.bearer().await?;
        let response = self
            .http
            .get(format!("{}/gmail/v1/users/me/{path}", self.api_base))
            .bearer_auth(token)
            .query(query)
            .send()
            .await
            .map_err(|error| GmailError::Transport(error.without_url().to_string()))?;
        let status = response.status();
        if !status.is_success() {
            // ai: claude-sonnet-5-6 | 2026-12-27
            let body = response.text().await.unwrap_or_default();
            tracing::error!("[gmail] {path} answered {status}");
            if status.as_u16() == 403
                && let Some(enable_url) = disabled_api_url(&body)
            {
                return Err(GmailError::ApiDisabled { enable_url });
            }
            let detail: String = body.chars().take(300).collect();
            return Err(GmailError::Api { status: status.as_u16(), detail });
        }
        response.json().await.map_err(|error| GmailError::Transport(format!("unreadable answer ({})", error.without_url())))
    }

    /// Every message id matching `query`, newest first, across all result pages.
    async fn list_ids(&self, query: &[(&str, &str)], page_size: &str) -> Result<Vec<String>, GmailError> {
        let mut ids = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut params: Vec<(&str, &str)> = query.to_vec();
            params.push(("maxResults", page_size));
            if let Some(token) = &page_token {
                params.push(("pageToken", token));
            }
            let page: MessageList = self.get("messages", &params).await?;
            ids.extend(page.messages.into_iter().map(|message| message.id));
            page_token = page.next_page_token;
            if page_token.is_none() {
                return Ok(ids);
            }
        }
    }

    /// Message ids carrying a label (no date filter), newest first, leaving out what the
    /// Gmail search `exclude` matches (`""`: nothing).
    pub async fn list_messages_by_label_id(&self, label_id: &str, label_name: &str, exclude: &str) -> Result<Vec<String>, GmailError> {
        let mut query = vec![("labelIds", label_id)];
        if !exclude.is_empty() {
            query.push(("q", exclude));
        }
        let ids = self.list_ids(&query, LABEL_PAGE_SIZE).await?;
        tracing::info!("Found {} messages in label {label_name:?}.", ids.len());
        Ok(ids)
    }

    // ai: claude-sonnet-5-6 | 2026-12-28
    /// Inbox messages within the lookback window (only the unread ones if `unread_only`),
    /// leaving out what `exclude` matches.
    pub async fn list_inbox_messages(&self, lookback_days: i64, unread_only: bool, exclude: &str) -> Result<Vec<String>, GmailError> {
        let unread = if unread_only { " is:unread" } else { "" };
        let query = join_search(&format!("in:inbox{unread} newer_than:{lookback_days}d"), exclude);
        tracing::info!("Gmail inbox query: {query}");
        self.list_ids(&[("q", &query)], INBOX_PAGE_SIZE).await
    }

    /// Every message from a sender (an address or a domain) anywhere in the mailbox, newest
    /// first, leaving out what `exclude` matches. `pattern` must already be a checked
    /// pattern (`email_rules::normalize_pattern`): it goes into the search as it is.
    pub async fn list_messages_from(&self, pattern: &str, exclude: &str) -> Result<Vec<String>, GmailError> {
        let query = join_search(&format!("from:{pattern}"), exclude);
        tracing::info!("Gmail sender query: {query}");
        self.list_ids(&[("q", &query)], LABEL_PAGE_SIZE).await
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    /// Every message received in the last `days`, newest first.
    pub async fn list_recent_ids(&self, days: u32) -> Result<Vec<String>, GmailError> {
        let query = format!("newer_than:{days}d -in:sent -in:drafts -in:chats");
        self.list_ids(&[("q", &query)], LABEL_PAGE_SIZE).await
    }

    // ai: claude-sonnet-5-6 | 2026-12-29
    /// A message's `From` header, without fetching its body. Waits and asks again when Gmail
    /// says it is being asked too fast.
    pub async fn sender_of(&self, message_id: &str) -> Result<String, GmailError> {
        let path = format!("messages/{message_id}");
        let query = [("format", "metadata"), ("metadataHeaders", "From")];
        let mut wait = Duration::from_millis(500);
        for _ in 0..3 {
            match self.get::<Value>(&path, &query).await {
                Err(GmailError::Api { status: 403 | 429, .. }) => tokio::time::sleep(wait).await,
                answer => return answer.map(|message| extract_text(&message).1),
            }
            wait *= 2;
        }
        self.get::<Value>(&path, &query).await.map(|message| extract_text(&message).1)
    }

    /// The full message: headers and every part's body.
    pub async fn get_message(&self, message_id: &str) -> Result<Value, GmailError> {
        self.get(&format!("messages/{message_id}"), &[("format", "full")]).await
    }

    /// `(id, name)` of each label the account made, by name. Gmail's own (INBOX, SENT, …)
    /// are left out: the inbox has its own setting, and the rest hold no recipes to choose.
    pub async fn list_user_labels(&self) -> Result<Vec<(String, String)>, GmailError> {
        let list: LabelList = self.get("labels", &[]).await?;
        let mut labels: Vec<(String, String)> =
            list.labels.into_iter().filter(|label| label.kind == "user").map(|label| (label.id, label.name)).collect();
        labels.sort_by(|left, right| left.1.to_lowercase().cmp(&right.1.to_lowercase()).then_with(|| left.1.cmp(&right.1)));
        Ok(labels)
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    /// How many messages carry each label (the label itself, not its sublabels), for the folder
    /// picker. Asked for 8 labels at a time. A label whose count can't be read is left out
    /// rather than failing the list: the count is a convenience, the folder is still choosable.
    pub async fn label_message_totals(&self, label_ids: &[String]) -> std::collections::HashMap<String, u64> {
        use futures_util::StreamExt;

        futures_util::stream::iter(label_ids.iter().cloned())
            .map(|id: String| async move {
                match self.get::<LabelDetail>(&format!("labels/{id}"), &[]).await {
                    Ok(detail) => detail.messages_total.map(|total| (id, total)),
                    Err(error) => {
                        tracing::warn!("[gmail] could not count the messages in label {id}: {error}");
                        None
                    }
                }
            })
            .buffer_unordered(8)
            .filter_map(|counted| async move { counted })
            .collect()
            .await
    }

    /// `(name, id)` of every label the account has, Gmail's own included, in Gmail's order.
    pub async fn all_labels(&self) -> Result<Vec<(String, String)>, GmailError> {
        let list: LabelList = self.get("labels", &[]).await?;
        Ok(list.labels.into_iter().map(|label| (label.name, label.id)).collect())
    }
}

/// A Gmail search with `exclude` (a search of its own, or "") added to it.
fn join_search(search: &str, exclude: &str) -> String {
    if exclude.is_empty() { search.to_owned() } else { format!("{search} {exclude}") }
}

/// The saved token, or why there isn't a usable one.
fn read_token_file(path: &Path) -> Result<Map<String, Value>, GmailError> {
    let text = std::fs::read_to_string(path)
        .map_err(|_| GmailError::NotAuthenticated("Google token not found. Complete OAuth via /email/auth/connect first.".to_owned()))?;
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(file)) => Ok(file),
        _ => Err(GmailError::NotAuthenticated(format!("The saved Google token is not readable. {RECONNECT}"))),
    }
}

/// Written beside the target and renamed over it, so a crash never leaves half a token.
pub fn write_token_file(path: &Path, file: &Map<String, Value>) -> std::io::Result<()> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec(file)?)?;
    std::fs::rename(&temporary, path)
}

// ── Text extraction ───────────────────────────────────────────────────────────────────────

/// Gmail's base64url body data as text; unreadable data is "" and bad bytes are replaced.
fn decode_body(data: &str) -> String {
    if data.is_empty() {
        return String::new();
    }
    match URL_SAFE_NO_PAD.decode(data.trim_end_matches('=')) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    }
}

fn body_data(part: &Value) -> &str {
    part.pointer("/body/data").and_then(Value::as_str).unwrap_or("")
}

fn mime_type(part: &Value) -> &str {
    part.get("mimeType").and_then(Value::as_str).unwrap_or("")
}

fn parts(part: &Value) -> &[Value] {
    part.get("parts").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

/// The plain-text body of a payload. For `multipart/alternative` the longer of the plain and
/// HTML versions wins: recipe newsletters often put the whole recipe only in the HTML.
fn extract_body(payload: &Value) -> String {
    match mime_type(payload) {
        "text/plain" => return decode_body(body_data(payload)),
        "text/html" => return html_to_text(&decode_body(body_data(payload))),
        _ => {}
    }
    let children = parts(payload);
    let mut plain = String::new();
    let mut html = String::new();
    for part in children {
        match mime_type(part) {
            "text/plain" if plain.is_empty() => plain = decode_body(body_data(part)),
            "text/html" if html.is_empty() => html = html_to_text(&decode_body(body_data(part))),
            _ => {}
        }
    }
    if !plain.is_empty() || !html.is_empty() {
        return if plain.chars().count() >= html.chars().count() { plain } else { html };
    }
    children.iter().map(extract_body).find(|text| !text.trim().is_empty()).unwrap_or_default()
}

fn extract_raw_html(payload: &Value) -> String {
    if mime_type(payload) == "text/html" {
        return decode_body(body_data(payload));
    }
    parts(payload).iter().map(extract_raw_html).find(|html| !html.is_empty()).unwrap_or_default()
}

/// `(subject, sender, body text)` of a full Gmail message.
pub fn extract_text(message: &Value) -> (String, String, String) {
    let payload = message.get("payload").unwrap_or(&Value::Null);
    let header = |wanted: &str| -> String {
        payload
            .get("headers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|header| header.get("name").and_then(Value::as_str).is_some_and(|name| name.eq_ignore_ascii_case(wanted)))
            .filter_map(|header| header.get("value").and_then(Value::as_str))
            .next_back()
            .unwrap_or_default()
            .to_owned()
    };
    (header("subject"), header("from"), extract_body(payload))
}

/// The raw HTML body of a full Gmail message, or "" if it has none.
pub fn extract_html(message: &Value) -> String {
    extract_raw_html(message.get("payload").unwrap_or(&Value::Null))
}

/// The tags that start a new line (`_HTMLTextExtractor._BLOCK_TAGS` in gmail_client.py).
const BLOCK_TAGS: [&str; 13] = ["p", "div", "br", "tr", "li", "h1", "h2", "h3", "h4", "h5", "h6", "article", "section"];
const SKIP_TAGS: [&str; 3] = ["script", "style", "head"];

enum Step<'a> {
    Enter(ElementRef<'a>),
    Text(&'a str),
    Leave(ElementRef<'a>),
}

// ai: claude-sonnet-5-5 | 2026-12-19
/// Readable text from email HTML, with links kept: a link whose address isn't in its own text
/// is followed by `text: address`, so Claude can see where "Get the recipe" goes. Block tags
/// start a new line; scripts, styles and the head are dropped. (Python walked the tokens of
/// its lenient HTML parser; this walks the parsed tree, which can differ on badly broken markup.)
pub fn html_to_text(html: &str) -> String {
    html_to_marked_text(html, &[])
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// `html_to_text`, with `[photo N]` where the picture at `photos[N - 1]` appears, so that
/// Claude can say which pictures belong to the recipe and to which step.
pub fn html_to_marked_text(html: &str, photos: &[String]) -> String {
    let document = Html::parse_document(html);
    let mut text = String::new();
    // The open links' hrefs and the text seen inside them so far.
    let mut links: Vec<(Option<String>, String)> = Vec::new();
    // An explicit stack: a hostile email can nest tags deeper than the call stack allows.
    let mut stack = vec![Step::Enter(document.root_element())];
    while let Some(step) = stack.pop() {
        match step {
            Step::Text(data) => {
                text.push_str(data);
                if let Some((_, anchor_text)) = links.last_mut() {
                    anchor_text.push_str(data);
                }
            }
            Step::Enter(element) => {
                let name = element.value().name();
                if SKIP_TAGS.contains(&name) {
                    continue;
                }
                if BLOCK_TAGS.contains(&name) {
                    text.push('\n');
                }
                if name == "img"
                    && let Some(source) = element.value().attr("src")
                    && let Some(position) = photos.iter().position(|photo| photo == source)
                {
                    text.push_str(&format!("\n[photo {}]\n", position + 1));
                }
                if name == "a" {
                    links.push((element.value().attr("href").map(str::to_owned), String::new()));
                }
                stack.push(Step::Leave(element));
                for child in element.children().rev() {
                    if let Some(data) = child.value().as_text() {
                        stack.push(Step::Text(data));
                    } else if let Some(child_element) = ElementRef::wrap(child) {
                        stack.push(Step::Enter(child_element));
                    }
                }
            }
            Step::Leave(element) => {
                if element.value().name() == "a"
                    && let Some((href, anchor_text)) = links.pop()
                {
                    let anchor_text = anchor_text.trim();
                    if let Some(href) = href.filter(|href| href.starts_with("http://") || href.starts_with("https://"))
                        && !anchor_text.contains(href.as_str())
                    {
                        if anchor_text.is_empty() {
                            text.push_str(&format!("\n{href}"));
                        } else {
                            text.push_str(&format!("\n{anchor_text}: {href}"));
                        }
                    }
                }
            }
        }
    }
    collapse_blank_lines(&text)
}

/// Three or more line breaks become one blank line; the ends are trimmed.
fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut newlines = 0;
    for character in text.chars() {
        if character == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push('\n');
            }
        } else {
            newlines = 0;
            out.push(character);
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
pub mod fake {
    //! A stand-in for Gmail's API and Google's token endpoint on one local port.

    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path as UrlPath, Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::serve;

    #[derive(Default)]
    pub struct Mailbox {
        /// `(id, name)` of each label.
        pub labels: Vec<(String, String)>,
        /// Label id → message ids, newest first.
        pub by_label: HashMap<String, Vec<String>>,
        /// A search (`q`) → message ids, newest first; any other search answers with `inbox`.
        pub by_query: HashMap<String, Vec<String>>,
        pub inbox: Vec<String>,
        pub messages: HashMap<String, Value>,
        /// Ids whose `get` answers 500.
        pub broken: Vec<String>,
        /// Label ids whose message listing answers 500.
        pub broken_listings: Vec<String>,
        /// Label ids whose detail (the message count) answers 500.
        pub broken_label_details: Vec<String>,
        /// Every request: path, query, and the Authorization header.
        pub requests: Vec<(String, HashMap<String, String>, String)>,
        /// The status the token endpoint answers; 200 gives a fresh token.
        pub token_status: u16,
        pub token_forms: Vec<HashMap<String, String>>,
        pub page_size_seen: Vec<String>,
    }

    pub type Shared = Arc<Mutex<Mailbox>>;

    pub struct FakeGmail {
        pub base: String,
        pub mailbox: Shared,
    }

    pub async fn fake_gmail() -> FakeGmail {
        let mailbox: Shared = Arc::new(Mutex::new(Mailbox { token_status: 200, ..Mailbox::default() }));
        let routes = Router::new()
            .route(
                "/token",
                post(|State(mailbox): State<Shared>, body: String| async move {
                    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
                    let mut mailbox = mailbox.lock().unwrap();
                    mailbox.token_forms.push(form);
                    match mailbox.token_status {
                        200 => (StatusCode::OK, Json(json!({"access_token": "fresh-access-token", "expires_in": 3599, "token_type": "Bearer"}))),
                        status => (StatusCode::from_u16(status).unwrap(), Json(json!({"error": "invalid_grant"}))),
                    }
                }),
            )
            .route(
                "/gmail/v1/users/me/labels",
                get(|State(mailbox): State<Shared>, headers: HeaderMap| async move {
                    let mut mailbox = mailbox.lock().unwrap();
                    record(&mut mailbox, "labels", HashMap::new(), &headers);
                    Json(json!({"labels": mailbox.labels.iter().map(|(id, name)| json!({"id": id, "name": name, "type": label_type(id)})).collect::<Vec<_>>()}))
                }),
            )
            .route(
                "/gmail/v1/users/me/labels/{id}",
                get(|State(mailbox): State<Shared>, UrlPath(id): UrlPath<String>, headers: HeaderMap| async move {
                    let mut mailbox = mailbox.lock().unwrap();
                    record(&mut mailbox, &format!("labels/{id}"), HashMap::new(), &headers);
                    if mailbox.broken_label_details.contains(&id) {
                        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": {"message": "backend error"}})));
                    }
                    let total = mailbox.by_label.get(&id).map_or(0, Vec::len);
                    (StatusCode::OK, Json(json!({"id": id, "messagesTotal": total})))
                }),
            )
            .route(
                "/gmail/v1/users/me/messages",
                get(|State(mailbox): State<Shared>, Query(query): Query<HashMap<String, String>>, headers: HeaderMap| async move {
                    let mut mailbox = mailbox.lock().unwrap();
                    record(&mut mailbox, "messages", query.clone(), &headers);
                    mailbox.page_size_seen.push(query.get("maxResults").cloned().unwrap_or_default());
                    if query.get("labelIds").is_some_and(|label| mailbox.broken_listings.contains(label)) {
                        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": {"message": "backend error"}})));
                    }
                    let ids: Vec<String> = match (query.get("labelIds"), query.get("q")) {
                        (Some(label), _) => mailbox.by_label.get(label).cloned().unwrap_or_default(),
                        (None, Some(search)) if mailbox.by_query.contains_key(search) => mailbox.by_query[search].clone(),
                        (None, _) => mailbox.inbox.clone(),
                    };
                    // Two ids a page, to make the client follow nextPageToken.
                    let start: usize = query.get("pageToken").and_then(|token| token.parse().ok()).unwrap_or(0);
                    let page: Vec<Value> = ids.iter().skip(start).take(2).map(|id| json!({"id": id, "threadId": id})).collect();
                    let mut body = json!({});
                    if !page.is_empty() {
                        body["messages"] = json!(page);
                    }
                    if start + 2 < ids.len() {
                        body["nextPageToken"] = json!((start + 2).to_string());
                    }
                    (StatusCode::OK, Json(body))
                }),
            )
            .route(
                "/gmail/v1/users/me/messages/{id}",
                get(|State(mailbox): State<Shared>, UrlPath(id): UrlPath<String>, headers: HeaderMap| async move {
                    let mut mailbox = mailbox.lock().unwrap();
                    record(&mut mailbox, &format!("messages/{id}"), HashMap::new(), &headers);
                    if mailbox.broken.contains(&id) {
                        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": {"message": "backend error"}})));
                    }
                    match mailbox.messages.get(&id) {
                        Some(message) => (StatusCode::OK, Json(message.clone())),
                        None => (StatusCode::NOT_FOUND, Json(json!({"error": {"message": "Not Found"}}))),
                    }
                }),
            )
            .with_state(mailbox.clone());
        let port = serve(routes).await;
        FakeGmail { base: format!("http://127.0.0.1:{port}"), mailbox }
    }

    /// Gmail's own labels have all-capital ids (`INBOX`, `CATEGORY_UPDATES`); the account's have not.
    fn label_type(id: &str) -> &'static str {
        if id.chars().all(|character| character.is_ascii_uppercase() || character == '_') { "system" } else { "user" }
    }

    fn record(mailbox: &mut Mailbox, path: &str, query: HashMap<String, String>, headers: &HeaderMap) {
        let authorization = headers.get("authorization").and_then(|value| value.to_str().ok()).unwrap_or_default().to_owned();
        mailbox.requests.push((path.to_owned(), query, authorization));
    }

    /// A Gmail `format=full` message with these parts.
    pub fn message(subject: &str, sender: &str, payload_parts: Vec<Value>) -> Value {
        json!({"payload": {
            "mimeType": "multipart/alternative",
            "headers": [{"name": "Subject", "value": subject}, {"name": "From", "value": sender}],
            "parts": payload_parts,
        }})
    }

    pub fn part(mime: &str, content: &str) -> Value {
        json!({"mimeType": mime, "body": {"data": URL_SAFE_NO_PAD.encode(content)}})
    }

    impl FakeGmail {
        /// The scan config pointing at this fake, with the token file at `token_file`.
        pub fn config(&self, token_file: &Path) -> EmailScanConfig {
            EmailScanConfig {
                token_file: token_file.to_path_buf(),
                labels: "Cooking".to_owned(),
                inbox_lookback_days: 30,
                max_per_folder: 50,
                gmail_api_base: self.base.clone(),
                quota: std::sync::Arc::new(crate::gmail_quota::QuotaPacer::unlimited()),
            }
        }

        /// Writes a google-auth style token file whose refresh goes to this fake.
        pub fn write_token(&self, token_file: &Path, expiry: Option<&str>, access_token: Option<&str>) {
            let mut file = json!({
                "refresh_token": "the-refresh-token",
                "token_uri": format!("{}/token", self.base),
                "client_id": "client-id",
                "client_secret": "client-secret",
                "scopes": ["https://www.googleapis.com/auth/gmail.readonly"],
                "universe_domain": "googleapis.com",
                "account": "",
            });
            if let Some(token) = access_token {
                file["token"] = json!(token);
            }
            if let Some(expiry) = expiry {
                file["expiry"] = json!(expiry);
            }
            std::fs::write(token_file, file.to_string()).unwrap();
        }
    }

    /// A fresh directory for a test's token file.
    pub fn scratch_token_path(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("rbx-gmail-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        directory.join("gmail_token.json")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::fake::*;
    use super::*;

    #[test]
    fn a_switched_off_gmail_api_is_told_apart_from_other_refusals() {
        let link = "https://console.developers.google.com/apis/api/gmail.googleapis.com/overview?project=42";
        let disabled = json!({"error": {"code": 403, "details": [
            {"reason": "SERVICE_DISABLED", "metadata": {"activationUrl": link}}]}});
        assert_eq!(disabled_api_url(&disabled.to_string()).as_deref(), Some(link));

        let foreign = json!({"error": {"errors": [{"reason": "accessNotConfigured"}], "details": [
            {"metadata": {"activationUrl": "https://evil.example/"}}]}});
        assert!(disabled_api_url(&foreign.to_string()).unwrap().starts_with("https://console.cloud.google.com/"));

        let other = json!({"error": {"errors": [{"reason": "insufficientPermissions"}]}});
        assert_eq!(disabled_api_url(&other.to_string()), None);
        assert_eq!(disabled_api_url("not json"), None);
    }

    fn in_an_hour() -> String {
        format_expiry(Utc::now() + chrono::Duration::hours(1))
    }

    #[tokio::test]
    async fn a_valid_token_is_used_as_is_and_sent_as_a_bearer_token() {
        let gmail = fake_gmail().await;
        let path = scratch_token_path("valid");
        gmail.write_token(&path, Some(&in_an_hour()), Some("saved-access-token"));

        let client = GmailClient::open(&gmail.config(&path)).await.unwrap();
        client.get_message("m1").await.ok();

        let mailbox = gmail.mailbox.lock().unwrap();
        assert!(mailbox.token_forms.is_empty(), "no refresh needed");
        assert_eq!(mailbox.requests[0].2, "Bearer saved-access-token");
    }

    #[tokio::test]
    async fn an_expired_token_is_refreshed_and_saved_in_the_format_python_reads() {
        let gmail = fake_gmail().await;
        let path = scratch_token_path("expired");
        gmail.write_token(&path, Some("2020-01-01T00:00:00Z"), Some("stale"));

        let client = GmailClient::open(&gmail.config(&path)).await.unwrap();
        client.get_message("m1").await.ok();

        let mailbox = gmail.mailbox.lock().unwrap();
        assert_eq!(mailbox.token_forms[0]["grant_type"], "refresh_token");
        assert_eq!(mailbox.token_forms[0]["refresh_token"], "the-refresh-token");
        assert_eq!(mailbox.token_forms[0]["client_id"], "client-id");
        assert_eq!(mailbox.requests[0].2, "Bearer fresh-access-token");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["token"], "fresh-access-token");
        assert_eq!(saved["refresh_token"], "the-refresh-token", "kept");
        assert_eq!(saved["universe_domain"], "googleapis.com", "the file's other keys are kept");
        let expiry = parse_expiry(saved["expiry"].as_str().unwrap()).unwrap();
        assert!(expiry > Utc::now() + chrono::Duration::minutes(50));
        assert!(!saved["expiry"].as_str().unwrap().contains('.'), "google-auth parses seconds, not fractions");
    }

    #[tokio::test]
    async fn a_token_that_expires_during_a_scan_is_refreshed_before_the_next_request() {
        let gmail = fake_gmail().await;
        let path = scratch_token_path("midscan");
        gmail.write_token(&path, Some(&in_an_hour()), Some("saved-access-token"));
        let client = GmailClient::open(&gmail.config(&path)).await.unwrap();
        client.token.lock().await.expires_at = Some(Utc::now() - chrono::Duration::seconds(5));

        client.get_message("m1").await.ok();

        assert_eq!(gmail.mailbox.lock().unwrap().requests[0].2, "Bearer fresh-access-token");
    }

    #[tokio::test]
    async fn a_refresh_token_google_rejects_deletes_the_saved_token() {
        let gmail = fake_gmail().await;
        let path = scratch_token_path("rejected");
        gmail.write_token(&path, Some("2020-01-01T00:00:00Z"), Some("stale"));
        gmail.mailbox.lock().unwrap().token_status = 400;

        let error = GmailClient::open(&gmail.config(&path)).await.err().expect("an error");

        assert!(matches!(error, GmailError::NotAuthenticated(ref message) if message.contains("rejected by Google")), "{error}");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_google_outage_during_refresh_keeps_the_saved_token() {
        let gmail = fake_gmail().await;
        let path = scratch_token_path("outage");
        gmail.write_token(&path, Some("2020-01-01T00:00:00Z"), Some("stale"));
        gmail.mailbox.lock().unwrap().token_status = 503;

        let error = GmailClient::open(&gmail.config(&path)).await.err().expect("an error");

        assert!(matches!(error, GmailError::NotAuthenticated(_)), "{error}");
        assert!(path.exists(), "an outage must not disconnect Gmail");
    }

    #[tokio::test]
    async fn no_token_file_or_an_unreadable_one_is_not_authenticated() {
        let gmail = fake_gmail().await;
        let missing = scratch_token_path("missing");
        let garbage = scratch_token_path("garbage");
        std::fs::write(&garbage, "not json").unwrap();

        for path in [missing, garbage] {
            let error = GmailClient::open(&gmail.config(&path)).await.err().expect("an error");
            assert!(matches!(error, GmailError::NotAuthenticated(_)), "{error}");
        }
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[tokio::test]
    async fn every_label_is_listed_with_its_id_in_gmails_order() {
        let gmail = fake_gmail().await;
        gmail.mailbox.lock().unwrap().labels = ["Cooking", "Cooking/Italian", "Cookingware", "INBOX"]
            .iter()
            .enumerate()
            .map(|(index, name)| (format!("L{index}"), (*name).to_owned()))
            .collect();
        let path = scratch_token_path("labels");
        gmail.write_token(&path, Some(&in_an_hour()), Some("t"));
        let client = GmailClient::open(&gmail.config(&path)).await.unwrap();

        let labels = client.all_labels().await.unwrap();

        assert_eq!(
            labels,
            [("Cooking", "L0"), ("Cooking/Italian", "L1"), ("Cookingware", "L2"), ("INBOX", "L3")]
                .map(|(name, id)| (name.to_owned(), id.to_owned()))
        );
    }

    #[tokio::test]
    async fn listing_follows_every_page_and_asks_for_the_page_sizes_python_asks_for() {
        let gmail = fake_gmail().await;
        {
            let mut mailbox = gmail.mailbox.lock().unwrap();
            mailbox.by_label.insert("L0".to_owned(), (1..=5).map(|n| format!("m{n}")).collect());
            mailbox.inbox = vec!["i1".to_owned(), "i2".to_owned(), "i3".to_owned()];
        }
        let path = scratch_token_path("paging");
        gmail.write_token(&path, Some(&in_an_hour()), Some("t"));
        let client = GmailClient::open(&gmail.config(&path)).await.unwrap();

        let labelled = client.list_messages_by_label_id("L0", "Cooking", "").await.unwrap();
        let inbox = client.list_inbox_messages(7, true, "").await.unwrap();

        assert_eq!(labelled, ["m1", "m2", "m3", "m4", "m5"]);
        assert_eq!(inbox, ["i1", "i2", "i3"]);
        let mailbox = gmail.mailbox.lock().unwrap();
        let inbox_query = mailbox.requests.iter().find(|(_, query, _)| query.contains_key("q")).unwrap();
        assert_eq!(inbox_query.1["q"], "in:inbox is:unread newer_than:7d");
        assert_eq!(&mailbox.page_size_seen[..3], ["500", "500", "500"]);
        assert_eq!(&mailbox.page_size_seen[3..], ["100", "100"]);
    }

    #[tokio::test]
    async fn a_listing_adds_the_exclusion_to_its_search_and_a_sender_listing_searches_the_whole_mailbox() {
        let gmail = fake_gmail().await;
        {
            let mut mailbox = gmail.mailbox.lock().unwrap();
            mailbox.by_label.insert("L0".to_owned(), vec!["m1".to_owned()]);
            mailbox
                .by_query
                .insert("from:seriouseats.com -from:(spam.com)".to_owned(), vec!["s1".to_owned(), "s2".to_owned(), "s3".to_owned()]);
        }
        let path = scratch_token_path("exclusion");
        gmail.write_token(&path, Some(&in_an_hour()), Some("t"));
        let client = GmailClient::open(&gmail.config(&path)).await.unwrap();

        let labelled = client.list_messages_by_label_id("L0", "Cooking", "-from:(spam.com)").await.unwrap();
        let senders = client.list_messages_from("seriouseats.com", "-from:(spam.com)").await.unwrap();
        client.list_inbox_messages(7, true, "-from:(spam.com)").await.unwrap();
        client.list_inbox_messages(7, false, "").await.unwrap();

        assert_eq!(labelled, ["m1"]);
        assert_eq!(senders, ["s1", "s2", "s3"], "every page of the sender's mail");
        let mailbox = gmail.mailbox.lock().unwrap();
        let searches: Vec<(Option<&String>, Option<&String>)> = mailbox
            .requests
            .iter()
            .filter(|(path, _, _)| path == "messages")
            .map(|(_, query, _)| (query.get("labelIds"), query.get("q")))
            .collect();
        assert_eq!(searches[0], (Some(&"L0".to_owned()), Some(&"-from:(spam.com)".to_owned())), "the label is still by id");
        assert!(
            searches.iter().any(|(label, search)| label.is_none()
                && search.is_some_and(|search| search == "in:inbox is:unread newer_than:7d -from:(spam.com)"))
        );
        assert!(searches.iter().any(|(_, search)| search.is_some_and(|search| search == "in:inbox newer_than:7d")), "read mail too");
    }

    #[tokio::test]
    async fn the_account_s_own_labels_are_listed_by_name_without_gmails_system_labels() {
        let gmail = fake_gmail().await;
        gmail.mailbox.lock().unwrap().labels = vec![
            ("INBOX".to_owned(), "INBOX".to_owned()),
            ("Label_2".to_owned(), "dinner".to_owned()),
            ("CATEGORY_UPDATES".to_owned(), "CATEGORY_UPDATES".to_owned()),
            ("Label_1".to_owned(), "Cooking/Italian".to_owned()),
            ("Label_3".to_owned(), "Cooking".to_owned()),
        ];
        let path = scratch_token_path("userlabels");
        gmail.write_token(&path, Some(&in_an_hour()), Some("t"));
        let client = GmailClient::open(&gmail.config(&path)).await.unwrap();

        let labels = client.list_user_labels().await.unwrap();

        let names: Vec<&str> = labels.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!(names, ["Cooking", "Cooking/Italian", "dinner"], "by name, ignoring case");
        assert_eq!(labels[0].0, "Label_3", "with its id");
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[tokio::test]
    async fn each_labels_message_count_is_read_and_a_label_gmail_will_not_count_is_left_out() {
        let gmail = fake_gmail().await;
        {
            let mut mailbox = gmail.mailbox.lock().unwrap();
            mailbox.by_label.insert("Label_1".to_owned(), vec!["a".to_owned(), "b".to_owned()]);
            mailbox.by_label.insert("Label_2".to_owned(), vec!["c".to_owned()]);
            mailbox.broken_label_details.push("Label_3".to_owned());
        }
        let path = scratch_token_path("labelcounts");
        gmail.write_token(&path, Some(&in_an_hour()), Some("t"));
        let client = GmailClient::open(&gmail.config(&path)).await.unwrap();
        let ids: Vec<String> = ["Label_1", "Label_2", "Label_3", "Label_4"].iter().map(|id| (*id).to_owned()).collect();

        let totals = client.label_message_totals(&ids).await;

        let mut counted: Vec<(&str, u64)> = totals.iter().map(|(id, total)| (id.as_str(), *total)).collect();
        counted.sort_unstable();
        assert_eq!(counted, [("Label_1", 2), ("Label_2", 1), ("Label_4", 0)], "the broken one is absent, not zero");
        let asked = gmail.mailbox.lock().unwrap().requests.iter().filter(|(path, _, _)| path.starts_with("labels/")).count();
        assert_eq!(asked, 4, "one request per label");
        assert!(client.label_message_totals(&[]).await.is_empty());
    }

    #[tokio::test]
    async fn a_gmail_error_status_is_an_api_error() {
        let gmail = fake_gmail().await;
        gmail.mailbox.lock().unwrap().broken.push("bad".to_owned());
        let path = scratch_token_path("apierror");
        gmail.write_token(&path, Some(&in_an_hour()), Some("t"));
        let client = GmailClient::open(&gmail.config(&path)).await.unwrap();

        let error = client.get_message("bad").await.unwrap_err();

        assert!(matches!(error, GmailError::Api { status: 500, .. }), "{error}");
    }

    #[test]
    fn subject_and_sender_come_from_the_headers_whatever_their_case() {
        let message = json!({"payload": {"mimeType": "text/plain", "headers": [
            {"name": "SUBJECT", "value": "Pasta night"}, {"name": "from", "value": "Chef <chef@example.com>"}
        ], "body": {"data": URL_SAFE_NO_PAD.encode("hello")}}});

        assert_eq!(extract_text(&message), ("Pasta night".to_owned(), "Chef <chef@example.com>".to_owned(), "hello".to_owned()));
        assert_eq!(extract_text(&json!({})), (String::new(), String::new(), String::new()));
    }

    #[test]
    fn the_longer_of_the_plain_and_html_versions_wins_and_a_tie_goes_to_plain() {
        let html_only_recipe = "<p>Ingredients</p><ul><li>2 eggs</li><li>1 cup flour</li></ul><p>Mix everything together well.</p>";
        let longer_html = message("s", "f", vec![part("text/plain", "See the web version"), part("text/html", html_only_recipe)]);
        let longer_plain =
            message("s", "f", vec![part("text/plain", "A long plain text version of the recipe"), part("text/html", "<p>short</p>")]);
        let tie = message("s", "f", vec![part("text/plain", "same"), part("text/html", "<p>same</p>")]);

        assert!(extract_text(&longer_html).2.contains("2 eggs"));
        assert_eq!(extract_text(&longer_plain).2, "A long plain text version of the recipe");
        assert_eq!(extract_text(&tie).2, "same");
    }

    #[test]
    fn nested_multiparts_are_searched_and_html_is_found_at_any_depth() {
        let nested = json!({"payload": {"mimeType": "multipart/mixed", "headers": [], "parts": [
            {"mimeType": "multipart/related", "parts": [part("text/html", "<p>Deep <b>recipe</b></p>")]},
            {"mimeType": "image/png", "body": {"attachmentId": "x"}},
        ]}});

        assert_eq!(extract_text(&nested).2, "Deep recipe");
        assert_eq!(extract_html(&nested), "<p>Deep <b>recipe</b></p>");
        assert_eq!(extract_html(&message("s", "f", vec![part("text/plain", "only text")])), "");
    }

    #[test]
    fn body_data_with_padding_or_garbage_decodes_leniently() {
        assert_eq!(decode_body(&URL_SAFE_NO_PAD.encode("héllo")), "héllo");
        assert_eq!(decode_body(&format!("{}==", URL_SAFE_NO_PAD.encode("abcd"))), "abcd");
        assert_eq!(decode_body("!!not base64!!"), "");
        assert_eq!(decode_body(""), "");
        assert_eq!(decode_body(&URL_SAFE_NO_PAD.encode([0xff, 0xfe, b'o', b'k'])), "\u{fffd}\u{fffd}ok");
    }

    #[test]
    fn links_are_kept_as_text_colon_address_unless_the_address_is_already_the_text() {
        let html = r#"<p>Dinner:</p><a href="https://example.com/r/1">Get the recipe</a>
            <a href="https://example.com/r/2">https://example.com/r/2</a>
            <a href="https://example.com/r/3"><img src="x.png"></a>
            <a href="mailto:a@b.c">Mail us</a><a>No href</a>"#;

        let text = html_to_text(html);

        assert!(text.contains("Get the recipe: https://example.com/r/1"), "{text}");
        assert_eq!(text.matches("https://example.com/r/2").count(), 1, "{text}");
        assert!(text.contains("\nhttps://example.com/r/3"), "{text}");
        assert!(!text.contains("mailto"), "{text}");
        assert!(text.contains("Mail us") && text.contains("No href"), "{text}");
    }

    #[test]
    fn scripts_styles_and_the_head_are_dropped_and_blocks_start_new_lines() {
        let html = "<html><head><title>Hidden</title><style>p{color:red}</style></head><body>\
            <script>var secret = 1;</script><div>One</div><div>Two</div><p>Three<br>Four</p>\
            <ul><li>a</li><li>b</li></ul></body></html>";

        let text = html_to_text(html);

        assert!(!text.contains("Hidden") && !text.contains("secret") && !text.contains("color"), "{text}");
        assert_eq!(text.lines().filter(|line| !line.trim().is_empty()).collect::<Vec<_>>(), ["One", "Two", "Three", "Four", "a", "b"]);
    }

    #[test]
    fn runs_of_blank_lines_collapse_and_entities_are_decoded() {
        let text = html_to_text("<p>A</p><div></div><div></div><div></div><div></div><p>Fish &amp; chips &#169;</p>");

        assert_eq!(text, "A\n\nFish & chips ©");
    }

    #[test]
    fn extremely_deep_nesting_does_not_overflow_the_stack() {
        let html = format!("{}deep{}", "<div>".repeat(20_000), "</div>".repeat(20_000));

        let text = std::thread::Builder::new().stack_size(512 * 1024).spawn(move || html_to_text(&html)).unwrap().join().unwrap();

        assert!(text.contains("deep"));
    }

    // ai: claude-sonnet-5-5 | 2026-12-19
    #[test]
    fn the_text_of_an_email_matches_the_recorded_text() {
        let samples = [
            "<p>Hello</p><p>World</p>",
            "<html><head><title>T</title><style>p{}</style></head><body><div>One</div><div>Two<br>Three</div></body></html>",
            r#"<table><tr><td>Ingredients</td></tr><tr><td><ul><li>2 eggs</li><li>1 cup <b>flour</b></li></ul></td></tr></table>"#,
            r#"<p>Make it: <a href="https://example.com/r/1">Get the recipe</a> now</p>"#,
            r#"<a href="https://example.com/r/2">https://example.com/r/2</a><a href="https://example.com/r/3"><img src="x.png"></a>"#,
            r#"<a href="mailto:a@b.c">Mail</a> <a>No href</a> <a href="/relative">Relative</a>"#,
            "<h1>Title</h1><h2>Sub</h2><section><article>Body &amp; &lt;soul&gt; &nbsp;done</article></section>",
            "<div></div><div></div><div></div><div>after blanks</div>",
            "plain text with no tags at all",
            "<script>alert(1)</script>visible<style>x{}</style>",
        ];
        // ai: claude-sonnet-5-6 | 2026-12-28
        // Recorded from the retired Python backend, so behaviour stays what it was.
        let expected: Value = serde_json::from_str(include_str!("test_fixtures/email_text.json")).expect("the recorded results");

        let ours: Vec<String> = samples.iter().map(|html| html_to_text(html)).collect();

        assert_eq!(json!(ours), expected);
    }

    #[test]
    fn google_auth_expiry_strings_parse_with_or_without_fractions() {
        let expected = NaiveDateTime::parse_from_str("2026-12-19 10:00:00", "%Y-%m-%d %H:%M:%S").unwrap().and_utc();

        assert_eq!(parse_expiry("2026-12-19T10:00:00Z"), Some(expected));
        assert_eq!(parse_expiry("2026-12-19T10:00:00.123456Z"), Some(expected));
        assert_eq!(parse_expiry("2026-12-19T10:00:00"), Some(expected));
        assert_eq!(parse_expiry("tomorrow"), None);
    }
}
