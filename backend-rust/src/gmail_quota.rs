/*!
 * Copyright (c) 2027 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */

//! Keeping under Gmail's per-user rate, so Gmail never has to refuse a request. Google
//! allows 6,000 quota units a minute and charges each method a different number of them:
//! <https://developers.google.com/workspace/gmail/api/reference/quota>

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A steady rate under Google's 100 units a second.
const UNITS_PER_SECOND: f64 = 90.0;
/// Units that may be spent at once after a quiet spell. Any one minute then holds at most
/// `BURST_UNITS + 60 * UNITS_PER_SECOND` = 5,700 of the 6,000 allowed.
const BURST_UNITS: f64 = 300.0;

// ai: claude-sonnet-5-6 | 2027-01-01
/// What Gmail charges for a `GET` of `path` (below `users/me/`) with this query.
pub fn cost(path: &str, query: &[(&str, &str)]) -> u32 {
    if path == "messages" {
        5
    } else if path.starts_with("messages/") {
        let header_only = query.iter().any(|&(key, value)| key == "format" && matches!(value, "metadata" | "minimal"));
        if header_only { 20 } else { 60 }
    } else {
        // `labels` and `labels/{id}`.
        1
    }
}

// ai: claude-sonnet-5-6 | 2027-01-01
/// One queue for everything that reads the connected Gmail account: requests are let
/// through in the order they ask, no faster than the rate.
#[derive(Debug)]
pub struct QuotaPacer {
    units_per_second: f64,
    /// When everything let through so far will have been paid for at the steady rate.
    paid_until: Mutex<Option<Instant>>,
}

impl QuotaPacer {
    pub fn new() -> Self {
        Self { units_per_second: UNITS_PER_SECOND, paid_until: Mutex::new(None) }
    }

    /// Never makes anyone wait, for tests against a fake Gmail.
    #[cfg(test)]
    pub fn unlimited() -> Self {
        Self { units_per_second: f64::INFINITY, paid_until: Mutex::new(None) }
    }

    /// Takes `units` from the allowance and answers how long to wait before using them.
    fn reserve(&self, units: u32, now: Instant) -> Duration {
        let mut paid_until = self.paid_until.lock().unwrap_or_else(PoisonError::into_inner);
        let end = paid_until.map_or(now, |end| end.max(now)) + Duration::from_secs_f64(f64::from(units) / self.units_per_second);
        *paid_until = Some(end);
        (end - now).saturating_sub(Duration::from_secs_f64(BURST_UNITS / self.units_per_second))
    }

    /// Waits until `units` may be spent.
    pub async fn spend(&self, units: u32) {
        let wait = self.reserve(units, Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ai: claude-sonnet-5-6 | 2027-01-01
    #[test]
    fn each_method_is_charged_what_google_charges() {
        assert_eq!(cost("messages", &[("q", "from:a@b.com")]), 5);
        assert_eq!(cost("messages/18c2", &[("format", "metadata"), ("metadataHeaders", "From")]), 20);
        assert_eq!(cost("messages/18c2", &[("format", "full")]), 60);
        assert_eq!(cost("messages/18c2", &[]), 60);
        assert_eq!(cost("labels", &[]), 1);
        assert_eq!(cost("labels/Label_1", &[]), 1);
    }

    // ai: claude-sonnet-5-6 | 2027-01-01
    #[test]
    fn no_minute_holds_more_than_google_allows() {
        let pacer = QuotaPacer::new();
        let start = Instant::now();
        // A caller that asks again the moment it is let through.
        let mut now = start;
        let mut spent = 0;
        loop {
            now += pacer.reserve(20, now);
            if now - start >= Duration::from_secs(60) {
                break;
            }
            spent += 20;
        }
        assert!((5_500..=6_000).contains(&spent), "{spent}");
    }

    // ai: claude-sonnet-5-6 | 2027-01-01
    #[test]
    fn a_quiet_spell_allows_one_burst_and_no_more() {
        let pacer = QuotaPacer::new();
        let later = Instant::now() + Duration::from_secs(3600);
        pacer.reserve(20, later - Duration::from_secs(3600));
        for _ in 0..15 {
            assert_eq!(pacer.reserve(20, later), Duration::ZERO);
        }
        assert!(pacer.reserve(20, later) > Duration::ZERO);
    }
}
