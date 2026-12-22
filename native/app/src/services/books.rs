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
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use billable_core::books::{
    download,
    files::{at_least, file_stem, AddedLines, BankLines, DateOrder, Export, ImportChoices, ReadFiles, ASK_DATES, FILES_FROM},
    ledger::{BalanceSheet, Entries, IncomeStatement, LedgerAccount, TaxCode},
    Answer, BooksAddon, CompanySummary, Engine, EngineError, Installed, Offer, Platform, TrialBalance,
};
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

/// How many entries the list shows at first, and how many more each time.
pub const PAGE: usize = 100;

/// What's in the open company file, all read at once so it agrees with
/// itself.
pub struct Ledger {
    pub accounts: Vec<LedgerAccount>,
    pub tax_codes: Vec<TaxCode>,
    pub entries: Entries,
    pub income: IncomeStatement,
    pub sheet: BalanceSheet,
    /// The bank lines still to sort. `None` when the add-on is too old for it.
    pub bank: Option<BankLines>,
}

impl Ledger {
    pub fn account(&self, number: u32) -> Option<&LedgerAccount> {
        self.accounts.iter().find(|a| a.number == number)
    }
}

/// What the Books screen shows.
#[derive(Clone, Default)]
pub struct View {
    pub installed: Option<Installed>,
    pub company: Option<CompanySummary>,
    pub trial_balance: Option<TrialBalance>,
    /// `None` when the add-on is too old to say more than a trial balance.
    pub ledger: Option<Arc<Ledger>>,
    /// What the entries are searched for, and how many to list.
    pub search: String,
    pub limit: usize,
    /// The account whose bank lines to show, once one is chosen.
    pub bank_account: Option<u32>,
    /// What's happening now ("Opening the company file…"), if anything.
    pub busy: Option<&'static str>,
    /// The last thing that went wrong.
    pub error: Option<String>,
    /// The build FeedHQ offers, for the Install and Update buttons.
    pub offer: OfferState,
}

impl View {
    /// Whether the open file can be worked in.
    pub fn writable(&self) -> bool {
        self.ledger.is_some() && self.company.as_ref().is_some_and(|c| c.writable == Some(true))
    }

    fn close(&mut self) {
        self.company = None;
        self.trial_balance = None;
        self.ledger = None;
        self.search.clear();
        self.limit = PAGE;
        self.bank_account = None;
    }

    /// Whether the installed add-on opens other programs' files.
    pub fn opens_files(&self) -> bool {
        self.installed.as_ref().is_some_and(|i| at_least(&i.version, FILES_FROM))
    }

    /// What to read of the open file.
    fn wanted(&self) -> Wanted {
        Wanted { search: self.search.clone(), limit: self.limit, bank_account: self.bank_account }
    }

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
    /// The number of the reading on the screen.
    shown: u64,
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
static ENGINE: Mutex<Option<Running>> = Mutex::new(None);

struct Running {
    engine: Engine,
    /// The company file it has open.
    open: Option<PathBuf>,
}

/// Counts what has been read from company files (while `ENGINE` is held), so
/// an older reading that arrives late never replaces a newer one.
static READINGS: AtomicU64 = AtomicU64::new(0);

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
fn with_engine<T>(addon: &BooksAddon, f: impl FnOnce(&mut Running) -> Result<T, EngineError>) -> Result<T, String> {
    let mut slot = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_none_or(|r| r.engine.is_broken()) {
        *slot = Some(Running { engine: addon.start().map_err(|e| e.to_string())?, open: None });
    }
    let running = slot.as_mut().expect("started above");
    running.engine.set_today(chrono::Local::now().date_naive());
    f(running).map_err(|e| e.to_string())
}

/// Stops the add-on and waits for it to end. Blocking.
fn stop_engine() {
    let running = ENGINE.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(running) = running {
        running.engine.shut_down();
    }
}

/// Everything the Books screen shows of a company file.
struct Reading {
    number: u64,
    company: CompanySummary,
    trial_balance: TrialBalance,
    ledger: Option<Arc<Ledger>>,
}

/// Which entries and bank lines the screen shows.
struct Wanted {
    search: String,
    limit: usize,
    bank_account: Option<u32>,
}

impl Running {
    fn read(&mut self, company: CompanySummary, wanted: &Wanted) -> Result<Reading, EngineError> {
        let e = &mut self.engine;
        let has_bank = at_least(&e.hello().version, FILES_FROM);
        let trial_balance = e.trial_balance(None)?;
        // An add-on that doesn't say whether a file can be worked in is from
        // before it could be, and has no more to tell.
        let ledger = match company.writable {
            None => None,
            Some(_) => Some(Arc::new(Ledger {
                accounts: e.accounts()?,
                tax_codes: e.tax_codes()?,
                entries: e.entries(&wanted.search, wanted.limit)?,
                income: e.income_statement()?,
                sheet: e.balance_sheet()?,
                bank: if has_bank { Some(e.bank_lines(wanted.bank_account)?) } else { None },
            })),
        };
        Ok(Reading { number: READINGS.fetch_add(1, Ordering::Relaxed) + 1, company, trial_balance, ledger })
    }

