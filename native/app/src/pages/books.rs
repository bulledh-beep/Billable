//! Books: the company's books, from the Books add-on (Settings → Add-ons).
//!
//! The company file is a file of its own, never a Billable profile, and the
//! add-on does all the accounting: this screen shows what it says and sends
//! it what the person fills in. The add-on decides which files can be worked
//! in: test companies for now. Nothing posted is ever edited or deleted. A
//! correction reverses the entry and posts a new one, and says why.

mod bank;
mod files;
mod forms;
mod tables;

use std::{path::PathBuf, rc::Rc, sync::Arc};

use billable_core::books::{
    cents_text,
    files::{at_least, DateOrder, Export, FoundBank, ReadFiles},
    ledger::{Activity, Direction, Entry},
    CompanySummary,
};
use chrono::{Local, TimeZone};
use gpui::{
    div, prelude::*, px, AnyElement, App, AppContext, AsyncApp, Context, Entity, EventEmitter, FocusHandle, IntoElement, MouseButton, ParentElement, PathPromptOptions, Render, SharedString, Styled,
    Subscription, Window,
};
use gpui_component::input::{InputEvent, InputState};

use crate::{
    components::{
        badge, fields::search_field, menu_list, metric_strip, popover, segmented, toast_success, Align, Button, EmptyState, MenuItem, Metric, Modal, ModalSize, Segment,
    },
    icons::Lucide,
    services::books::{self, Ledger, ReadAnswer, View},
    shell::{
        app::{navigate, Header, Page},
        route::{BooksView, Route},
    },
    style::{card, figures, r, text},
    theme::{theme, Theme, Tone},
};
use bank::Sorting;
use files::{CompanyModal, Found, ImportModal, StatementModal};
use forms::{AccountModal, Correction, FormEvent, JournalModal, MoneyModal, ReverseModal};
use tables::day;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Entries,
    Accounts,
    Bank,
    Reports,
}

#[derive(Clone, Copy, PartialEq)]
enum Report {
    Income,
    Sheet,
    Trial,
}

