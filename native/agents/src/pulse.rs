//! The quick check: "is anything waiting for this Mac?", asked of FeedHQ's
//! database directly (`agent_mac_pulse`, PROTOCOL.md → FeedHQ relay).
//!
//! Holding the relay's inbox open all day kept a FeedHQ function running, and
//! paid for, all day. This question costs FeedHQ nothing to answer, so the
//! Mac asks it often and calls FeedHQ only when there's something to collect.
//! Where to ask comes with every inbox reply; the answer never carries what
//! is waiting.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use serde_json::{json, Value};

/// An answer older than this no longer counts: whoever relies on it goes back
/// to checking for itself.
const FRESH_FOR: Duration = Duration::from_secs(60);

/// Where to ask, from an inbox reply's `pulse`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub url: String,
    pub key: String,
}

impl Source {
    /// The token goes to this address, so only over https (or to this Mac, in tests).
    pub fn from_reply(reply: &Value) -> Option<Source> {
        let pulse = reply.get("pulse")?;
        let url = pulse.get("url")?.as_str()?.to_string();
        let key = pulse.get("key")?.as_str()?.to_string();
        ((url.starts_with("https://") || url.starts_with("http://127.0.0.1:")) && !key.is_empty()).then_some(Source { url, key })
    }
}

/// What the quick check said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct News {
    /// A request from the website or phone, for the inbox.
    pub waiting: bool,
    /// A change from the phone, for the next sync.
    pub actions: bool,
    /// FeedHQ's newest copy of Billable's data (0: none).
    pub data_version: u32,
    pub at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    News(News),
    /// The token isn't taken.
    Refused,
    /// This FeedHQ has no quick check (yet).
    Unavailable,
    /// Couldn't reach it.
    Failed,
}

pub fn ask(http: &ureq::Agent, source: &Source, token: &str) -> Answer {
    let res = http
        .post(&source.url)
        .header("apikey", &source.key)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .send(json!({ "p_token": token }).to_string().as_bytes());
    let Ok(mut res) = res else { return Answer::Failed };
    match res.status().as_u16() {
        200 => {
            let v: Value = res.body_mut().read_to_string().ok().and_then(|b| serde_json::from_str(&b).ok()).unwrap_or(Value::Null);
            match v.get("status").and_then(Value::as_str) {
                Some("ok") => Answer::News(News {
                    waiting: v.get("waiting").and_then(Value::as_bool).unwrap_or(false),
                    actions: v.get("actions").and_then(Value::as_bool).unwrap_or(false),
                    data_version: v.get("data_version").and_then(Value::as_u64).unwrap_or(0) as u32,
                    at: Instant::now(),
                }),
                Some("unauthorized") => Answer::Refused,
                _ => Answer::Unavailable,
            }
        }
        400..=404 => Answer::Unavailable,
        _ => Answer::Failed,
    }
}

static LATEST: Mutex<Option<News>> = Mutex::new(None);

pub(crate) fn publish(news: Option<News>) {
    if let Ok(mut latest) = LATEST.lock() {
        *latest = news;
    }
}

/// The last answer, while it's fresh. None: the quick check isn't running, so
/// check on a timer as before.
pub fn latest() -> Option<News> {
    LATEST.lock().ok().and_then(|latest| *latest).filter(|news| news.at.elapsed() < FRESH_FOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_needs_https_and_a_key() {
        let from = |url: &str, key: &str| Source::from_reply(&json!({ "pulse": { "url": url, "key": key } }));
        assert!(from("https://p.supabase.co/rest/v1/rpc/agent_mac_pulse", "k").is_some());
        assert!(from("http://127.0.0.1:9/x", "k").is_some());
        assert!(from("http://p.supabase.co/x", "k").is_none());
        assert!(from("http://127.0.0.1.evil.example/x", "k").is_none());
        assert!(from("https://p.supabase.co/x", "").is_none());
        assert!(Source::from_reply(&json!({ "ok": true })).is_none());
    }
}
