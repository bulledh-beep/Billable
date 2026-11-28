//! The plan meter and "run when limits reset" (PROTOCOL.md, "Limits").
//!
//! Claude Code says where the person's plan stands on its stream
//! (`rate_limit_event`) during turns they started; nothing is asked for on
//! its own. A message can be scheduled for a time (usually when a limit
//! resets): the engine sends it then, as if the person had sent it, because
//! they did ask for it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One window of a plan's limits, as the agent last reported it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Limit {
    pub agent: String,
    /// "five_hour", "seven_day", "seven_day_opus", ... ("" when unsaid).
    pub kind: String,
    /// "ok", "warning" or "reached".
    pub status: String,
    pub resets_at: Option<String>,
    /// How much of the window is used, 0 to 1, when the agent says.
    pub used: Option<f64>,
    pub updated_at: String,
}

/// A message to send to a chat at a set time.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    pub thread_id: String,
    pub text: String,
    pub at: String,
}

/// The farthest ahead a message can be scheduled.
pub const MAX_AHEAD_SECS: i64 = 8 * 24 * 3600;
/// A schedule found more than this late (Billable was closed) isn't sent.
pub const STALE_SECS: i64 = 3600;

fn iso(secs: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(secs, 0).map(crate::util::iso)
}

/// Seconds since the epoch of an ISO time.
pub fn secs(at: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(at).ok().map(|t| t.timestamp())
}

/// A `rate_limit_event` line from Claude Code.
pub fn from_claude(v: &Value, now: &str) -> Option<Limit> {
    let info = v.get("rate_limit_info")?;
    let status = match info.get("status").and_then(Value::as_str)? {
        "allowed" => "ok",
        "allowed_warning" => "warning",
        "rejected" => "reached",
        _ => return None,
    };
    let resets_at = info.get("resetsAt").and_then(Value::as_i64).and_then(|s| iso(if s > 10_000_000_000 { s / 1000 } else { s }));
    let used = info.get("utilization").and_then(Value::as_f64).map(|u| if u > 1.0 { u / 100.0 } else { u }).map(|u| u.clamp(0.0, 1.0));
    Some(Limit {
        agent: "claude".into(),
        kind: info.get("rateLimitType").and_then(Value::as_str).unwrap_or("").to_string(),
        status: status.into(),
        resets_at,
        used,
        updated_at: now.to_string(),
    })
}

/// Keeps the newest word on each window (an unsaid window counts as one).
pub fn merge(limits: &mut Vec<Limit>, next: Limit) {
    limits.retain(|l| !(l.agent == next.agent && l.kind == next.kind));
    limits.push(next);
}

/// Why a schedule can't be made, if it can't.
pub fn check(text: &str, at: &str, now_secs: i64) -> Result<i64, &'static str> {
    if text.trim().is_empty() {
        return Err("Write a message first.");
    }
    let Some(when) = secs(at) else {
        return Err("That time isn't one Billable understands.");
    };
    if when <= now_secs {
        return Err("Pick a time that hasn't passed.");
    }
    if when - now_secs > MAX_AHEAD_SECS {
        return Err("Pick a time within the next week.");
    }
    Ok(when)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_claude_limits() {
        let l = from_claude(&json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1795885200,"rateLimitType":"five_hour","utilization":0.82}}), "now").unwrap();
        assert_eq!(l.status, "warning");
        assert_eq!(l.kind, "five_hour");
        assert_eq!(l.resets_at.as_deref(), Some("2026-11-28T17:00:00.000Z"));
        assert_eq!(l.used, Some(0.82));
        let plain = from_claude(&json!({"rate_limit_info":{"status":"allowed"}}), "now").unwrap();
        assert_eq!((plain.status.as_str(), plain.kind.as_str(), plain.resets_at, plain.used), ("ok", "", None, None));
        assert_eq!(from_claude(&json!({"rate_limit_info":{"status":"rejected","utilization":97}}), "now").unwrap().used, Some(0.97));
        assert!(from_claude(&json!({"rate_limit_info":{"status":"mystery"}}), "now").is_none());
        assert!(from_claude(&json!({}), "now").is_none());
    }

    #[test]
    fn keeps_one_word_per_window() {
        let mut all = Vec::new();
        let l = |kind: &str, status: &str| Limit { agent: "claude".into(), kind: kind.into(), status: status.into(), resets_at: None, used: None, updated_at: "now".into() };
        merge(&mut all, l("five_hour", "ok"));
        merge(&mut all, l("seven_day", "ok"));
        merge(&mut all, l("five_hour", "reached"));
        assert_eq!(all.len(), 2);
        assert_eq!(all.iter().find(|x| x.kind == "five_hour").unwrap().status, "reached");
    }

    #[test]
    fn checks_schedules() {
        let now = secs("2026-11-28T20:00:00.000Z").unwrap();
        assert_eq!(check("go", "2026-11-28T23:00:00.000Z", now), Ok(now + 3 * 3600));
        assert!(check(" ", "2026-11-28T23:00:00.000Z", now).is_err());
        assert!(check("go", "2026-11-28T19:00:00.000Z", now).is_err());
        assert!(check("go", "2026-12-28T19:00:00.000Z", now).is_err());
        assert!(check("go", "tomorrow", now).is_err());
    }
}