/// What's open over the page. One thing at a time.
enum Over {
    /// An entry, once it has been read.
    Entry(i64, Option<Box<Entry>>),
    Account(SharedString, u32, Option<Activity>),
    Form(gpui::AnyView, #[allow(dead_code)] Subscription),
    /// Which way round the dates in these files are, and what the add-on said.
    Dates(Vec<PathBuf>, SharedString),
    /// Why the files couldn't be read, and what to choose instead.
    Unread(SharedString),
}

pub struct BooksPage {
    tab: Tab,
    report: Report,
    search: Entity<InputState>,
    /// The file on the screen: opening another clears the search.
    file: Option<String>,
    menu_open: bool,
    over: Option<Over>,
    /// A form to open once the company file has been read.
    wanted: Option<BooksView>,
    /// What the chosen files turned out to be, to ask about next.
    found: Option<ReadFiles>,
    /// A bank statement waiting for its company to be made.
    statement: Option<FoundBank>,
    sorting: Sorting,
    focus: FocusHandle,
    _sub: Subscription,
}

impl BooksPage {
    pub fn new(view: BooksView, window: &mut Window, cx: &mut Context<Self>) -> Self {
        books::reopen_last(cx);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search entries or an amount").default_value(books::view().search));
        let sub = cx.subscribe(&search, |_, s, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                let words = s.read(cx).value().trim().to_string();
                if words != books::view().search {
                    books::list_entries(words, books::PAGE, cx);
                }
            }
        });
        let tab = match view {
            BooksView::Accounts => Tab::Accounts,
            BooksView::Reports => Tab::Reports,
            BooksView::Bank => Tab::Bank,
            _ => Tab::Entries,
        };
        let wanted = matches!(view, BooksView::MoneyIn | BooksView::MoneyOut | BooksView::Journal | BooksView::Import).then_some(view);
        BooksPage { tab, report: Report::Income, search, file: books::view().company.map(|c| c.path), menu_open: false, over: None, wanted, found: None, statement: None, sorting: Sorting::default(), focus: cx.focus_handle(), _sub: sub }
    }

    /// Opens a form over the page, and closes it when it's done.
    fn open_form<F: Render + EventEmitter<FormEvent>>(&mut self, form: Entity<F>, cx: &mut Context<Self>) {
        let sub = cx.subscribe(&form, |p, _, e: &FormEvent, cx| {
            p.over = None;
            let statement = p.statement.take();
            if let FormEvent::Done(words) = e {
                toast_success(words.clone(), cx);
                // The company is made: now the statement can go in.
                p.found = statement.map(ReadFiles::Bank);
            }
            cx.notify();
        });
        self.over = Some(Over::Form(form.into(), sub));
        cx.notify();
    }

    fn open_new(&mut self, which: BooksView, window: &mut Window, cx: &mut Context<Self>) {
        let v = books::view();
        let Some(ledger) = v.ledger.clone().filter(|_| v.writable()) else { return };
        match which {
            BooksView::MoneyIn | BooksView::MoneyOut => {
                let direction = if which == BooksView::MoneyIn { Direction::In } else { Direction::Out };
                let form = cx.new(|cx| MoneyModal::new(ledger, direction, window, cx));
                self.open_form(form, cx);
            }
            BooksView::Journal => {
                let form = cx.new(|cx| JournalModal::new(ledger, window, cx));
                self.open_form(form, cx);
            }
            _ => {}
        }
    }

    /// Asks for files of any kind, reads them and says what they are.
    fn choose_files(&mut self, cx: &mut Context<Self>) {
        if cfg!(feature = "snapshots") {
            // Drawing the screens: the stand-in add-on answers without files.
            return self.read_files(vec![], None, cx);
        }
        let chosen = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: None });
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let _ = this.update(cx, |p, cx| p.read_files(paths, None, cx));
        })
        .detach();
    }

    fn read_files(&mut self, paths: Vec<PathBuf>, order: Option<DateOrder>, cx: &mut Context<Self>) {
        self.over = None;
        cx.notify();
        let this = cx.weak_entity();
        let again = paths.clone();
        books::read_files(paths, order, cx, move |answer, cx| {
            let _ = this.update(cx, |p, cx| {
                match answer {
                    Ok(ReadAnswer::Found(ReadFiles::Company { path })) => books::open_company(path, cx),
                    Ok(ReadAnswer::Found(found)) => p.found = Some(found),
                    Ok(ReadAnswer::AskDates(words)) => p.over = Some(Over::Dates(again, words.into())),
                    Err(e) => p.over = Some(Over::Unread(e.into())),
                }
                cx.notify();
            });
        });
    }

    /// Opens the next question about files that were read.
    fn open_found(&mut self, found: ReadFiles, window: &mut Window, cx: &mut Context<Self>) {
        let form = match found {
            ReadFiles::Company { path } => return books::open_company(path, cx),
            ReadFiles::Books(b) => Found::Books(b),
            ReadFiles::Sage(s) => Found::Sage(s),
            ReadFiles::Bank(bank) => {
                let v = books::view();
                match v.ledger.clone().filter(|_| v.writable()) {
                    Some(ledger) => {
                        self.tab = Tab::Bank;
                        let form = cx.new(|cx| StatementModal::new(ledger, bank, cx));
                        self.open_form(form, cx);
                    }
                    None => {
                        self.statement = Some(bank);
                        self.new_company(window, cx);
                    }
                }
                return;
            }
        };
        let form = cx.new(|cx| ImportModal::new(form, window, cx));
        self.open_form(form, cx);
    }

    fn new_company(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let for_statement = self.statement.is_some();
        let form = cx.new(|cx| CompanyModal::new(for_statement, window, cx));
        self.open_form(form, cx);
    }

    fn correct(&mut self, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ledger) = books::view().ledger else { return };
        match forms::correction(entry) {
            Some(Correction::Money(was)) => {
                let form = cx.new(|cx| MoneyModal::correct(ledger, entry.id, was, window, cx));
                self.open_form(form, cx);
            }
            Some(Correction::Journal) => {
                let form = cx.new(|cx| JournalModal::correct(ledger, entry, window, cx));
                self.open_form(form, cx);
            }
            None => {}
        }
    }

    fn open_entry(&mut self, id: i64, cx: &mut Context<Self>) {
        self.over = Some(Over::Entry(id, None));
        cx.notify();
        let this = cx.weak_entity();
        books::ask(cx, move |e| e.entry(id), move |answer, cx| {
            let _ = this.update(cx, |p, cx| {
                if !matches!(p.over, Some(Over::Entry(open, None)) if open == id) {
                    return;
                }
                p.over = p.answered(answer, cx).map(|e| Over::Entry(id, Some(Box::new(e))));
                cx.notify();
            });
        });
    }

    fn open_account(&mut self, number: u32, cx: &mut Context<Self>) {
        let name = books::view().ledger.and_then(|l| l.account(number).map(|a| a.label())).unwrap_or_else(|| number.to_string());
        self.over = Some(Over::Account(name.clone().into(), number, None));
        cx.notify();
        let this = cx.weak_entity();
        books::ask(cx, move |e| e.activity(number), move |answer, cx| {
            let _ = this.update(cx, |p, cx| {
                if !matches!(p.over, Some(Over::Account(_, open, None)) if open == number) {
                    return;
                }
                p.over = p.answered(answer, cx).map(|a| Over::Account(name.into(), number, Some(a)));
                cx.notify();
            });
        });
    }

    fn answered<T>(&self, answer: Result<T, String>, cx: &mut Context<Self>) -> Option<T> {
        answer.map_err(|e| crate::components::toast_error(e, cx)).ok()
    }

    fn close_over(&mut self, cx: &mut Context<Self>) {
        self.over = None;
        cx.notify();
    }

    /// The "…" menu: everything about the file itself.
    fn menu(&self, v: &View, cx: &mut Context<Self>) -> impl IntoElement {
        let mut menu = div().relative().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(
            Button::icon_button("books-menu", Lucide::MoreHorizontal).small().selected(self.menu_open).tooltip("More actions").on_click(cx.listener(|p, _, _, cx| {
                cx.stop_propagation();
                if !p.menu_open && crate::components::menu::just_closed("books-menu-pop") {
                    return;
                }
                p.menu_open = !p.menu_open;
                cx.notify();
            })),
        );
        if !self.menu_open {
            return menu;
        }
        let this = cx.weak_entity();
        let close: Rc<dyn Fn(&mut Window, &mut App)> = {
            let this = this.clone();
            Rc::new(move |_, cx| {
                let _ = this.update(cx, |p, cx| {
                    p.menu_open = false;
                    cx.notify();
                });
            })
        };
        let mut items = vec![];
        if v.writable() {
            let (j, a) = (this.clone(), this);
            items.push(Some(
                MenuItem::new("Journal entry…", move |w, cx| {
                    let _ = j.update(cx, |p, cx| p.open_new(BooksView::Journal, w, cx));
                })
                .icon(Lucide::FileText),
            ));
            items.push(Some(
                MenuItem::new("Add an account…", move |w, cx| {
                    let _ = a.update(cx, |p, cx| {
                        let form = cx.new(|cx| AccountModal::new(w, cx));
                        p.open_form(form, cx);
                    });
                })
                .icon(Lucide::Plus),
            ));
            items.push(None);
        }
        items.push(Some(MenuItem::new("Refresh", |_, cx| books::refresh(cx)).icon(Lucide::RefreshCw)));
        if v.opens_files() {
            let (f, n) = (cx.weak_entity(), cx.weak_entity());
            items.push(Some(
                MenuItem::new("Open or import…", move |_, cx| {
                    let _ = f.update(cx, |p, cx| p.choose_files(cx));
                })
                .icon(Lucide::FolderKanban),
            ));
            items.push(None);
            items.push(Some(MenuItem::new("Export everything (Excel)…", |_, cx| books::export(Export::Workbook, cx)).icon(Lucide::Download)));
            items.push(Some(MenuItem::new("Export statements (PDF)…", |_, cx| books::export(Export::Statements, cx)).icon(Lucide::Download)));
            items.push(Some(MenuItem::new("Export entries (CSV)…", |_, cx| books::export(Export::Journal, cx)).icon(Lucide::Download)));
            items.push(None);
            items.push(Some(
                MenuItem::new("New company…", move |w, cx| {
                    let _ = n.update(cx, |p, cx| p.new_company(w, cx));
                })
                .icon(Lucide::Plus),
            ));
        } else {
            items.push(Some(MenuItem::new("Open a company file…", |_, cx| choose_company_file(cx)).icon(Lucide::FolderKanban)));
        }
        if can_make_sample(v) {
            items.push(Some(MenuItem::new("New sample company", |_, cx| books::open_sample(true, cx)).icon(Lucide::Star)));
        }
        items.push(None);
        items.push(Some(MenuItem::new("Close file", |_, cx| books::close_company(cx)).icon(Lucide::X)));
        let list = menu_list("books-menu", items, close.clone(), cx);
        menu = menu.child(popover("books-menu-pop", Align::End, None, list, move |w, cx| close(w, cx), cx));
        menu
    }
}

