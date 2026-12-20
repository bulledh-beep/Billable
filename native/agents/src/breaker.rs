//! The send breaker: a last guard against a runaway loop texting people.
//!
//! FeedHQ already keeps replies short and few. If Billable is still asked to
//! send more than `LIMIT` texts within `WINDOW` with no new text coming in
//! from a person, something is wrong (a loop, a bug): every send stops and
//! the Mac reports why, until a person texts again or `COOL_OFF` passes.
//!
//! The count is per person. Since texts go as a few short bubbles each, a
//! morning text to three people is a dozen sends in ten seconds and nothing
//! is wrong; a dozen to one person is. Everyone together still stops at
//! `BUSY_LIMIT`.

use std::time::{Duration, Instant};

/// More than this many sends to one person in `WINDOW` with nothing coming
/// in trips it.
pub const LIMIT: usize = 8;
pub const WINDOW: Duration = Duration::from_secs(10);
/// The most in `WINDOW` to everyone together, and to one person straight
/// after someone texted in.
pub const BUSY_LIMIT: usize = 24;
/// It closes again by itself after this long, or as soon as someone texts.
pub const COOL_OFF: Duration = Duration::from_secs(5 * 60);

pub const TRIPPED: &str = "Billable stopped sending texts: far too many went out in a few seconds with nobody texting in. It starts again when someone texts the Mac, or in 5 minutes.";

#[derive(Debug, Default)]
pub struct SendBreaker {
    sends: Vec<(Instant, String)>,
    last_in: Option<Instant>,
    tripped_at: Option<Instant>,
}

impl SendBreaker {
    /// A person texted in: the breaker closes and counting starts over.
    pub fn inbound(&mut self, now: Instant) {
        self.last_in = Some(now);
        self.tripped_at = None;
        self.sends.clear();
    }

    /// Whether a send may go now, with every send counted as to one person.
    pub fn allow(&mut self, now: Instant) -> bool {
        self.allow_to(now, "")
    }

    /// Whether a send to `to` may go now. Counts it when it may.
    pub fn allow_to(&mut self, now: Instant, to: &str) -> bool {
        if let Some(at) = self.tripped_at {
            if now.duration_since(at) < COOL_OFF {
                return false;
            }
            self.tripped_at = None;
            self.sends.clear();
        }
        self.sends.retain(|(t, _)| now.duration_since(*t) < WINDOW);
        // Someone just texted: a burst of answers is fine (a brief to everyone, a long reply in
        // bubbles), but a text in can't open the gate for good, or a loop that echoes back to the
        // Mac would keep it open forever. Busy, it still trips at BUSY_LIMIT.
        let fresh_in = self.last_in.is_some_and(|t| now.duration_since(t) < WINDOW);
        let limit = if fresh_in { BUSY_LIMIT } else { LIMIT };
        let to_them = self.sends.iter().filter(|(_, who)| who == to).count();
        if to_them >= limit || self.sends.len() >= BUSY_LIMIT {
            self.tripped_at = Some(now);
            return false;
        }
        self.sends.push((now, to.to_string()));
        true
    }

    pub fn tripped(&self) -> bool {
        self.tripped_at.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_with_nobody_texting_trips_it() {
        let mut b = SendBreaker::default();
        let t0 = Instant::now();
        for n in 0..LIMIT {
            assert!(b.allow(t0 + Duration::from_millis(n as u64 * 100)), "send {n}");
        }
        assert!(!b.allow(t0 + Duration::from_secs(1)));
        assert!(b.tripped());
        // Still held a minute later.
        assert!(!b.allow(t0 + Duration::from_secs(60)));
        // A person texting closes it.
        b.inbound(t0 + Duration::from_secs(61));
        assert!(b.allow(t0 + Duration::from_secs(61)));
    }

    #[test]
    fn bubbles_to_several_people_at_once_are_fine() {
        // A morning text: four bubbles each to three people, inside ten seconds.
        let mut b = SendBreaker::default();
        let t0 = Instant::now();
        for n in 0..12u64 {
            assert!(b.allow_to(t0 + Duration::from_millis(n * 700), ["a", "b", "c"][(n % 3) as usize]), "send {n}");
        }
        assert!(!b.tripped());
        // One person still can't get more than LIMIT.
        let mut b = SendBreaker::default();
        for n in 0..LIMIT {
            assert!(b.allow_to(t0 + Duration::from_millis(n as u64 * 100), "a"));
        }
        assert!(b.allow_to(t0 + Duration::from_secs(1), "b"));
        assert!(!b.allow_to(t0 + Duration::from_secs(1), "a"));
        // And everyone together stops at BUSY_LIMIT.
        let mut b = SendBreaker::default();
        let sent = (0..100u64).filter(|n| b.allow_to(t0 + Duration::from_millis(n * 50), &format!("p{}", n % 10))).count();
        assert_eq!(sent, BUSY_LIMIT);
    }

    #[test]
    fn it_closes_by_itself_after_the_cool_off() {
        let mut b = SendBreaker::default();
        let t0 = Instant::now();
        for _ in 0..LIMIT {
            b.allow(t0);
        }
        assert!(!b.allow(t0));
        assert!(b.allow(t0 + COOL_OFF + Duration::from_secs(1)));
    }

    #[test]
    fn sends_spread_out_never_trip_it() {
        let mut b = SendBreaker::default();
        let t0 = Instant::now();
        for n in 0..100u64 {
            assert!(b.allow(t0 + Duration::from_secs(n * 2)));
        }
    }

    #[test]
    fn answers_right_after_a_text_are_fine() {
        let mut b = SendBreaker::default();
        let t0 = Instant::now();
        b.inbound(t0);
        for n in 0..(LIMIT + 3) {
            assert!(b.allow(t0 + Duration::from_millis(n as u64 * 100)));
        }
    }

    #[test]
    fn a_text_in_raises_the_limit_but_never_lifts_it() {
        let mut b = SendBreaker::default();
        let t0 = Instant::now();
        b.inbound(t0);
        let mut sent = 0;
        for n in 0..100 {
            if b.allow(t0 + Duration::from_millis(n * 50)) {
                sent += 1;
            }
        }
        assert_eq!(sent, BUSY_LIMIT);
        assert!(b.tripped());
    }
}
