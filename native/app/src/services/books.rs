//! The Books add-on as the app sees it: whether it's installed, the running
//! add-on, and the company file it has open.
//!
//! All the accounting is in the add-on (`billable_core::books` talks to it).
//! This runs it off the main thread and keeps what it last said for the
//! Books screen and the sidebar. Nothing from a Billable profile is sent to
//! it: the name in the company file's audit log is this computer's user
//! name.

use std::{
    cell::RefCell,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

use billable_core::books::{download, Answer, BooksAddon, CompanySummary, Engine, EngineError, Installed, Offer, Platform, TrialBalance};
use gpui::{App, AsyncApp, Task};

use crate::{
    components::{toast_error, toast_success},
    services::phone,
    store::{self, Store},
};

/// What FeedHQ offers for Settings → Add-ons' Install button.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum OfferState {
    /// Not asked yet.
    #[default]
    Unknown,
    Asking,
    /// This computer isn't connected to FeedHQ, so there's no one to ask.
    NotConnected,
    Answered(Answer),
}

/// What the Books screen shows.
#[derive(Clone, Default)]
pub struct View {
    pub installed: Option<Installed>,
    pub company: Option<CompanySummary>,
    pub trial_balance: Option<TrialBalance>,
    /// What's happening now ("Opening the company file…"), if anything.
    pub busy: Option<&'static str>,
    /// The last thing that went wrong.
    pub error: Option<String>,
    /// The build FeedHQ offers, for the Install and Update buttons.
    pub offer: OfferState,
}

impl View {
    /// The offered build, when this Billable can run it.
    pub fn offer(&self) -> Option<&Offer> {
        match &self.offer {
            OfferState::Answered(Answer::Offer(o)) if o.runs_here() => Some(o),
            _ => None,
        }
    }

    /// The offered build, when it's newer than the installed one.
    pub fn newer_offer(&self) -> Option<&Offer> {
        let installed = self.installed.as_ref()?;
        self.offer().filter(|o| o.is_newer_than(&installed.version))
    }
}

#[derive(Default)]
struct Run {
    addon: Option<BooksAddon>,
    view: View,
    /// The remembered company file was opened (or tried) this session.
    reopened: bool,
    /// When FeedHQ was last asked for the offer, and with which connection
    /// (`phone::remote_credentials`' generation).
    offer_asked: Option<(u64, Instant)>,
}

thread_local! {
    static RUN: RefCell<Run> = RefCell::new(Run::default());
}

/// The running add-on, shared with the background thread that talks to it.
/// One request at a time.
static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Run) -> R) -> R {
    RUN.with(|r| f(&mut r.borrow_mut()))
}

/// Look for the add-on (at launch).
pub fn start(cx: &mut App) {
    let addon = BooksAddon::in_user_data(&store::store(cx).dir);
    let installed = addon.installed();
    with(|r| {
        r.addon = Some(addon);
        r.view.installed = installed;
    });
}

pub fn view() -> View {
    with(|r| r.view.clone())
}

/// Whether Books is installed (the sidebar shows it only then).
pub fn installed() -> bool {
    with(|r| r.view.installed.is_some())
}

fn addon() -> Option<BooksAddon> {
    with(|r| r.addon.clone())
}

fn update(cx: &mut App, f: impl FnOnce(&mut View)) {
    with(|r| f(&mut r.view));
    cx.refresh_windows();
}