/// Asks for a company file and opens it.
fn choose_company_file(cx: &mut App) {
    let chosen = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: None });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let Ok(Ok(Some(paths))) = chosen.await else { return };
        let Some(path) = paths.into_iter().next() else { return };
        cx.update(|cx| books::open_company(path, cx));
    })
    .detach();
}

/// The first add-on that can be worked in, and that can make a sample.
const WORKS_FROM: &str = "0.2.0";

fn can_make_sample(v: &View) -> bool {
    v.installed.as_ref().is_some_and(|i| at_least(&i.version, WORKS_FROM))
}

impl Page for BooksPage {
    fn header(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> Header {
        let t = theme(cx);
        let v = books::view();
        let subtitle: SharedString = match &v.company {
            Some(c) => c.name.clone().into(),
            None => "Company books".into(),
        };
        let mut header = Header::new("Books").subtitle(subtitle);
        if v.installed.is_none() {
            return header;
        }
        let busy = v.busy.is_some();
        let mut actions = div().flex().items_center().gap(r(2.));
        match &v.company {
            None => {
                if v.opens_files() {
                    actions = actions
                        .child(Button::secondary("books-new", "New company").disabled(busy).on_click(cx.listener(|p, _, w, cx| p.new_company(w, cx))))
                        .child(Button::primary("books-open", "Open or import…").disabled(busy).on_click(cx.listener(|p, _, _, cx| p.choose_files(cx))));
                } else {
                    actions = actions.child(Button::secondary("books-open", "Open company file…").disabled(busy).on_click(|_, _, cx| choose_company_file(cx)));
                }
            }
            Some(c) => {
                if c.test_file {
                    header = header.meta(badge(&t, Tone::Blue, "Test company", false));
                }
                if v.writable() {
                    actions = actions
                        .child(Button::secondary("books-money-in", "Money in").disabled(busy).on_click(cx.listener(|p, _, w, cx| p.open_new(BooksView::MoneyIn, w, cx))))
                        .child(Button::primary("books-money-out", "Money out").disabled(busy).on_click(cx.listener(|p, _, w, cx| p.open_new(BooksView::MoneyOut, w, cx))));
                }
                actions = actions.child(self.menu(&v, cx));
            }
        }
        header.actions(actions)
    }
}

impl Render for BooksPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let v = books::view();
        let file = v.company.as_ref().map(|c| c.path.clone());
        if file != self.file {
            if self.file.is_some() {
                self.search.update(cx, |s, cx| s.set_value("", window, cx));
                self.over = None;
            }
            self.sorting = Sorting::default();
            self.file = file;
        }
        if v.busy.is_none() && self.wanted == Some(BooksView::Import) && v.opens_files() {
            self.wanted = None;
            self.choose_files(cx);
        }
        if v.writable() && self.wanted != Some(BooksView::Import) {
            if let Some(which) = self.wanted.take() {
                self.open_new(which, window, cx);
            }
        }
        if let Some(found) = self.found.take() {
            self.open_found(found, window, cx);
        }
        let mut page = div().w_full().max_w(px(1160.)).mx_auto().px(r(7.)).pt(r(6.)).pb(r(14.)).flex().flex_col();

