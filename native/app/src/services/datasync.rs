//! Billable's data on every Mac signed in to the same FeedHQ account.
//!
//! The rules and the file work are in `billable_core::datasync`; this is
//! the HTTP (`/api/billable/data`, with the phone connection's token) and
//! the timing. About every 30 seconds, and a few seconds after anything
//! changes here, Billable checks FeedHQ's newest copy and either does
//! nothing, saves this Mac's data as the next version, brings the newer copy
//! in, or (when this Mac and another both changed something) waits for the
//! person to choose in Settings. A copy is only ever brought in after every
//! database it replaces has been backed up.
//!
//! It also keeps two cookies current in FeedHQ's view: `billable_device`
//! (this Mac's id) and `billable_linked` (whether this Mac is connected), so
//! FeedHQ can connect a new Mac as soon as the person signs in there.

use std::{cell::RefCell, path::PathBuf, time::Duration};

use billable_core::{
    datasync::{self, Remote, Step, SyncState as Saved},
    profiles::Profiles,
    Clock, Db,
};
use gpui::{App, AsyncApp};
use serde_json::Value;

use crate::{
    components::{toast_error, toast_success},
    services::phone,
    store::{self, Store},
};

/// How often Billable checks for another Mac's changes.
const CHECK_MS: i64 = 30_000;
/// The same while the quick check watches for them (`billable_agents::pulse`):
/// it says when there's a new copy, so this is only a safety net.
const WATCHED_CHECK_MS: i64 = 10 * 60_000;
/// After a change here, wait this long for more before saving.
const SETTLE_MS: i64 = 4_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Not connected to FeedHQ.
    Off,
    /// "Billable data: Off" on this Mac.
    Stopped,
    Checking,
    /// The same as FeedHQ's newest copy.
    InStep,
    Saving,
    Bringing,
    /// This Mac and another both changed something.
    Conflict,
    /// FeedHQ can't keep copies yet.
    Unavailable,
    Offline,
    Error,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub state: State,
    pub synced_at: Option<String>,
    /// The other Mac's name, when there's a choice to make.
    pub other: Option<String>,
    /// The choice is about a Mac that never synced and has data of its own.
    pub first_time: bool,
    pub message: Option<String>,
}

impl Default for Status {
    fn default() -> Self {
        Status { state: State::Off, synced_at: None, other: None, first_time: false, message: None }
    }
}

/// What the person picked when both Macs changed something.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Choice {
    KeepThisMac,
    UseOther,
}

#[derive(Default)]
struct Run {
    started: bool,
    busy: bool,
    status: Status,
    next_check_at: i64,
    last_rev: u64,
    changed_at: Option<i64>,
    choice: Option<Choice>,
    /// What the view's cookies last said.
    linked_cookie: Option<bool>,
    /// The newest copy the quick check has told of.
    told_version: Option<u32>,
    /// The next check was put off because the quick check is watching.
    watched: bool,
}

thread_local! {
    static RUN: RefCell<Run> = RefCell::new(Run::default());
}

