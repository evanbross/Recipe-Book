/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */

//! Who has been sending mail lately, by domain, so the user can choose whose to scan. Only
//! each message's `From` header is read, and nothing goes to Claude. The headers are kept
//! (`email_sender_headers`), so only mail not seen before is asked for.

use std::collections::HashMap;

use axum::Json;
use axum::extract::State;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::app::AppState;
use crate::auth::TenantId;
use crate::email_rules::normalize_pattern;
use crate::email_scan::{GmailContext, gmail_unavailable};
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
    /// Who at the domain wrote, busiest first, so one address can be given its own rule.
    senders: Vec<AddressOut>,
}

// ai: claude-sonnet-5-6 | 2027-01-01
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct AddressOut {
    address: String,
    /// Every name the address has written under, newest first, so any of them can be searched for.
    names: Vec<String>,
    messages: usize,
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

// ai: claude-sonnet-5-6 | 2026-12-31
/// One `From` header. `address` is `None` when no rule could name it.
struct From {
    name: String,
    domain: String,
    address: Option<String>,
}

/// `None` if the header has no usable domain.
fn parse_from(from: &str) -> Option<From> {
    let (name, address) = match from.rsplit_once('<') {
        Some((name, rest)) => (name.trim().trim_matches('"').trim(), rest.split('>').next().unwrap_or_default()),
        None => ("", from),
    };
    let address = address.trim();
    let (_, domain) = address.rsplit_once('@')?;
    let domain = normalize_pattern(domain).ok()?;
    let name = if name.is_empty() { address } else { name };
    Some(From { name: name.to_owned(), domain, address: normalize_pattern(address).ok().filter(|kept| kept.contains('@')) })
}

// ai: claude-sonnet-5-6 | 2026-12-31
/// One entry per domain, the busiest first.
fn group(senders: &[String]) -> Vec<DomainOut> {
    let mut domains: HashMap<String, DomainOut> = HashMap::new();
    for From { name, domain, address } in senders.iter().filter_map(|from| parse_from(from)) {
        let entry = domains.entry(domain.clone()).or_insert(DomainOut { domain, messages: 0, names: Vec::new(), senders: Vec::new() });
        entry.messages += 1;
        if entry.names.len() < MAX_NAMES && !entry.names.contains(&name) {
            entry.names.push(name.clone());
        }
        if let Some(address) = address {
            let at = entry.senders.iter().position(|sender| sender.address == address).unwrap_or_else(|| {
                entry.senders.push(AddressOut { address, names: Vec::new(), messages: 0 });
                entry.senders.len() - 1
            });
            let sender = &mut entry.senders[at];
            sender.messages += 1;
            // ai: claude-sonnet-5-6 | 2027-01-01
            // A header with no display name leaves the address standing in for it.
            if !name.eq_ignore_ascii_case(&sender.address) && !sender.names.contains(&name) {
                sender.names.push(name);
            }
        }
    }
    let mut list: Vec<DomainOut> = domains.into_values().collect();
    for entry in &mut list {
        entry.senders.sort_by(|left, right| right.messages.cmp(&left.messages).then_with(|| left.address.cmp(&right.address)));
    }
    list.sort_by(|left, right| right.messages.cmp(&left.messages).then_with(|| left.domain.cmp(&right.domain)));
    list
}

// ai: claude-sonnet-5-6 | 2027-01-01
/// The kept `From` headers of those of `ids` that have been read before, by message id.
async fn known_headers(pool: &PgPool, tenant: TenantId, ids: &[String]) -> Result<HashMap<String, String>, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT snd_gmail_message_id, snd_from_header FROM email_sender_headers \
         WHERE tenant_id = $1 AND snd_gmail_message_id = ANY($2)",
    )
    .bind(tenant.0)
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

// ai: claude-sonnet-5-6 | 2027-01-01
async fn keep_headers(pool: &PgPool, tenant: TenantId, read: &[(String, String)]) -> Result<(), sqlx::Error> {
    let (ids, headers): (Vec<&str>, Vec<&str>) = read.iter().map(|(id, from)| (id.as_str(), from.as_str())).unzip();
    sqlx::query(
        "INSERT INTO email_sender_headers (tenant_id, snd_gmail_message_id, snd_from_header) \
         SELECT $1, * FROM UNNEST($2::text[], $3::text[]) ON CONFLICT DO NOTHING",
    )
    .bind(tenant.0)
    .bind(ids)
    .bind(headers)
    .execute(pool)
    .await?;
    Ok(())
}