        if v.installed.is_none() {
            return page.child(card(&t).child(
                EmptyState::new("books-not-installed", "Books isn't installed", "Install the Books add-on in Settings → Add-ons to keep the company's books here.")
                    .action("Open Settings", |_, w, cx| navigate(Route::Settings, w, cx)),
            ));
        }

        if let Some(busy) = v.busy {
            page = page.child(text(busy, 13.0, 600, t.fg2).mb(r(4.)).line_height(px(19.5)));
        }
        if let Some(e) = &v.error {
            page = page.child(notice(&t, "Books couldn\u{2019}t do that", e.clone(), t.red, None));
        }
        if !v.opens_files() {
            let (title, words) = if can_make_sample(&v) {
                ("Update Books to open more files", "The new version opens QuickBooks, Xero, Sage, Excel and bank files. It\u{2019}s in Settings → Add-ons.")
            } else {
                ("Update Books to work in it", "This version can only show a company file. The new one is in Settings → Add-ons.")
            };
            let update = Button::primary("books-update", "Open Settings").small().on_click(|_, w, cx| navigate(Route::Settings, w, cx));
            page = page.child(notice(&t, title, words.into(), t.fg, Some(update.into_any_element())));
        }

        let Some(company) = &v.company else {
            if v.busy.is_none() {
                page = page.child(card(&t).child(self.no_company(&v, cx)));
            }
            return page.children(self.over(&t, false, window, cx));
        };
        if v.ledger.is_some() && !v.writable() {
            page = page.child(notice(
                &t,
                "You can look, but not change anything",
                "This is a real company file. Books only shows those until the go-live checks pass. To try things out, use a sample company.".into(),
                t.fg,
                Some(Button::secondary("books-try-sample", "Open a sample company").small().on_click(|_, _, cx| books::open_sample(false, cx)).into_any_element()),
            ));
        }
        match &v.ledger {
            Some(ledger) => page = page.child(self.ledger(&t, &v, company, ledger, window, cx)),
            None => {
                if let Some(tb) = &v.trial_balance {
                    page = page.child(tables::trial_balance(&t, window, tb));
                }
            }
        }
        page = page.child(file_line(&t, company));
        page.children(self.over(&t, v.writable(), window, cx))
    }
}