    /// Makes sure `path` is the file that's open: after the add-on had to be
    /// started again, nothing is.
    fn ensure_open(&mut self, path: &Path, user: &str) -> Result<(), EngineError> {
        if self.open.as_deref() != Some(path) {
            self.open = None;
            self.engine.open(path, user)?;
            self.open = Some(path.to_path_buf());
        }
        Ok(())
    }
}

/// Opens a company file and reads it.
pub fn open_company(path: PathBuf, cx: &mut App) {
    show_company("Opening the company file…", cx, move |running, user| {
        running.open = None;
        let company = running.engine.open(&path, user)?;
        running.open = Some(path);
        Ok(company)
    });
}

/// Where the sample companies are kept: Billable's own folder on this
/// computer, which data sync doesn't carry.
fn sample_file(dir: &Path, n: u32) -> PathBuf {
    let name = if n == 1 { "Sample company.tally".to_string() } else { format!("Sample company {n}.tally") };
    dir.join("books").join(name)
}

/// Opens the sample company: the newest one there is, or a `fresh` one. An
/// older sample is left where it is.
pub fn open_sample(fresh: bool, cx: &mut App) {
    let dir = store::store(cx).dir.clone();
    let mut next = 1;
    while sample_file(&dir, next).exists() {
        next += 1;
    }
    if next > 1 && !fresh {
        open_company(sample_file(&dir, next - 1), cx);
        return;
    }
    let path = sample_file(&dir, next);
    show_company("Making a sample company…", cx, move |running, user| {
        std::fs::create_dir_all(dir.join("books")).map_err(EngineError::Start)?;
        running.open = None;
        let company = running.engine.create_sample(&path, user)?;
        running.open = Some(path);
        Ok(company)
    });
}

fn show_company(busy: &'static str, cx: &mut App, open: impl FnOnce(&mut Running, &str) -> Result<CompanySummary, EngineError> + Send + 'static) {
    load(busy, cx, open, |result, cx| {
        if let Err(e) = result {
            update(cx, |v| {
                v.close();
                v.error = Some(e);
            });
        }
    });
}

/// Opens a company with `open` and puts it on the screen, then says how it
/// went. When it fails, the file that was open stays on the screen.
fn load(
    busy: &'static str,
    cx: &mut App,
    open: impl FnOnce(&mut Running, &str) -> Result<CompanySummary, EngineError> + Send + 'static,
    done: impl FnOnce(Result<(), String>, &mut App) + 'static,
) {
    let Some(addon) = addon() else { return };
    if view().busy.is_some() {
        return done(Err("Books is busy. Try again in a moment.".into()), cx);
    }
    update(cx, |v| {
        v.busy = Some(busy);
        v.error = None;
    });
    let user = audit_user();
    let work = cx.background_executor().spawn(async move {
        with_engine(&addon, |running| {
            let company = open(running, &user)?;
            running.read(company, &Wanted { search: String::new(), limit: PAGE, bank_account: None })
        })
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = work.await;
        cx.update(|cx| {
            update(cx, |v| v.busy = None);
            match result {
                Ok(reading) => {
                    remember_file(Some(reading.company.path.clone()), cx);
                    with(|r| r.view.close());
                    show(reading, cx);
                    done(Ok(()), cx);
                }
                Err(e) => done(Err(e), cx),
            }
        });
    })
    .detach();
}

// ---------- Other programs' files ----------

/// How reading the chosen files went.
pub enum ReadAnswer {
    Found(ReadFiles),
    /// The dates could be day first or month first: ask, and read again.
    AskDates(String),
}

/// Reads files the person chose. Nothing is brought in yet.
pub fn read_files(paths: Vec<PathBuf>, order: Option<DateOrder>, cx: &mut App, done: impl FnOnce(Result<ReadAnswer, String>, &mut App) + 'static) {
    let Some(addon) = addon() else { return };
    if view().busy.is_some() {
        return;
    }
    update(cx, |v| {
        v.busy = Some("Reading the files…");
        v.error = None;
    });
    let user = audit_user();
    let open = view().company.map(|c| PathBuf::from(c.path));
    let work = cx.background_executor().spawn(async move {
        with_engine(&addon, |running| {
            // With the company open, the add-on can tell which of its
            // accounts a statement is for.
            if let Some(path) = open {
                let _ = running.ensure_open(&path, &user);
            }
            match running.engine.read_files(&paths, order) {
                Err(e) if e.code() == Some(ASK_DATES) => Ok(ReadAnswer::AskDates(e.to_string())),
                other => other.map(ReadAnswer::Found),
            }
        })
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = work.await;
        cx.update(|cx| {
            update(cx, |v| v.busy = None);
            done(result, cx);
        });
    })
    .detach();
}

/// A new file for a company called `name`, in Billable's own folder.
fn company_file(dir: &Path, name: &str) -> PathBuf {
    let (books, stem) = (dir.join("books"), file_stem(name));
    let mut path = books.join(format!("{stem}.tally"));
    let mut n = 2;
    while path.exists() {
        path = books.join(format!("{stem} {n}.tally"));
        n += 1;
    }
    path
}

fn new_company(busy: &'static str, name: &str, cx: &mut App, make: impl FnOnce(&mut Engine, &Path, &str) -> Result<CompanySummary, EngineError> + Send + 'static, done: impl FnOnce(Result<(), String>, &mut App) + 'static) {
    let dir = store::store(cx).dir.clone();
    let path = company_file(&dir, name);
    let make = move |running: &mut Running, user: &str| {
        std::fs::create_dir_all(dir.join("books")).map_err(EngineError::Start)?;
        // Whichever file was open is opened again if this doesn't work.
        running.open = None;
        let company = make(&mut running.engine, &path, user)?;
        running.open = Some(path);
        Ok(company)
    };
    load(busy, cx, make, done);
}

/// Makes a new company from the books last read, and opens it.
pub fn import_files(choices: ImportChoices, cx: &mut App, done: impl FnOnce(Result<(), String>, &mut App) + 'static) {
    let name = choices.name.clone();
    new_company("Bringing in the books…", &name, cx, move |e, path, user| e.import_files(path, user, &choices), done);
}

/// Makes a new, empty company and opens it.
pub fn create_company(name: String, fiscal_month: u32, cx: &mut App, done: impl FnOnce(Result<(), String>, &mut App) + 'static) {
    let file = name.clone();
    new_company("Making the company…", &file, cx, move |e, path, user| e.create_company(path, user, &name, fiscal_month), done);
}

/// Adds the bank statements last read to `account`, and shows its lines.
pub fn import_bank(account: u32, turn_around: bool, cx: &mut App, done: impl FnOnce(Result<AddedLines, String>, &mut App) + 'static) {
    with(|r| r.view.bank_account = Some(account));
    change(cx, move |e| e.import_bank(account, turn_around), done);
}

/// Shows the bank lines of one account.
pub fn show_bank(account: u32, cx: &mut App) {
    with(|r| r.view.bank_account = Some(account));
    refresh(cx);
}

/// Asks where to save, and has the add-on make a file for the accountant.
pub fn export(what: Export, cx: &mut App) {
    let Some(company) = view().company else { return };
    let home = ["HOME", "USERPROFILE"].iter().find_map(std::env::var_os).map(PathBuf::from).unwrap_or_default();
    let docs = home.join("Documents");
    let dir = if docs.is_dir() { docs } else { home };
    let chosen = cx.prompt_for_new_path(&dir, Some(&what.file_name(&company.name, chrono::Local::now().date_naive())));
    cx.spawn(async move |cx: &mut AsyncApp| {
        let path = match chosen.await {
            Ok(Ok(Some(path))) => path,
            Ok(Err(e)) => {
                cx.update(|cx| toast_error(format!("Couldn\u{2019}t export: {e}"), cx));
                return;
            }
            _ => return,
        };
        cx.update(|cx| {
            // The add-on only writes a file whose name says what it is.
            let path = match path.extension().is_some_and(|e| e.eq_ignore_ascii_case(what.extension())) {
                true => path,
                false => {
                    let mut named = path.into_os_string();
                    named.push(format!(".{}", what.extension()));
                    let named = PathBuf::from(named);
                    if named.exists() {
                        return toast_error("There\u{2019}s already a file with that name", cx);
                    }
                    named
                }
            };
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            ask(cx, move |e| e.export(what, &path), move |answer, cx| match answer {
                Ok(()) => toast_success(format!("Saved {name}"), cx),
                Err(e) => toast_error(e, cx),
            });
        });
    })
    .detach();
}

/// Puts a reading on the screen, unless a newer one is already there.
fn show(reading: Reading, cx: &mut App) {
    if with(|r| r.shown) > reading.number {
        return;
    }
    with(|r| r.shown = reading.number);
    update(cx, |v| {
        v.company = Some(reading.company);
        v.trial_balance = Some(reading.trial_balance);
        v.ledger = reading.ledger;
        v.error = None;
    });
}

/// Asks the add-on something about the open file, off the main thread.
pub fn ask<T: Send + 'static>(
    cx: &mut App,
    question: impl FnOnce(&mut Engine) -> Result<T, EngineError> + Send + 'static,
    done: impl FnOnce(Result<T, String>, &mut App) + 'static,
) {
    let (Some(addon), Some(company)) = (addon(), view().company) else { return };
    let user = audit_user();
    let work = cx.background_executor().spawn(async move {
        with_engine(&addon, |running| {
            running.ensure_open(Path::new(&company.path), &user)?;
            question(&mut running.engine)
        })
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = work.await;
        cx.update(|cx| done(result, cx));
    })
    .detach();
}

