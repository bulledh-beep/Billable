//! FeedHQ's own Chrome profile on this Mac.
//!
//! Chats with Chrome on drive a profile called FeedHQ, with its own tabs,
//! history and sign-ins, apart from the person's browsing. It's a profile in
//! the same Chrome, so Claude in Chrome, take-over and saved logins work in
//! it as they do anywhere.
//!
//! The person sets it up once per Mac (Agents → Tools): Billable opens the
//! profile on Claude in Chrome's store page, they add it and sign in. From
//! then on chats use it (`chrome_pick.rs`). On a Mac where it isn't set up,
//! nothing changes.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::json;

use crate::chrome_pick::{self, EXTENSION_ID};

/// The profile's folder in Chrome's own, and the name Chrome shows for it.
pub const PROFILE: &str = "FeedHQ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not a Mac with Chrome.
    Unsupported,
    Off,
    /// Made, but Claude in Chrome isn't in it yet.
    NeedsExtension,
    Ready,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            State::Unsupported => "unsupported",
            State::Off => "off",
            State::NeedsExtension => "needs_extension",
            State::Ready => "ready",
        }
    }
}

pub fn state() -> State {
    match chrome_pick::chrome_dir() {
        Some(dir) if installed() => state_in(&dir),
        _ => State::Unsupported,
    }
}

fn installed() -> bool {
    let home = crate::util::home_dir().map(|h| h.join("Applications/Google Chrome.app"));
    Path::new("/Applications/Google Chrome.app").exists() || home.is_some_and(|p| p.exists())
}

pub fn state_in(chrome: &Path) -> State {
    let dir = chrome.join(PROFILE);
    if !dir.is_dir() {
        return State::Off;
    }
    // The extension writes here once it has run and has something to keep.
    let kept = std::fs::read_dir(dir.join("Local Extension Settings").join(EXTENSION_ID)).is_ok_and(|mut d| d.next().is_some());
    if kept {
        State::Ready
    } else {
        State::NeedsExtension
    }
}

/// Make the profile's folder with its name, and Chrome's own password saving
/// off (saved logins live in Billable's vault). Never touches one that exists.
pub fn seed(chrome: &Path) -> std::io::Result<PathBuf> {
    let dir = chrome.join(PROFILE);
    if !dir.exists() {
        std::fs::create_dir_all(&dir)?;
        let prefs = json!({
            "profile": { "name": PROFILE, "password_manager_enabled": false },
            "credentials_enable_service": false,
            "browser": { "has_seen_welcome_page": true },
        });
        std::fs::write(dir.join("Preferences"), prefs.to_string())?;
    }
    Ok(dir)
}

/// Open a window of the profile, on `url` when there is one.
pub fn open(url: Option<&str>) {
    let mut c = Command::new("/usr/bin/open");
    c.args(["-na", "Google Chrome", "--args", &format!("--profile-directory={PROFILE}"), "--no-first-run", "--no-default-browser-check"]);
    if let Some(u) = url {
        c.arg(u);
    }
    let _ = crate::process::run_with_timeout(&mut c, std::time::Duration::from_secs(30));
}

/// Set it up: make it if it isn't there, and open it on the step that's left.
pub fn set_up() -> Result<State, String> {
    if state() == State::Unsupported {
        return Err("Google Chrome isn't on this Mac.".into());
    }
    let dir = chrome_pick::chrome_dir().ok_or("Google Chrome isn't on this Mac.")?;
    seed(&dir).map_err(|e| format!("Couldn't make the profile: {e}"))?;
    let now = state_in(&dir);
    let store = format!("https://chromewebstore.google.com/detail/{EXTENSION_ID}");
    open((now != State::Ready).then_some(store.as_str()));
    Ok(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goes_from_off_to_ready_and_never_rewrites_a_profile() {
        let chrome = std::env::temp_dir().join(format!("billable-own-{}", crate::util::new_id("c")));
        std::fs::create_dir_all(chrome.join("Default/Local Extension Settings").join(EXTENSION_ID)).unwrap();
        assert_eq!(state_in(&chrome), State::Off);
        let dir = seed(&chrome).unwrap();
        assert_eq!(state_in(&chrome), State::NeedsExtension);
        let prefs: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("Preferences")).unwrap()).unwrap();
        assert_eq!(prefs["profile"]["name"], "FeedHQ");
        assert_eq!(prefs["credentials_enable_service"], false);
        std::fs::write(dir.join("Preferences"), "theirs").unwrap();
        seed(&chrome).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("Preferences")).unwrap(), "theirs");
        let kept = dir.join("Local Extension Settings").join(EXTENSION_ID);
        std::fs::create_dir_all(&kept).unwrap();
        assert_eq!(state_in(&chrome), State::NeedsExtension);
        std::fs::write(kept.join("000003.log"), b"x").unwrap();
        assert_eq!(state_in(&chrome), State::Ready);
        std::fs::remove_dir_all(&chrome).unwrap();
    }
}