/// A short message in a card, with a button if there's something to do.
fn notice(t: &Theme, title: &'static str, words: String, color: gpui::Hsla, action: Option<AnyElement>) -> gpui::Div {
    card(t).mb(r(6.)).px(r(5.)).py(r(4.)).flex().items_center().gap(r(4.)).child(
        div()
            .flex_1()
            .min_w_0()
            .child(text(title, 13.0, 700, color).line_height(px(19.5)))
            .child(text(words, 13.0, 500, t.fg2).mt(r(1.)).line_height(px(19.5)).whitespace_normal()),
    )
    .children(action)
}

/// Where the open file is, and its dates.
fn file_line(t: &Theme, c: &CompanySummary) -> impl IntoElement {
    let file = PathBuf::from(&c.path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| c.path.clone());
    let locked = c.lock_date.map(|d| format!(" \u{b7} locked through {}", day(d))).unwrap_or_default();
    div()
        .mt(r(6.))
        .flex()
        .items_baseline()
        .gap(r(2.))
        .child(text(file, 12.0, 600, t.fg3).flex_none())
        .child(text(format!("Fiscal year {} to {}{locked}", day(c.fiscal_year.start), day(c.fiscal_year.end)), 12.0, 500, t.fg3).flex_none())
        .child(text(c.path.clone(), 12.0, 500, t.fg4).truncate())
}