/// Changes the open file, then reads it again so the screen shows it. `done`
/// hears whether the change itself was made.
pub fn change<T: Send + 'static>(
    cx: &mut App,
    change: impl FnOnce(&mut Engine) -> Result<T, EngineError> + Send + 'static,
    done: impl FnOnce(Result<T, String>, &mut App) + 'static,
) {
    let (Some(addon), Some(company)) = (addon(), view().company) else { return };
    let user = audit_user();
    let wanted = view().wanted();
    let work = cx.background_executor().spawn(async move {
        with_engine(&addon, |running| {
            let path = PathBuf::from(&company.path);
            running.ensure_open(&path, &user)?;
            let made = change(&mut running.engine)?;
            // The change is made, whatever happens to this reading.
            Ok((made, running.read(company, &wanted).map_err(|e| e.to_string())))
        })
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = work.await;
        cx.update(|cx| match result {
            Ok((made, reading)) => {
                done(Ok(made), cx);
                match reading {
                    Ok(reading) => show_if_open(reading, cx),
                    Err(e) => update(cx, |v| v.error = Some(e)),
                }
            }
            Err(e) => done(Err(e), cx),
        });
    })
    .detach();
}

/// Shows a reading of the open file, unless another file was opened since.
fn show_if_open(reading: Reading, cx: &mut App) {
    if view().company.is_some_and(|c| c.path == reading.company.path) {
        show(reading, cx);
    }
}

/// Lists the entries that match `search`, up to `limit`.
pub fn list_entries(search: String, limit: usize, cx: &mut App) {
    with(|r| {
        r.view.search = search;
        r.view.limit = limit;
    });
    refresh(cx);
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

/// Reads the open file again.
pub fn refresh(cx: &mut App) {
    change(cx, |_| Ok(()), |result, cx| {
        if let Err(e) = result {
            update(cx, |v| v.error = Some(e));
        }
    });
}

/// Closes the company file. Billable won't open it next time.
pub fn close_company(cx: &mut App) {
    let Some(addon) = addon() else { return };
    remember_file(None, cx);
    update(cx, |v| {
        v.close();
        v.error = None;
    });
    cx.background_executor()
        .spawn(async move {
            let _ = with_engine(&addon, |running| {
                running.open = None;
                running.engine.close()
            });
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
                        v.close();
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
