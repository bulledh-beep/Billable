//! "Install updates automatically" (Settings → Updates), for a Mac nobody
//! sits at. With it on, Billable looks for a new release every minute
//! (and straight away when the switch goes on) and,
//! when there is one, installs it and relaunches by itself, the same way
//! "Install and relaunch" does (`updater::install`). It waits until that is
//! safe:
//!
//! - no agent is working (a job would be cut off mid-step);
//! - Billable's data isn't being saved to or brought in from FeedHQ;
//! - nobody has touched the keyboard or mouse for 2 minutes, so it never
//!   restarts under someone's hands.
//!
//! A running timer is no reason to wait: it lives in the database and keeps
//! counting across the relaunch. Texting, agents, phone sync and data sync
//! all start again on their own when Billable opens. The choice is this
//! Mac's own (`ui-prefs.json`, never copied between Macs).

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use gpui::{App, AsyncApp};

use crate::{services::updater, store};

/// The first look, a little after launch.
const FIRST_CHECK: Duration = Duration::from_secs(60);
/// Between looks while there is nothing new (a 304 from GitHub, free).
const EVERY: Duration = Duration::from_secs(60);
/// How often the loop wakes to see whether a look is due (or the switch
/// just went on).
const TICK: Duration = Duration::from_secs(15);
/// Between tries while an update is waiting for a safe moment.
const WHILE_WAITING: Duration = Duration::from_secs(60);
/// How long the Mac must have been left alone.
/// After the install helper itself was refused (the app quit and came back
/// on the old version), wait this long before quitting for it again.
const AFTER_REFUSAL: Duration = Duration::from_secs(15 * 60);
const IDLE_FOR_SECS: f64 = 2.0 * 60.0;

/// Where an automatic update stands, for Settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    /// A new version is waiting for a safe moment.
    Waiting { version: String, why: Wait },
    /// Installing failed (it tries again).
    Failed { version: String, error: String },
}

impl Note {
    pub fn line(&self) -> String {
        match self {
            Note::Waiting { version, why } => format!(
                "{version} installs {}",
                match why {
                    Wait::AgentsWorking => "when no agent is working",
                    Wait::DataSyncing => "when data sync finishes",
                    Wait::InUse => "once this Mac is left alone for 2 minutes",
                }
            ),
            Note::Failed { version, error } => format!("Couldn't install {version}: {error}"),
        }
    }
}

static NOTE: Mutex<Option<Note>> = Mutex::new(None);

/// Where an automatic update stands now, if anywhere.
pub fn note() -> Option<Note> {
    NOTE.lock().ok().and_then(|n| n.clone())
}

fn set_note(note: Option<Note>, cx: &mut AsyncApp) {
    let changed = NOTE.lock().map(|mut n| std::mem::replace(&mut *n, note.clone()) != note).unwrap_or(false);
    if changed {
        cx.update(|cx| cx.refresh_windows());
    }
}

/// Whether this Mac installs updates by itself.
pub fn enabled(cx: &App) -> bool {
    store::store(cx).prefs.auto_update == Some(true)
}

pub fn set_enabled(on: bool, cx: &mut App) {
    let s = cx.global_mut::<store::Store>();
    s.prefs.auto_update = Some(on);
    s.save_prefs();
    cx.refresh_windows();
}

/// Why an update that is ready hasn't been installed yet, or None.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    AgentsWorking,
    DataSyncing,
    InUse,
}

/// What's in the way right now, if anything.
pub fn blocker(agents_working: usize, data_busy: bool, idle_secs: Option<f64>) -> Option<Wait> {
    if agents_working > 0 {
        Some(Wait::AgentsWorking)
    } else if data_busy {
        Some(Wait::DataSyncing)
    } else if idle_secs.is_some_and(|s| s < IDLE_FOR_SECS) {
        // An unknown idle time (ioreg failed) doesn't block: a Mac nobody
        // sits at is exactly the one this is for.
        Some(Wait::InUse)
    } else {
        None
    }
}

/// Windows: seconds since the last keyboard or mouse input (GetLastInputInfo).
#[cfg(windows)]
fn idle_seconds() -> Option<f64> {
    use windows_sys::Win32::{System::SystemInformation::GetTickCount, UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO}};
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: a correctly sized LASTINPUTINFO.
    if unsafe { GetLastInputInfo(&mut info) } == 0 {
        return None;
    }
    let now = unsafe { GetTickCount() };
    Some(now.wrapping_sub(info.dwTime) as f64 / 1000.0)
}