impl BooksPage {
    fn no_company(&self, v: &View, cx: &mut Context<Self>) -> gpui::Div {
        let sample = || Button::ghost("books-sample", "Or try it with a sample company").small().on_click(|_, _, cx| books::open_sample(false, cx));
        if v.opens_files() {
            let this = cx.weak_entity();
            let empty = EmptyState::new(
                "books-empty",
                "Open the company\u{2019}s books",
                "Choose files from QuickBooks, Xero, Sage 50 or Excel, or a bank statement. Books works out what they are.",
            )
            .action("Open or import…", move |_, _, cx| {
                let _ = this.update(cx, |p, cx| p.choose_files(cx));
            });
            return div().child(empty).child(div().flex().justify_center().pb(r(8.)).child(sample()));
        }
        div().child(if can_make_sample(v) {
            EmptyState::new(
                "books-empty",
                "Try Books with a sample company",
                "It comes with six months of made-up entries. Record money in and out, fix mistakes and read the reports. Nothing in it counts.",
            )
            .action("Open a sample company", |_, _, cx| books::open_sample(false, cx))
        } else {
            EmptyState::new("books-empty", "No company file open", "The company's books live in a company file of their own, apart from your profiles.").action("Open company file…", |_, _, cx| choose_company_file(cx))
        })
    }