fn with<R>(f: impl FnOnce(&mut Run) -> R) -> R {
    RUN.with(|r| f(&mut r.borrow_mut()))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn status() -> Status {
    with(|r| r.status.clone())
}

/// Saving to or bringing in from FeedHQ right now.
pub fn busy() -> bool {
    with(|r| r.busy)
}

fn set_status(cx: &mut App, f: impl FnOnce(&mut Status)) {
    with(|r| f(&mut r.status));
    cx.refresh_windows();
}

/// Check now (Settings' Sync now).
pub fn check_now() {
    with(|r| r.next_check_at = 0);
}

/// Settle a conflict: keep this Mac's data (FeedHQ keeps the other as an
/// older version) or bring the other Mac's in (this Mac's is backed up).
pub fn choose(choice: Choice) {
    with(|r| {
        r.choice = Some(choice);
        r.next_check_at = 0;
    });
}

fn data_dir(cx: &App) -> PathBuf {
    store::store(cx).dir.clone()
}

fn profiles(cx: &App) -> Profiles {
    Profiles::new(data_dir(cx), Clock::system())
}

/// This Mac's id (see `billable_core::datasync::device_id`).
pub fn device_id() -> String {
    datasync::device_id(&billable_core::profiles::user_data_dir())
}

/// JavaScript that sets `billable_linked` on FeedHQ's pages: whether this
/// Mac has its FeedHQ connection, so FeedHQ connects a Mac that doesn't.
/// `if_unset` leaves an existing value alone: the view's start-up script
/// runs on every page, and must not put back a value from before.
pub fn linked_script(origins: &[String], linked: bool, if_unset: bool) -> String {
    let set = format!(
        "document.cookie='billable_linked={}; path=/; max-age=31536000; samesite=lax'+(location.protocol==='https:'?'; secure':'')",
        if linked { 1 } else { 0 }
    );
    let set = if if_unset { format!("if(document.cookie.indexOf('billable_linked=')<0){{{set}}}") } else { set };
    format!(
        "try{{if({}.includes(location.origin)){{{set}}}}}catch(e){{}}",
        serde_json::to_string(origins).unwrap_or_else(|_| "[]".into())
    )
}

/// Whether this Mac has its FeedHQ connection (for the cookie).
pub fn linked() -> bool {
    phone::remote_credentials().1.is_some()
}

/// Start (idempotent). Runs on the main thread; the slow parts go to the
/// background.
pub fn start(cx: &mut App) {
    if with(|r| std::mem::replace(&mut r.started, true)) {
        return;
    }
    with(|r| {
        r.next_check_at = now_ms() + 3_000;
        r.last_rev = store::rev(cx);
    });
    cx.spawn(async move |cx: &mut AsyncApp| loop {
        cx.background_executor().timer(Duration::from_millis(500)).await;
        cx.update(loop_step);
    })
    .detach();
}

fn loop_step(cx: &mut App) {
    // Keep the view's cookies in step with the connection.
    let is_linked = linked();
    if with(|r| r.linked_cookie) != Some(is_linked) {
        let origins = crate::shell::content_hq::site_origins(&crate::shell::content_hq::home_url(cx));
        if crate::shell::content_hq::run_script(&linked_script(&origins, is_linked, false)) {
            with(|r| r.linked_cookie = Some(is_linked));
        }
    }

    let now = now_ms();
    let rev = store::rev(cx);
    let news = billable_agents::pulse::latest();
    with(|r| {
        match news {
            // Not while busy: the round in progress sets its own next check.
            Some(news) if !r.busy && r.told_version != Some(news.data_version) => {
                r.told_version = Some(news.data_version);
                r.next_check_at = r.next_check_at.min(now);
            }
            // Nobody watches any more: back to the timer.
            None if r.watched => {
                r.watched = false;
                r.told_version = None;
                r.next_check_at = r.next_check_at.min(now + CHECK_MS);
            }
            _ => {}
        }
        if rev != r.last_rev {
            r.last_rev = rev;
            r.changed_at = Some(now);
        }
        if r.changed_at.is_some_and(|at| now - at >= SETTLE_MS) {
            r.changed_at = None;
            r.next_check_at = r.next_check_at.min(now);
        }
    });
    let due = with(|r| !r.busy && now >= r.next_check_at);
    if due {
        check(cx);
    }
}

/// When to look again with nothing to do.
fn quiet_check_ms() -> i64 {
    let watched = billable_agents::pulse::latest().is_some();
    with(|r| r.watched = watched);
    if watched {
        WATCHED_CHECK_MS
    } else {
        CHECK_MS
    }
}

/// One round: where FeedHQ is, where this Mac is, and the step between.
fn check(cx: &mut App) {
    let Some((origin, token)) = phone::remote_credentials().1 else {
        with(|r| r.next_check_at = now_ms() + 5_000);
        if status().state != State::Off {
            set_status(cx, |s| *s = Status::default());
        }
        return;
    };
    // "Billable data: Off" for this Mac (FeedHQ's What each Mac does).
    let mode = phone::mac_roles().map(|m| m.data).unwrap_or_else(|| "sync".into());
    if mode == "off" {
        with(|r| r.next_check_at = now_ms() + 30_000);
        if status().state != State::Stopped {
            set_status(cx, |s| {
                *s = Status::default();
                s.state = State::Stopped;
            });
        }
        return;
    }
    with(|r| r.busy = true);
    if matches!(status().state, State::Off | State::Stopped | State::Error | State::Offline) {
        set_status(cx, |s| s.state = State::Checking);
    }
    let profiles = profiles(cx);
    let dir = data_dir(cx);
    let choice = with(|r| r.choice.take());
    let work = cx.background_executor().spawn(async move {
        let remote = fetch_remote(&origin, &token)?;
        let local = datasync::data_hash(&profiles)?;
        let saved = datasync::load_state(&dir);
        let blank = datasync::is_blank(&profiles);
        Ok::<_, anyhow::Error>((origin, token, remote, local, saved, blank))
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = work.await;
        cx.update(|cx| {
            let next = match result {
                Ok((origin, token, remote, local, saved, blank)) => act(cx, origin, token, remote, local, saved, blank, choice),
                Err(e) => fail(cx, e),
            };
            if let Some(ms) = next {
                with(|r| {
                    r.busy = false;
                    r.next_check_at = now_ms() + ms;
                });
            }
        });
    })
    .detach();
}

/// FeedHQ's answer about its newest copy.
enum RemoteState {
    Copy(Option<Remote>),
    Unavailable,
    Refused,
}

fn fetch_remote(origin: &str, token: &str) -> anyhow::Result<RemoteState> {
    let mut res = agent()
        .get(format!("{origin}/api/billable/data"))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .call()?;
    let status = res.status().as_u16();
    let body = res.body_mut().read_to_string().unwrap_or_default();
    match status {
        200 => {
            let json: Value = serde_json::from_str(&body)?;
            let copy = json.get("copy").filter(|c| !c.is_null()).map(|c| serde_json::from_value::<Remote>(c.clone())).transpose()?;
            Ok(RemoteState::Copy(copy))
        }
        401 => Ok(RemoteState::Refused),
        404 => Ok(RemoteState::Unavailable),
        s => anyhow::bail!("FeedHQ answered {s}"),
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .user_agent(format!("Billable/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn fail(cx: &mut App, e: anyhow::Error) -> Option<i64> {
    eprintln!("[datasync] {e}");
    set_status(cx, |s| {
        s.state = State::Offline;
        s.message = Some("Couldn\u{2019}t reach FeedHQ. Billable will keep trying.".into());
    });
    Some(60_000)
}

#[allow(clippy::too_many_arguments)]
fn act(cx: &mut App, origin: String, token: String, remote: RemoteState, local: String, saved: Saved, blank: bool, choice: Option<Choice>) -> Option<i64> {
    let remote = match remote {
        RemoteState::Copy(r) => r,
        RemoteState::Unavailable => {
            set_status(cx, |s| {
                s.state = State::Unavailable;
                s.message = None;
            });
            return Some(10 * 60_000);
        }
        RemoteState::Refused => {
            // Phone sync notices too and forgets the connection.
            set_status(cx, |s| *s = Status::default());
            return Some(30_000);
        }
    };
    let mut step = datasync::decide(&saved, &local, remote.as_ref(), blank);
    // A backup copy never sends.
    let backup = phone::mac_roles().is_some_and(|m| m.data == "backup");
    if backup {
        step = datasync::for_backup(step, remote.as_ref());
    }
    if let (Step::Conflict { .. }, Some(choice), Some(r)) = (&step, choice, remote.as_ref()) {
        step = match choice {
            Choice::KeepThisMac => Step::Upload { base: r.version },
            Choice::UseOther => Step::Download { version: r.version },
        };
    }
    let dir = data_dir(cx);
    match step {
        Step::Nothing => {
            in_step(cx, saved.synced_at.clone().or_else(|| Some(now_iso())));
            Some(quiet_check_ms())
        }
        Step::Adopt { version, hash } => {
            remember(&dir, version, hash);
            in_step(cx, Some(now_iso()));
            Some(quiet_check_ms())
        }
        Step::Conflict { first_time } => {
            let other = remote.as_ref().and_then(|r| r.device_label.clone()).unwrap_or_else(|| "your other Mac".into());
            let fresh = status().state != State::Conflict;
            set_status(cx, |s| {
                s.state = State::Conflict;
                s.other = Some(other.clone());
                s.first_time = first_time;
                s.message = None;
            });
            if fresh {
                toast_error(format!("Billable changed on this Mac and on {other}. Choose which to keep in Settings."), cx);
            }
            Some(CHECK_MS)
        }
        Step::Upload { base } => {
            upload(cx, origin, token, base);
            None
        }
        Step::Download { version } => {
            let from = remote.as_ref().and_then(|r| r.device_label.clone());
            download(cx, origin, token, version, from, saved.version == 0);
            None
        }
    }
}

fn in_step(cx: &mut App, synced_at: Option<String>) {
    set_status(cx, |s| {
        s.state = State::InStep;
        s.synced_at = synced_at;
        s.other = None;
        s.first_time = false;
        s.message = None;
    });
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn remember(dir: &std::path::Path, version: u32, hash: String) {
    let state = Saved { version, hash: Some(hash), synced_at: Some(now_iso()) };
    if let Err(e) = datasync::save_state(dir, &state) {
        eprintln!("[datasync] couldn't save where this Mac is: {e}");
    }
}

fn upload(cx: &mut App, origin: String, token: String, base: u32) {
    set_status(cx, |s| s.state = State::Saving);
    let profiles = profiles(cx);
    let dir = data_dir(cx);
    let device = device_id();
    let job = cx.background_executor().spawn(async move {
        let packed = datasync::pack(&profiles)?;
        if packed.gzip.len() > datasync::MAX_PACKED_BYTES {
            return Ok(Upload::TooLarge);
        }
        let name = phone::computer_name();
        let mut res = agent()
            .put(format!("{origin}/api/billable/data"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/gzip")
            .header("Accept", "application/json")
            .header("X-Billable-Base-Version", base.to_string())
            .header("X-Billable-Hash", packed.hash.as_str())
            .header("X-Billable-Device-Id", device.as_str())
            .header("X-Billable-Device-Name", encode(&name))
            .header("X-Billable-App-Version", env!("CARGO_PKG_VERSION"))
            .send(&packed.gzip[..])?;
        let status = res.status().as_u16();
        let body: Value = serde_json::from_str(&res.body_mut().read_to_string().unwrap_or_default()).unwrap_or(Value::Null);
        Ok::<_, anyhow::Error>(match status {
            200 => {
                let version = body.get("version").and_then(Value::as_u64).unwrap_or(0) as u32;
                if version == 0 {
                    Upload::Failed("FeedHQ sent back something Billable couldn\u{2019}t read".into())
                } else {
                    datasync::save_state(&dir, &Saved { version, hash: Some(packed.hash), synced_at: Some(now_iso()) })?;
                    Upload::Saved
                }
            }
            409 => Upload::Behind,
            413 => Upload::TooLarge,
            401 => Upload::Refused,
            s => Upload::Failed(format!("FeedHQ answered {s}")),
        })
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = job.await;
        cx.update(|cx| {
            let next = match result {
                Ok(Upload::Saved) => {
                    in_step(cx, Some(now_iso()));
                    CHECK_MS
                }
                // Another Mac saved first: look again straight away.
                Ok(Upload::Behind) => 0,
                Ok(Upload::TooLarge) => {
                    set_status(cx, |s| {
                        s.state = State::Error;
                        s.message = Some("Billable\u{2019}s data is over 4 MB, too big to sync.".into());
                    });
                    30 * 60_000
                }
                Ok(Upload::Refused) => {
                    set_status(cx, |s| *s = Status::default());
                    30_000
                }
                Ok(Upload::Failed(e)) => save_failed(cx, e),
                Err(e) => save_failed(cx, e.to_string()),
            };
            with(|r| {
                r.busy = false;
                r.next_check_at = now_ms() + next;
            });
        });
    })
    .detach();
}

fn save_failed(cx: &mut App, e: String) -> i64 {
    eprintln!("[datasync] save failed: {e}");
    set_status(cx, |s| {
        s.state = State::Error;
        s.message = Some("Couldn\u{2019}t save to FeedHQ. Billable will keep trying.".into());
    });
    120_000
}

enum Upload {
    Saved,
    Behind,
    TooLarge,
    Refused,
    Failed(String),
}


/// Percent-encode a header value (names can have ’ and other non-ASCII).
fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b" -_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn download(cx: &mut App, origin: String, token: String, version: u32, from: Option<String>, first: bool) {
    set_status(cx, |s| s.state = State::Bringing);
    let profiles = profiles(cx);
    let job = cx.background_executor().spawn(async move {
        let mut res = agent()
            .get(format!("{origin}/api/billable/data?version={version}"))
            .header("Authorization", format!("Bearer {token}"))
            .call()?;
        let status = res.status().as_u16();
        if status != 200 {
            anyhow::bail!("FeedHQ answered {status}");
        }
        let gzip = res.body_mut().with_config().limit(datasync::MAX_PACKED_BYTES as u64 + 1024).read_to_vec()?;
        datasync::unpack(&profiles, &gzip)
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = job.await;
        cx.update(|cx| {
            let next = match result.and_then(|unpacked| bring_in(cx, unpacked, version)) {
                Ok(()) => {
                    in_step(cx, Some(now_iso()));
                    let from = from.unwrap_or_else(|| "your other Mac".into());
                    if first {
                        toast_success(format!("Your Billable data is here from {from}"), cx);
                    }
                    CHECK_MS
                }
                Err(e) => {
                    eprintln!("[datasync] bringing in version {version} failed: {e}");
                    set_status(cx, |s| {
                        s.state = State::Error;
                        s.message = Some(format!("Couldn\u{2019}t bring in the newer data: {e}"));
                    });
                    5 * 60_000
                }
            };
            with(|r| {
                r.busy = false;
                r.next_check_at = now_ms() + next;
                // Reopening the database moved the revision: that's not a change here.
                r.last_rev = store::rev(cx);
                r.changed_at = None;
            });
        });
    })
    .detach();
}

/// Close the open database, swap the copy in (backups first), reopen.
fn bring_in(cx: &mut App, unpacked: datasync::Unpacked, version: u32) -> anyhow::Result<()> {
    let hash = unpacked.hash.clone();
    let profiles = profiles(cx);
    let stand_in = Db::open(":memory:", Clock::system())?;
    let current = std::mem::replace(&mut cx.global_mut::<Store>().db, stand_in);
    drop(current);
    let stamp = chrono::Local::now().format("%Y-%m-%dT%H-%M-%S").to_string();
    let applied = datasync::apply(&profiles, unpacked, &stamp);
    // Whatever happened, open the (now) active profile again.
    let active = store::store(cx).profiles.get_active_profile_id();
    let reopened = store::switch_profile(&active, cx);
    applied?;
    reopened?;
    remember(&data_dir(cx), version, hash);
    Ok(())
}