/// Seconds since the last keyboard or mouse input (IOHIDSystem's
/// HIDIdleTime, in nanoseconds).
#[cfg(not(windows))]
fn idle_seconds() -> Option<f64> {
    let out = std::process::Command::new("/usr/sbin/ioreg").args(["-c", "IOHIDSystem", "-d", "4"]).output().ok()?;
    parse_idle(&String::from_utf8_lossy(&out.stdout))
}

#[cfg_attr(windows, allow(dead_code))]
fn parse_idle(ioreg: &str) -> Option<f64> {
    let line = ioreg.lines().find(|l| l.contains("\"HIDIdleTime\""))?;
    let value = line.rsplit('=').next()?.trim();
    let nanos: f64 = value.parse().ok()?;
    Some(nanos / 1_000_000_000.0)
}

/// Start the loop (once, from main). It does nothing while the switch is off.
pub fn start(cx: &mut App) {
    if !updater::can_install() {
        return;
    }
    cx.spawn(async move |cx: &mut AsyncApp| {
        let mut due = Instant::now() + FIRST_CHECK;
        // The last install was refused: say why, and don't quit again
        // every minute while nothing has changed.
        if let Some(error) = updater::take_failed_install() {
            eprintln!("[billable] last update didn't install: {error}");
            let version = updater::cached().and_then(|s| s.latest_version).unwrap_or_else(|| "the update".into());
            set_note(Some(Note::Failed { version, error }), cx);
            due = Instant::now() + AFTER_REFUSAL;
        }
        let mut was_on = cx.update(|cx| enabled(cx));
        loop {
            cx.background_executor().timer(TICK).await;
            let on = cx.update(|cx| enabled(cx));
            // Just switched on: look now.
            if on && !was_on {
                due = Instant::now();
            }
            was_on = on;
            if !on {
                set_note(None, cx);
                continue;
            }
            if Instant::now() < due {
                continue;
            }
            due = Instant::now() + EVERY;
            let check = cx.update(|cx| updater::check(true, cx));
            let Ok(status) = check.await else { continue };
            let Some(url) = status.download_url.clone().filter(|_| status.update_available) else {
                set_note(None, cx);
                continue;
            };
            let version = status.latest_version.clone().unwrap_or_default();

            let idle = cx.background_executor().spawn(async { idle_seconds() }).await;
            let working = crate::services::agents::status().map_or(0, |s| s.working);
            let busy = crate::services::datasync::busy();
            if let Some(why) = blocker(working, busy, idle) {
                eprintln!("[billable] update {version} waits: {why:?}");
                set_note(Some(Note::Waiting { version, why }), cx);
                due = Instant::now() + WHILE_WAITING;
                continue;
            }
            // The switch could have gone off while we looked.
            if !cx.update(|cx| enabled(cx)) {
                continue;
            }
            eprintln!("[billable] installing {version} by itself");
            set_note(None, cx);
            let install = cx.update(|cx| updater::install(url, |_, _| {}, cx));
            if let Err(e) = install.await {
                eprintln!("[billable] automatic update failed: {e:#}");
                // A refusal is found before anything downloads or quits, so
                // looking again each minute picks up the switch soon after.
                set_note(Some(Note::Failed { version, error: format!("{e}") }), cx);
                due = Instant::now() + WHILE_WAITING;
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_agents_data_and_a_quiet_mac() {
        assert_eq!(blocker(1, false, Some(3600.0)), Some(Wait::AgentsWorking));
        assert_eq!(blocker(0, true, Some(3600.0)), Some(Wait::DataSyncing));
        assert_eq!(blocker(0, false, Some(30.0)), Some(Wait::InUse));
        assert_eq!(blocker(0, false, Some(121.0)), None);
        assert_eq!(blocker(0, false, None), None);
    }

    #[test]
    fn says_what_an_update_waits_for() {
        assert_eq!(Note::Waiting { version: "2.8.4".into(), why: Wait::AgentsWorking }.line(), "2.8.4 installs when no agent is working");
        assert_eq!(Note::Waiting { version: "2.8.4".into(), why: Wait::InUse }.line(), "2.8.4 installs once this Mac is left alone for 2 minutes");
        assert_eq!(Note::Failed { version: "2.8.4".into(), error: "No space".into() }.line(), "Couldn't install 2.8.4: No space");
    }

    #[test]
    fn reads_idle_time_from_ioreg() {
        let sample = "    | |   \"HIDIdleTime\" = 754123456789\n    | |   \"HIDKeyboardModifierMappingPairs\" = ()";
        assert_eq!(parse_idle(sample).map(|s| s.round()), Some(754.0));
        assert_eq!(parse_idle("nothing"), None);
    }
}