    fn ledger(&self, t: &Theme, v: &View, company: &CompanySummary, ledger: &Arc<Ledger>, window: &mut Window, cx: &mut Context<Self>) -> gpui::Div {
        let number = |cents: i64| figures(cents_text(cents), 22.0, t.fg);
        let since = format!("Since {}", day(company.fiscal_year.start));
        let metrics = metric_strip(vec![
            Metric::new("books-revenue", "Revenue", number(ledger.income.total_revenue_cents)).sub(since.clone()),
            Metric::new("books-expenses", "Expenses", number(ledger.income.total_expense_cents)).sub(since.clone()),
            Metric::new("books-net", "Net income", number(ledger.income.net_income_cents)).sub(since),
            Metric::new("books-assets", "Assets", number(ledger.sheet.total_assets_cents)).sub(format!("As at {}", day(ledger.sheet.as_of))),
        ])
        .mb(r(6.));

        let mut tabs = vec![Segment::new(Tab::Entries, "Entries"), Segment::new(Tab::Accounts, "Accounts")];
        if let Some(bank) = &ledger.bank {
            let tab = Segment::new(Tab::Bank, "Bank");
            tabs.push(if bank.left() > 0 { tab.count(bank.left()) } else { tab });
        }
        tabs.push(Segment::new(Tab::Reports, "Reports"));
        let this = cx.weak_entity();
        let tabs = segmented(
            "books-tabs",
            &self.tab,
            tabs,
            move |tab, _, cx| {
                let _ = this.update(cx, |p, cx| {
                    p.tab = tab;
                    cx.notify();
                });
            },
            cx,
        );
        let mut bar = div().flex().items_center().gap(r(3.)).mb(r(4.)).child(tabs);
        let this = cx.weak_entity();
        let body = match self.tab {
            Tab::Entries => {
                bar = bar.child(div().ml_auto().w(r(72.)).child(search_field("books-search-clear", &self.search, cx)));
                let list = tables::entries(t, window, &ledger.entries.entries, !v.search.is_empty(), move |id, _, cx| {
                    let _ = this.update(cx, |p, cx| p.open_entry(id, cx));
                });
                let shown = ledger.entries.entries.len();
                let mut body = div().child(list);
                if ledger.entries.total > shown as u64 {
                    let (search, limit) = (v.search.clone(), v.limit + books::PAGE);
                    body = body.child(
                        div()
                            .mt(r(3.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(r(3.))
                            .child(text(format!("Showing {shown} of {}", ledger.entries.total), 13.0, 500, t.fg3))
                            .child(Button::secondary("books-more", "Show more").small().on_click(move |_, _, cx| books::list_entries(search.clone(), limit, cx))),
                    );
                }
                body
            }
            Tab::Accounts => tables::accounts(t, window, &ledger.accounts, move |n, _, cx| {
                let _ = this.update(cx, |p, cx| p.open_account(n, cx));
            }),
            Tab::Bank => match &ledger.bank {
                Some(bank) => {
                    bar = bar.child(self.bank_bar(bank, v.writable(), cx));
                    self.bank(t, ledger, bank, v.writable(), cx)
                }
                None => div(),
            },
            Tab::Reports => {
                let reports = segmented(
                    "books-reports",
                    &self.report,
                    vec![Segment::new(Report::Income, "Income statement"), Segment::new(Report::Sheet, "Balance sheet"), Segment::new(Report::Trial, "Trial balance")],
                    move |report, _, cx| {
                        let _ = this.update(cx, |p, cx| {
                            p.report = report;
                            cx.notify();
                        });
                    },
                    cx,
                );
                bar = bar.child(div().ml_auto().child(reports));
                match (self.report, &v.trial_balance) {
                    (Report::Sheet, _) => {
                        let s = &ledger.sheet;
                        tables::titled(t, "Balance sheet", format!("as at {}", day(s.as_of)), Some(s.balanced), card(t).child(tables::statement(t, &s.lines)))
                    }
                    (Report::Trial, Some(tb)) => tables::trial_balance(t, window, tb),
                    _ => {
                        let s = &ledger.income;
                        tables::titled(t, "Income statement", format!("{} to {}", day(s.from), day(s.to)), None, card(t).child(tables::statement(t, &s.lines)))
                    }
                }
            }
        };
        div().child(metrics).child(bar).child(body)
    }

    /// The entry, account or form that's open over the page.
    fn over(&self, t: &Theme, writable: bool, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        // The Lg panel (680px) less its padding, or what a small window leaves.
        let width = 680.0_f32.min(f32::from(window.viewport_size().width) - 48.0) - 39.0;
        let this = cx.weak_entity();
        let close = move |_: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |p, cx| p.close_over(cx));
        };
        let reading = || text("Reading…", 13.0, 500, t.fg3).into_any_element();
        let this = cx.weak_entity();
        let open = move |id: i64, _: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |p, cx| p.open_entry(id, cx));
        };
        match self.over.as_ref()? {
            Over::Form(form, _) => Some(form.clone().into_any_element()),
            Over::Dates(paths, words) => {
                let pick = |id: &'static str, label: &'static str, order: DateOrder| {
                    let paths = paths.clone();
                    Button::secondary(id, label).on_click(cx.listener(move |p, _, _, cx| p.read_files(paths.clone(), Some(order), cx)))
                };
                Some(
                    Modal::new("books-dates", "Which comes first in the dates?", close)
                        .size(ModalSize::Sm)
                        .focus(&self.focus)
                        .child(text(words.clone(), 13.0, 500, t.fg2).line_height(px(19.5)).whitespace_normal())
                        .footer(pick("books-dates-month", "The month", DateOrder::MonthFirst))
                        .footer(pick("books-dates-day", "The day", DateOrder::DayFirst))
                        .into_any_element(),
                )
            }
            Over::Unread(words) => Some(
                Modal::new("books-unread", "Books can\u{2019}t use this", close)
                    .focus(&self.focus)
                    .child(text(words.clone(), 13.0, 500, t.fg2).line_height(px(19.5)).whitespace_normal())
                    .footer(Button::primary("books-unread-again", "Choose other files…").on_click(cx.listener(|p, _, _, cx| {
                        p.over = None;
                        p.choose_files(cx);
                    })))
                    .into_any_element(),
            ),
            Over::Account(name, _, activity) => {
                let body = match activity {
                    None => reading(),
                    Some(a) => tables::activity(t, window, a, width, open).into_any_element(),
                };
                let mut modal = Modal::new("books-account", name.clone(), close).size(ModalSize::Lg).focus(&self.focus).child(body);
                if let Some(a) = activity {
                    modal = modal.description(format!("Balance {}", cents_text(a.closing_cents)));
                }
                Some(modal.into_any_element())
            }
            Over::Entry(id, entry) => {
                let mut modal = Modal::new("books-entry", format!("Entry {id}"), close).size(ModalSize::Lg).focus(&self.focus);
                let Some(e) = entry else { return Some(modal.child(reading()).into_any_element()) };
                let mut about = vec![day(e.date)];
                about.extend([&e.comment, &e.source].into_iter().filter(|s| !s.is_empty()).cloned());
                modal = modal.description(about.join(" \u{b7} ")).child(tables::entry_lines(t, window, e, width)).child(entry_story(t, e, open));
                if writable && e.can_reverse {
                    let (a, b) = (e.clone(), e.clone());
                    modal = modal.footer(Button::secondary("books-entry-reverse", "Reverse…").on_click(cx.listener(move |p, _, w, cx| {
                        let entry = (*a).clone();
                        let form = cx.new(|cx| ReverseModal::new(entry, w, cx));
                        p.open_form(form, cx);
                    })));
                    if forms::correction(e).is_some() {
                        modal = modal.footer(Button::primary("books-entry-correct", "Correct…").on_click(cx.listener(move |p, _, w, cx| p.correct(&b, w, cx))));
                    }
                }
                Some(modal.into_any_element())
            }
        }
    }
}