/// The name the add-on writes in the company file's audit log.
fn audit_user() -> String {
    ["USER", "USERNAME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
        .unwrap_or_else(|| "Billable".into())
}

/// Runs `f` with the add-on, starting it if it isn't running (or stopped
/// answering). Blocking: call from a background thread.
fn with_engine<T>(addon: &BooksAddon, f: impl FnOnce(&mut Engine) -> Result<T, EngineError>) -> Result<T, String> {
    let mut slot = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_none_or(|e| e.is_broken()) {
        *slot = Some(addon.start().map_err(|e| e.to_string())?);
    }
    let engine = slot.as_mut().expect("started above");
    let result = f(engine).map_err(|e| e.to_string());
    if engine.is_broken() {
        *slot = None;
    }
    result
}

/// Stops the add-on and waits for it to end. Blocking.
fn stop_engine() {
    let engine = ENGINE.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(engine) = engine {
        engine.shut_down();
    }
}

/// Opens a company file and reads its trial balance.
pub fn open_company(path: PathBuf, cx: &mut App) {
    let Some(addon) = addon() else { return };
    if view().busy.is_some() {
        return;
    }
    update(cx, |v| {
        v.busy = Some("Opening the company file…");
        v.error = None;
    });
    let user = audit_user();
    let work = cx.background_executor().spawn(async move {
        with_engine(&addon, |e| {
            let company = e.open(&path, &user)?;
            let tb = e.trial_balance(None)?;
            Ok((company, tb))
        })
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = work.await;
        cx.update(|cx| match result {
            Ok((company, tb)) => {
                remember_file(Some(company.path.clone()), cx);
                update(cx, |v| {
                    v.busy = None;
                    v.company = Some(company);
                    v.trial_balance = Some(tb);
                });
            }
            Err(e) => update(cx, |v| {
                v.busy = None;
                v.company = None;
                v.trial_balance = None;
                v.error = Some(e);
            }),
        });
    })
    .detach();
}

/// Opens the company file from last time, once a session, when the Books
/// screen is first shown.
pub fn reopen_last(cx: &mut App) {
    if !installed() || with(|r| std::mem::replace(&mut r.reopened, true)) || view().company.is_some() {
        return;
    }
    let Some(path) = store::store(cx).prefs.books_company_file.clone().map(PathBuf::from) else { return };
    if path.is_file() {
        open_company(path, cx);
    }
}

/// Reads the open file again (its trial balance as it is now).
pub fn refresh(cx: &mut App) {
    if let Some(company) = view().company {
        open_company(PathBuf::from(company.path), cx);
    }
}

/// Closes the company file. Billable won't open it next time.
pub fn close_company(cx: &mut App) {
    let Some(addon) = addon() else { return };
    remember_file(None, cx);
    update(cx, |v| {
        v.company = None;
        v.trial_balance = None;
        v.error = None;
    });
    cx.background_executor()
        .spawn(async move {
            let _ = with_engine(&addon, |e| e.close());
        })
        .detach();
}

fn remember_file(path: Option<String>, cx: &mut App) {
    let s = cx.global_mut::<Store>();
    if s.prefs.books_company_file != path {
        s.prefs.books_company_file = path;
        s.save_prefs();
    }
}

/// Installs (or replaces) the add-on from a file the person chose.
pub fn install(source: PathBuf, cx: &mut App) {
    let Some(addon) = addon() else { return };
    if view().busy.is_some() {
        return;
    }
    update(cx, |v| {
        v.busy = Some("Installing Books…");
        v.error = None;
    });
    let work = cx.background_executor().spawn(async move {
        // Windows won't replace a running program's file.
        stop_engine();
        addon.install(&source, chrono::Utc::now()).map_err(|e| e.to_string())
    });
    finish_install(work, cx);
}

/// Installs (or updates) the add-on with the build FeedHQ offers: the Install
/// button. The download is checked against the offer before anything runs it.
pub fn install_from_feedhq(cx: &mut App) {
    let Some(addon) = addon() else { return };
    let current = view();
    let Some(offer) = current.offer().cloned() else { return };
    if current.busy.is_some() {
        return;
    }
    let Some((origin, token)) = phone::remote_credentials().1 else {
        check_offer(true, cx);
        return;
    };
    update(cx, |v| {
        v.busy = Some("Getting Books from FeedHQ…");
        v.error = None;
    });
    let work = cx.background_executor().spawn(async move {
        let program = fetch_program(&origin, &token, &offer)?;
        stop_engine();
        addon.install_program(&program, chrono::Utc::now()).map_err(|e| e.to_string())
    });
    finish_install(work, cx);
}

fn finish_install(work: Task<Result<Installed, String>>, cx: &mut App) {
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = work.await;
        cx.update(|cx| {
            let reopen = view().company.map(|c| PathBuf::from(c.path));
            match result {
                Ok(installed) => {
                    let version = installed.version.clone();
                    update(cx, |v| {
                        v.busy = None;
                        v.installed = Some(installed);
                        v.company = None;
                        v.trial_balance = None;
                    });
                    toast_success(format!("Books {version} is installed"), cx);
                }
                Err(e) => {
                    update(cx, |v| v.busy = None);
                    toast_error(e, cx);
                }
            }
            // The add-on was stopped for the install: open the file again.
            if let Some(path) = reopen {
                if installed() {
                    open_company(path, cx);
                }
            }
        });
    })
    .detach();
}

