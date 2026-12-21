//! The Books add-on as the app sees it: whether it's installed, the running
//! add-on, and the company file it has open.
//!
//! All the accounting is in the add-on (`billable_core::books` talks to it).
//! This runs it off the main thread and keeps what it last said for the
//! Books screen and the sidebar. Nothing from a Billable profile is sent to
//! it: the name in the company file's audit log is this computer's user
//! name.

use std::{cell::RefCell, path::PathBuf, sync::Mutex};

use billable_core::books::{AddonError, BooksAddon, CompanySummary, Engine, EngineError, Installed, TrialBalance};
use gpui::{App, AsyncApp};

use crate::{
    components::{toast_error, toast_success},
    store::{self, Store},
};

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
}

#[derive(Default)]
struct Run {
    addon: Option<BooksAddon>,
    view: View,
    /// The remembered company file was opened (or tried) this session.
    reopened: bool,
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
        addon.install(&source, chrono::Utc::now())
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result: Result<Installed, AddonError> = work.await;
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
                    toast_error(e.to_string(), cx);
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
                update(cx, |v| *v = View::default());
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
