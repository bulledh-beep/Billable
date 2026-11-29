//! "Install updates automatically" (Settings → Updates), for a Mac nobody
//! sits at. With it on, Billable looks for a new release every hour and,
//! when there is one, installs it and relaunches by itself, the same way
//! "Install and relaunch" does (`updater::install`). It waits until that is
//! safe:
//!
//! - no agent is working (a job would be cut off mid-step);
//! - Billable's data isn't being saved to or brought in from FeedHQ;
//! - nobody has touched the keyboard or mouse for 10 minutes, so it never
//!   restarts under someone's hands.
//!
//! A running timer is no reason to wait: it lives in the database and keeps
//! counting across the relaunch. Texting, agents, phone sync and data sync
//! all start again on their own when Billable opens. The choice is this
//! Mac's own (`ui-prefs.json`, never copied between Macs).

use std::time::Duration;

use gpui::{App, AsyncApp};

use crate::{services::updater, store};

/// The first look, a little after launch.
const FIRST_CHECK: Duration = Duration::from_secs(3 * 60);
/// Between looks while there is nothing new.
const EVERY: Duration = Duration::from_secs(60 * 60);
/// Between tries while an update is waiting for a safe moment.
const WHILE_WAITING: Duration = Duration::from_secs(5 * 60);
/// How long the Mac must have been left alone.
const IDLE_FOR_SECS: f64 = 10.0 * 60.0;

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

/// Seconds since the last keyboard or mouse input (IOHIDSystem's
/// HIDIdleTime, in nanoseconds).
fn idle_seconds() -> Option<f64> {
    let out = std::process::Command::new("/usr/sbin/ioreg").args(["-c", "IOHIDSystem", "-d", "4"]).output().ok()?;
    parse_idle(&String::from_utf8_lossy(&out.stdout))
}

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
        let mut wait = FIRST_CHECK;
        loop {
            cx.background_executor().timer(wait).await;
            wait = EVERY;
            if !cx.update(|cx| enabled(cx)) {
                continue;
            }
            let check = cx.update(|cx| updater::check(true, cx));
            let Ok(status) = check.await else { continue };
            let Some(url) = status.download_url.clone().filter(|_| status.update_available) else { continue };

            let idle = cx.background_executor().spawn(async { idle_seconds() }).await;
            let working = crate::services::agents::status().map_or(0, |s| s.working);
            let busy = crate::services::datasync::busy();
            if let Some(why) = blocker(working, busy, idle) {
                eprintln!("[billable] update {} waits: {why:?}", status.latest_version.as_deref().unwrap_or("?"));
                wait = WHILE_WAITING;
                continue;
            }
            // The switch could have gone off while we looked.
            if !cx.update(|cx| enabled(cx)) {
                continue;
            }
            eprintln!("[billable] installing {} by itself", status.latest_version.as_deref().unwrap_or("?"));
            let install = cx.update(|cx| updater::install(url, |_, _| {}, cx));
            if let Err(e) = install.await {
                eprintln!("[billable] automatic update failed: {e:#}");
                wait = WHILE_WAITING;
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
        assert_eq!(blocker(0, false, Some(601.0)), None);
        assert_eq!(blocker(0, false, None), None);
    }

    #[test]
    fn reads_idle_time_from_ioreg() {
        let sample = "    | |   \"HIDIdleTime\" = 754123456789\n    | |   \"HIDKeyboardModifierMappingPairs\" = ()";
        assert_eq!(parse_idle(sample).map(|s| s.round()), Some(754.0));
        assert_eq!(parse_idle("nothing"), None);
    }
}