/// Removes the add-on. Company files aren't touched.
pub fn remove(cx: &mut App) {
    let Some(addon) = addon() else { return };
    if view().busy.is_some() {
        return;
    }
    update(cx, |v| v.busy = Some("Removing Books…"));
    let work = cx.background_executor().spawn(async move {
        stop_engine();
        addon.remove()
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = work.await;
        cx.update(|cx| match result {
            Ok(()) => {
                update(cx, |v| {
                    *v = View { offer: std::mem::take(&mut v.offer), ..View::default() };
                });
                with(|r| r.reopened = false);
                toast_success("Books was removed. Company files weren't touched.", cx);
            }
            Err(e) => {
                let installed = addon_installed();
                update(cx, |v| {
                    v.busy = None;
                    v.installed = installed;
                });
                toast_error(format!("Couldn't remove Books: {e}"), cx);
            }
        });
    })
    .detach();
}

fn addon_installed() -> Option<Installed> {
    addon().and_then(|a| a.installed())
}

// ---------- Getting Books from FeedHQ ----------

/// The offer is asked for again after this long (or when the FeedHQ
/// connection changes, or on Try again).
const OFFER_FRESH: Duration = Duration::from_secs(10 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// A few megabytes, on a slow connection.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Asks FeedHQ which Books it offers this computer, for the Install button.
/// Asks only when it hasn't recently with this FeedHQ connection, unless
/// `again` (Try again).
pub fn check_offer(again: bool, cx: &mut App) {
    let Some(platform) = Platform::this() else {
        if view().offer != OfferState::Answered(Answer::Unavailable) {
            update(cx, |v| v.offer = OfferState::Answered(Answer::Unavailable));
        }
        return;
    };
    let (generation, credentials) = phone::remote_credentials();
    let fresh = with(|r| r.offer_asked.is_some_and(|(g, at)| g == generation && at.elapsed() < OFFER_FRESH));
    if (fresh && !again) || view().offer == OfferState::Asking {
        return;
    }
    with(|r| r.offer_asked = Some((generation, Instant::now())));
    let Some((origin, token)) = credentials else {
        update(cx, |v| v.offer = OfferState::NotConnected);
        return;
    };
    update(cx, |v| v.offer = OfferState::Asking);
    let work = cx.background_executor().spawn(async move { ask_offer(&origin, &token, platform) });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let answer = work.await;
        cx.update(|cx| {
            let answer = match answer {
                // The token was refused: as good as not connected.
                Answer::Refused => OfferState::NotConnected,
                other => OfferState::Answered(other),
            };
            update(cx, |v| v.offer = answer);
        });
    })
    .detach();
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .user_agent(format!("Billable/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

const UNREACHABLE: &str = "Couldn\u{2019}t reach FeedHQ. Check the internet connection and try again.";

fn ask_offer(origin: &str, token: &str, platform: Platform) -> Answer {
    let res = agent(REQUEST_TIMEOUT)
        .get(download::offer_url(origin, platform))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .call();
    match res {
        Ok(mut res) => {
            let status = res.status().as_u16();
            let body = res.body_mut().with_config().limit(64 * 1024).read_to_string().unwrap_or_default();
            download::read_offer(status, &body, platform)
        }
        Err(e) => {
            eprintln!("[books] asking FeedHQ for the add-on failed: {e}");
            Answer::Failed(UNREACHABLE.into())
        }
    }
}

/// Downloads the offered build and checks it's exactly what was offered.
/// Blocking.
fn fetch_program(origin: &str, token: &str, offer: &Offer) -> Result<Vec<u8>, String> {
    let mut res = agent(DOWNLOAD_TIMEOUT)
        .get(download::download_url(origin, offer))
        .header("Authorization", format!("Bearer {token}"))
        .call()
        .map_err(|e| {
            eprintln!("[books] downloading the add-on failed: {e}");
            UNREACHABLE.to_string()
        })?;
    let status = res.status().as_u16();
    if status != 200 {
        let body = res.body_mut().with_config().limit(64 * 1024).read_to_string().unwrap_or_default();
        return Err(match download::read_offer(status, &body, offer.platform) {
            Answer::Refused => "This computer isn\u{2019}t connected to FeedHQ any more. Connect it again under \u{201c}Billable on your phone\u{201d}, then install Books.".into(),
            Answer::NotAllowed(message) => message,
            Answer::Unavailable => "That version of Books is no longer on FeedHQ. Close Settings and open it again to get the newest.".into(),
            Answer::Failed(message) => message,
            Answer::Offer(_) => format!("FeedHQ answered {status}. Try again later."),
        });
    }
    let gzip = res.body_mut().with_config().limit(offer.packed_size + 1024).read_to_vec().map_err(|e| {
        eprintln!("[books] reading the add-on download failed: {e}");
        "The Books download stopped partway. Try again.".to_string()
    })?;
    download::unpack(&gzip, offer).map_err(|e| e.to_string())
}