/// Who posted an entry, when and why, its tax, and the entries it's tied to.
fn entry_story(t: &Theme, e: &Entry, open: impl Fn(i64, &mut Window, &mut App) + Clone + 'static) -> impl IntoElement {
    let line = |words: String| text(words, 13.0, 500, t.fg2).line_height(px(19.5)).whitespace_normal();
    let mut story = div().mt(r(4.)).flex().flex_col().gap(r(1.5));
    for tax in e.taxes.iter().filter(|x| x.amount_cents != 0) {
        story = story.child(line(format!("{} at {}%: {}", tax.name, tax.percent, cents_text(tax.amount_cents))));
    }
    let when = e.posted_unix.and_then(|s| Local.timestamp_opt(s, 0).single()).map(|d| format!(" on {}", d.format("%b %-d, %Y at %-I:%M %p"))).unwrap_or_default();
    story = story.child(line(format!("Posted by {}{when}", e.user)));
    if let Some(reason) = &e.reason {
        story = story.child(line(format!("Reason: {reason}")));
    }
    let ties = [("Corrected by", e.corrected_by), ("Reversed by", e.reversed_by), ("Corrects", e.corrects), ("Reverses", e.reverses)];
    let mut links = div().flex().gap(r(2.)).mt(r(1.));
    for (how, id) in ties.into_iter().filter_map(|(how, id)| id.map(|id| (how, id))) {
        let open = open.clone();
        links = links.child(Button::secondary(SharedString::from(format!("books-tie-{id}")), format!("{how} entry {id}")).small().on_click(move |_, w, cx| open(id, w, cx)));
    }
    story.child(links)
}
