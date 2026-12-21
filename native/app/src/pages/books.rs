//! Books: the company's books, from the Books add-on (Settings → Add-ons).
//!
//! The company file is a file of its own, never a Billable profile, and the
//! add-on does all the accounting: this screen shows what it says. For now
//! it's read-only: open a company file and see its trial balance.

use std::path::PathBuf;

use chrono::NaiveDate;
use gpui::{div, px, App, AsyncApp, Context, IntoElement, ParentElement, PathPromptOptions, Render, SharedString, Styled, Window};

use billable_core::books::{cents_text, CompanySummary, TrialBalance};

use crate::{
    components::{
        badge,
        table::{dash_cell, table, text_cell, Cell, Column, Row},
        Button, EmptyState,
    },
    services::books,
    shell::{
        app::{navigate, Header, Page},
        route::Route,
    },
    style::{card, group_head, page_width, r, section_title, text},
    theme::{theme, Theme, Tone},
};

pub struct BooksPage;

impl BooksPage {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        books::reopen_last(cx);
        BooksPage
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

fn day(d: NaiveDate) -> String {
    d.format("%b %-d, %Y").to_string()
}

impl Page for BooksPage {
    fn header(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> Header {
        let v = books::view();
        let subtitle: SharedString = match &v.company {
            Some(c) => c.name.clone().into(),
            None => "Company books".into(),
        };
        let header = Header::new("Books").subtitle(subtitle);
        if v.installed.is_none() {
            return header;
        }
        let busy = v.busy.is_some();
        let mut actions = div().flex().items_center().gap(r(2.));
        if v.company.is_some() {
            actions = actions
                .child(Button::ghost("books-close", "Close file").disabled(busy).on_click(|_, _, cx| books::close_company(cx)))
                .child(Button::secondary("books-refresh", "Refresh").disabled(busy).on_click(|_, _, cx| books::refresh(cx)));
        }
        let open_label = if v.company.is_some() { "Open another…" } else { "Open company file…" };
        actions = actions.child(Button::secondary("books-open", open_label).disabled(busy).on_click(|_, _, cx| choose_company_file(cx)));
        header.actions(actions)
    }
}

impl Render for BooksPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let v = books::view();
        let mut page = div().w_full().max_w(px(1160.)).mx_auto().px(r(7.)).pt(r(6.)).pb(r(14.)).flex().flex_col();

        if v.installed.is_none() {
            return page.child(card(&t).child(
                EmptyState::new("books-not-installed", "Books isn't installed", "Install the Books add-on in Settings → Add-ons to keep the company's books here.")
                    .action("Open Settings", |_, w, cx| navigate(Route::Settings, w, cx)),
            ));
        }

        page = page.child(
            text("Read-only for now. Use test company files only until the go-live checks pass.", 12.0, 500, t.fg3).mb(r(4.)).line_height(px(16.)),
        );
        if let Some(busy) = v.busy {
            page = page.child(text(busy, 13.0, 600, t.fg2).mb(r(4.)).line_height(px(19.5)));
        }
        if let Some(e) = &v.error {
            page = page.child(
                card(&t)
                    .mb(r(6.))
                    .px(r(5.))
                    .py(r(4.))
                    .child(text("Couldn't open the company file", 13.0, 700, t.red).line_height(px(19.5)))
                    .child(text(e.clone(), 13.0, 500, t.fg2).mt(r(1.)).line_height(px(19.5))),
            );
        }

        match (&v.company, &v.trial_balance) {
            (Some(company), Some(tb)) => {
                page = page.child(summary(&t, company)).child(trial_balance(&t, window, tb));
            }
            _ if v.busy.is_none() => {
                page = page.child(card(&t).child(
                    EmptyState::new(
                        "books-empty",
                        "No company file open",
                        "The company's books live in a company file of their own, apart from your profiles. Open a test company file to look around.",
                    )
                    .action("Open company file…", |_, _, cx| choose_company_file(cx)),
                ));
            }
            _ => {}
        }
        page
    }
}

/// The open company file: its name, year, dates and where it is.
fn summary(t: &Theme, c: &CompanySummary) -> impl IntoElement {
    let item = |label: &str, value: String| {
        div()
            .flex()
            .flex_col()
            .min_w(px(180.))
            .child(text(label.to_string(), 12.0, 600, t.fg3).line_height(px(16.)))
            .child(text(value, 14.0, 600, t.fg).mt(r(1.)).line_height(px(20.)))
    };
    let file = PathBuf::from(&c.path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| c.path.clone());
    card(t)
        .mb(r(7.))
        .px(r(5.))
        .py(r(4.))
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(r(6.))
                .child(item("Fiscal year", format!("{} – {}", day(c.fiscal_year.start), day(c.fiscal_year.end))))
                .child(item("Session date", day(c.session_date)))
                .child(item("Locked through", c.lock_date.map(day).unwrap_or_else(|| "Not locked".into())))
                .child(item("Chart of accounts", format!("{} accounts", c.accounts))),
        )
        .child(
            div()
                .mt(r(4.))
                .pt(r(3.))
                .border_t_1()
                .border_color(t.line)
                .flex()
                .items_baseline()
                .gap(r(2.))
                .child(text("File", 12.0, 600, t.fg3).flex_none())
                .child(text(file, 13.0, 600, t.fg2).flex_none())
                .child(text(c.path.clone(), 12.0, 500, t.fg4).truncate()),
        )
}

/// The trial balance as the add-on worked it out.
fn trial_balance(t: &Theme, window: &Window, tb: &TrialBalance) -> impl IntoElement {
    let money = |cents: i64, color| if cents == 0 { dash_cell(window, t) } else { text_cell(window, cents_text(cents), 14.0, 500, color, true) };
    let columns = vec![Column::new("Account"), Column::new("Name"), Column::new("Debits").right(), Column::new("Credits").right()];
    let mut rows: Vec<Row> = tb
        .rows
        .iter()
        .map(|row| {
            Row::new(
                SharedString::from(format!("tb-{}", row.number)),
                vec![
                    text_cell(window, row.number.to_string(), 14.0, 500, t.fg3, true),
                    text_cell(window, row.name.clone(), 14.0, 500, t.fg, false),
                    money(row.debit_cents, t.fg),
                    money(row.credit_cents, t.fg),
                ],
            )
            .height(40.)
        })
        .collect();
    if !rows.is_empty() {
        rows.push(
        Row::new(
            "tb-total",
            vec![
                Cell::new(div(), 0.),
                text_cell(window, "Total", 14.0, 700, t.fg, false),
                text_cell(window, cents_text(tb.total_debit_cents), 14.0, 700, t.fg, true),
                text_cell(window, cents_text(tb.total_credit_cents), 14.0, 700, t.fg, true),
            ],
        )
        .height(44.)
        .background(t.fg.opacity(0.03)),
        );
    }
    let state = if tb.balanced { badge(t, Tone::Green, "Balanced", true) } else { badge(t, Tone::Red, "Out of balance", true) };
    let empty = div().h(r(20.)).flex().items_center().justify_center().child(text("No amounts posted yet", 14.0, 500, t.fg3)).into_any_element();
    div()
        .child(group_head(
            div().flex().items_baseline().gap(r(2.)).child(section_title(t, "Trial balance")).child(text(format!("as at {}", day(tb.as_of)), 13.0, 500, t.fg3)),
            state,
        ))
        .child(card(t).child(table(t, window, "books-tb", columns, rows, page_width(window) - 2.0, Some(empty))))
}
