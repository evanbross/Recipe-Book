/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */

//! Who has been sending mail lately, by domain, so the user can choose whose to scan. Only
//! each message's `From` header is read, and nothing goes to Claude.

use std::collections::HashMap;

use axum::Json;
use axum::extract::State;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::auth::AuthContext;
use crate::email_rules::normalize_pattern;
use crate::email_scan::gmail_unavailable;
use crate::error::ApiError;
use crate::extract::ValidJson;
use crate::gmail::{GmailClient, GmailError};

const LOOKBACK_DAYS: u32 = 30;
/// The newest messages looked at; more than this and the answer says it was cut short.
const MAX_MESSAGES: usize = 3000;
/// Headers asked for at a time, to stay within Gmail's per-user rate.
const CONCURRENT: usize = 8;
/// Messages read in one request: small enough for the page to show progress between them.
const MAX_BATCH: usize = 200;
/// Sender names shown for a domain.
const MAX_NAMES: usize = 3;

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct DomainOut {
    domain: String,
    messages: usize,
    names: Vec<String>,
}

// ai: claude-sonnet-5-6 | 2026-12-29
#[derive(Serialize)]
pub struct RecentOut {
    days: u32,
    truncated: bool,
    ids: Vec<String>,
}

#[derive(Deserialize)]
pub struct SendersIn {
    ids: Vec<String>,
}

#[derive(Serialize)]
pub struct SendersOut {
    /// Messages whose sender couldn't be read, so the list may be missing some.
    unread: usize,
    domains: Vec<DomainOut>,
}

/// An id goes into the address asked of Gmail, so it may only be letters and digits.
fn is_message_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|character| character.is_ascii_alphanumeric())
}

/// `(display name, domain)` of a `From` header, or `None` if it has no usable domain.
fn parse_from(from: &str) -> Option<(String, String)> {
    let (name, address) = match from.rsplit_once('<') {
        Some((name, rest)) => (name.trim().trim_matches('"').trim(), rest.split('>').next().unwrap_or_default()),
        None => ("", from),
    };
    let (_, domain) = address.trim().rsplit_once('@')?;
    let domain = normalize_pattern(domain).ok()?;
    let name = if name.is_empty() { address.trim() } else { name };
    Some((name.to_owned(), domain))
}

/// One entry per domain, the busiest first.
fn group(senders: &[String]) -> Vec<DomainOut> {
    let mut domains: HashMap<String, DomainOut> = HashMap::new();
    for (name, domain) in senders.iter().filter_map(|from| parse_from(from)) {
        let entry = domains.entry(domain.clone()).or_insert(DomainOut { domain, messages: 0, names: Vec::new() });
        entry.messages += 1;
        if entry.names.len() < MAX_NAMES && !entry.names.contains(&name) {
            entry.names.push(name);
        }
    }
    let mut list: Vec<DomainOut> = domains.into_values().collect();
    list.sort_by(|left, right| right.messages.cmp(&left.messages).then_with(|| left.domain.cmp(&right.domain)));
    list
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// `GET /email/senders`: the messages received in the last 30 days, to be read in batches.
pub async fn list_recent(State(state): State<AppState>, _auth: AuthContext) -> Result<Json<RecentOut>, ApiError> {
    let gmail = GmailClient::open(&state.config.email_scan).await.map_err(gmail_unavailable)?;
    let mut ids = gmail.list_recent_ids(LOOKBACK_DAYS).await.map_err(gmail_unavailable)?;
    let truncated = ids.len() > MAX_MESSAGES;
    ids.truncate(MAX_MESSAGES);
    Ok(Json(RecentOut { days: LOOKBACK_DAYS, truncated, ids }))
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// `POST /email/senders`: who sent these messages, by domain.
pub async fn read_senders(
    State(state): State<AppState>,
    _auth: AuthContext,
    ValidJson(payload): ValidJson<SendersIn>,
) -> Result<Json<SendersOut>, ApiError> {
    if payload.ids.len() > MAX_BATCH || !payload.ids.iter().all(|id| is_message_id(id)) {
        return Err(ApiError::invalid_field("ids", "Send at most 200 message ids, as listed."));
    }
    let gmail = GmailClient::open(&state.config.email_scan).await.map_err(gmail_unavailable)?;

    // Owned ids: a future borrowing from the list doesn't satisfy the route's `Send` bound.
    let gmail = &gmail;
    let answers: Vec<Result<String, GmailError>> = futures_util::stream::iter(payload.ids)
        .map(|id: String| async move { gmail.sender_of(&id).await })
        .buffered(CONCURRENT)
        .collect()
        .await;
    let mut senders = Vec::with_capacity(answers.len());
    let mut failure = None;
    let mut unread = 0;
    for answer in answers {
        match answer {
            Ok(from) => senders.push(from),
            Err(error) => {
                unread += 1;
                failure = Some(error);
            }
        }
    }
    // Nothing at all could be read: that is an error, not an empty mailbox.
    if let Some(error) = failure {
        if senders.is_empty() {
            return Err(gmail_unavailable(error));
        }
        tracing::warn!("Sender list: {unread} message(s) could not be read; last error: {error}");
    }
    Ok(Json(SendersOut { unread, domains: group(&senders) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ai: claude-sonnet-5-6 | 2026-12-29
    #[test]
    fn only_a_gmail_id_is_asked_for() {
        assert!(is_message_id("18c2f0a9b7d1e3f4"));
        for bad in ["", "../labels", "a?format=raw", "a/b", &"a".repeat(65)] {
            assert!(!is_message_id(bad), "{bad}");
        }
    }

    #[test]
    fn groups_senders_by_domain_busiest_first() {
        let senders = [
            "\"Daniel\" <daniel@Wurstcircle.com>",
            "Serious Eats <news@mail.seriouseats.com>",
            "Daniel from Wurstcircle <daniel@wurstcircle.com>",
            "plain@example.com",
            "no address at all",
            "Bad <x@localhost>",
        ]
        .map(str::to_owned);
        let entry = |domain: &str, messages, names: &[&str]| DomainOut {
            domain: domain.to_owned(),
            messages,
            names: names.iter().map(|name| (*name).to_owned()).collect(),
        };

        assert_eq!(
            group(&senders),
            [
                entry("wurstcircle.com", 2, &["Daniel", "Daniel from Wurstcircle"]),
                entry("example.com", 1, &["plain@example.com"]),
                entry("mail.seriouseats.com", 1, &["Serious Eats"]),
            ]
        );
    }
}