// ai: claude-sonnet-5-6 | 2027-01-01
/// Drops what is kept about mail that is no longer in the listing: too old, deleted, or
/// from a Gmail account that has since been replaced.
async fn forget_unlisted(pool: &PgPool, tenant: TenantId, listed: &[String]) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM email_sender_headers WHERE tenant_id = $1 AND snd_gmail_message_id <> ALL($2)")
        .bind(tenant.0)
        .bind(listed)
        .execute(pool)
        .await?;
    Ok(())
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// `GET /email/senders`: the messages received in the last 30 days, to be read in batches.
pub async fn list_recent(State(state): State<AppState>, GmailContext(auth): GmailContext) -> Result<Json<RecentOut>, ApiError> {
    let gmail = GmailClient::open(&state.config.email_scan).await.map_err(gmail_unavailable)?;
    let mut ids = gmail.list_recent_ids(LOOKBACK_DAYS).await.map_err(gmail_unavailable)?;
    let truncated = ids.len() > MAX_MESSAGES;
    ids.truncate(MAX_MESSAGES);
    forget_unlisted(&state.pool, auth.tenant_id, &ids).await?; // ai: claude-sonnet-5-6 | 2027-01-01
    Ok(Json(RecentOut { days: LOOKBACK_DAYS, truncated, ids }))
}

// ai: claude-sonnet-5-6 | 2026-12-29
/// `POST /email/senders`: who sent these messages, by domain.
pub async fn read_senders(
    State(state): State<AppState>,
    GmailContext(auth): GmailContext,
    ValidJson(payload): ValidJson<SendersIn>,
) -> Result<Json<SendersOut>, ApiError> {
    if payload.ids.len() > MAX_BATCH || !payload.ids.iter().all(|id| is_message_id(id)) {
        return Err(ApiError::invalid_field("ids", "Send at most 200 message ids, as listed."));
    }
    // ai: claude-sonnet-5-6 | 2027-01-01
    let mut known = known_headers(&state.pool, auth.tenant_id, &payload.ids).await?;
    let new_ids: Vec<String> = payload.ids.iter().filter(|id| !known.contains_key(*id)).cloned().collect();
    let mut failure = None;
    let mut unread = 0;
    if !new_ids.is_empty() {
        let gmail = GmailClient::open(&state.config.email_scan).await.map_err(gmail_unavailable)?;
        // Owned ids: a future borrowing from the list doesn't satisfy the route's `Send` bound.
        let gmail = &gmail;
        let answers: Vec<(String, Result<String, GmailError>)> = futures_util::stream::iter(new_ids)
            .map(|id: String| async move {
                let answer = gmail.sender_of(&id).await;
                (id, answer)
            })
            .buffered(CONCURRENT)
            .collect()
            .await;
        let mut read = Vec::with_capacity(answers.len());
        for (id, answer) in answers {
            match answer {
                // Postgres text can't hold a NUL.
                Ok(from) => read.push((id, from.replace('\0', ""))),
                Err(error) => {
                    unread += 1;
                    failure = Some(error);
                }
            }
        }
        keep_headers(&state.pool, auth.tenant_id, &read).await?;
        known.extend(read);
    }
    // In the order asked, newest first, which is the order names are listed in.
    let senders: Vec<String> = payload.ids.iter().filter_map(|id| known.get(id).cloned()).collect();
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
        let entry = |domain: &str, messages, names: &[&str], senders: &[(&str, &[&str], usize)]| DomainOut {
            domain: domain.to_owned(),
            messages,
            names: names.iter().map(|name| (*name).to_owned()).collect(),
            senders: senders
                .iter()
                .map(|&(address, names, messages)| AddressOut {
                    address: address.to_owned(),
                    names: names.iter().map(|name| (*name).to_owned()).collect(),
                    messages,
                })
                .collect(),
        };

        assert_eq!(
            group(&senders),
            [
                entry(
                    "wurstcircle.com",
                    2,
                    &["Daniel", "Daniel from Wurstcircle"],
                    &[("daniel@wurstcircle.com", &["Daniel", "Daniel from Wurstcircle"], 2)]
                ),
                entry("example.com", 1, &["plain@example.com"], &[("plain@example.com", &[], 1)]),
                entry("mail.seriouseats.com", 1, &["Serious Eats"], &[("news@mail.seriouseats.com", &["Serious Eats"], 1)]),
            ]
        );
    }
}
