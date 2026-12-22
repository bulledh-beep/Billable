//! What the Books screen lists: entries, accounts and reports, as the add-on
//! worked them out.

use billable_core::books::{
    cents_text,
    ledger::{Activity, Entry, EntryLine, Group, LedgerAccount, StatementLine},
    TrialBalance,
};
use chrono::NaiveDate;
use gpui::{div, px, App, Div, ElementId, Hsla, IntoElement, ParentElement, SharedString, Styled, Window};

use crate::{
    components::{
        badge,
        table::{dash_cell, measure, table, text_cell, Cell, Column, Row},
    },
    style::{card, group_head, page_width, r, section_title, text},
    theme::{Theme, Tone},
};

pub fn day(d: NaiveDate) -> String {
    d.format("%b %-d, %Y").to_string()
}

fn money_cell(window: &Window, t: &Theme, cents: i64, weight: u16, color: Hsla) -> Cell {
    if cents == 0 {
        dash_cell(window, t)
    } else {
        text_cell(window, cents_text(cents), 14.0, weight, color, true)
    }
}

fn nothing(t: &Theme, words: &str) -> Option<gpui::AnyElement> {
    Some(div().h(r(20.)).flex().items_center().justify_center().child(text(words.to_string(), 14.0, 500, t.fg3)).into_any_element())
}

/// How an entry stands: reversed, corrected, or itself one of those.
fn standing(e: &Entry) -> Option<(Tone, &'static str)> {
    if e.corrected_by.is_some() {
        Some((Tone::Gray, "Corrected"))
    } else if e.reversed_by.is_some() {
        Some((Tone::Gray, "Reversed"))
    } else if e.reverses.is_some() {
        Some((Tone::Amber, "Reversal"))
    } else if e.corrects.is_some() {
        Some((Tone::Blue, "Correction"))
    } else {
        None
    }
}

fn names(lines: &[&EntryLine]) -> String {
    let name = |l: &EntryLine| l.name.clone().unwrap_or_else(|| l.account.to_string());
    match lines {
        [] => String::new(),
        [one] => name(one),
        [first, rest @ ..] => format!("{} + {} more", name(first), rest.len()),
    }
}

/// Where the money went: the credited accounts, then the debited ones.
fn flow(e: &Entry) -> String {
    let (from, to): (Vec<&EntryLine>, Vec<&EntryLine>) = e.lines.iter().partition(|l| l.credit_cents > 0);
    format!("{} \u{2192} {}", names(&from), names(&to))
}

pub fn entries(t: &Theme, window: &Window, rows: &[Entry], searching: bool, open: impl Fn(i64, &mut Window, &mut App) + Clone + 'static) -> Div {
    let columns = vec![Column::new("Date"), Column::new("Description"), Column::new("Accounts"), Column::new("").fixed(104.0), Column::new("Amount").right()];
    let list = rows
        .iter()
        .map(|e| {
            let id = e.id;
            let open = open.clone();
            // A cancelled entry reads quieter than the ones that count.
            let color = if e.reversed_by.is_some() { t.fg3 } else { t.fg };
            let state = standing(e).map_or_else(|| Cell::new(div(), 0.0), |(tone, label)| Cell::new(badge(t, tone, label, false), 84.0));
            let words = match (e.comment.is_empty(), e.source.is_empty()) {
                (true, true) => format!("Entry {id}"),
                (true, false) => e.source.clone(),
                (false, true) => e.comment.clone(),
                (false, false) => format!("{} \u{b7} {}", e.comment, e.source),
            };
            Row::new(
                ElementId::Name(format!("books-entry-{id}").into()),
                vec![
                    text_cell(window, day(e.date), 14.0, 500, t.fg2, true),
                    text_cell(window, words, 14.0, 500, color, false),
                    text_cell(window, flow(e), 13.0, 500, t.fg3, false),
                    state,
                    text_cell(window, cents_text(e.total_cents), 14.0, 600, color, true),
                ],
            )
            .height(42.)
            .on_click(move |_, w, cx| open(id, w, cx))
        })
        .collect();
    let empty = nothing(t, if searching { "No entries match" } else { "Nothing recorded yet" });
    card(t).child(table(t, window, "books-entries", columns, list, page_width(window) - 2.0, empty))
}

pub fn accounts(t: &Theme, window: &Window, all: &[LedgerAccount], open: impl Fn(u32, &mut Window, &mut App) + Clone + 'static) -> Div {
    let mut page = div().flex().flex_col().gap(r(7.));
    // The number column is the same width in each table, so they line up.
    let number = measure(window, "00000000", 14.0, 500, true) + 13.0;
    for group in Group::ALL {
        let rows: Vec<Row> = all
            .iter()
            .filter(|a| a.postable && a.group == group)
            .map(|a| {
                let n = a.number;
                let open = open.clone();
                Row::new(
                    ElementId::Name(format!("books-account-{n}").into()),
                    vec![
                        text_cell(window, n.to_string(), 14.0, 500, t.fg3, true),
                        text_cell(window, a.name.clone(), 14.0, 500, if a.balance_cents == 0 { t.fg3 } else { t.fg }, false),
                        money_cell(window, t, a.balance_cents, 600, t.fg),
                    ],
                )
                .height(38.)
                .on_click(move |_, w, cx| open(n, w, cx))
            })
            .collect();
        if rows.is_empty() {
            continue;
        }
        let columns = vec![Column::new("Number").fixed(number), Column::new("Account"), Column::new("Balance").right()];
        page = page.child(
            div()
                .child(group_head(section_title(t, group.title()), div()))
                .child(card(t).child(table(t, window, "books-accounts", columns, rows, page_width(window) - 2.0, None))),
        );
    }
    page
}

/// One account's entries, newest first, in a table `width` wide.
pub fn activity(t: &Theme, window: &Window, a: &Activity, width: f32, open: impl Fn(i64, &mut Window, &mut App) + Clone + 'static) -> Div {
    let columns = vec![Column::new("Date"), Column::new("Description"), Column::new("Debit").right(), Column::new("Credit").right(), Column::new("Balance").right()];
    let mut rows: Vec<Row> = a
        .lines
        .iter()
        .enumerate()
        .rev()
        .map(|(i, l)| {
            let words = if l.comment.is_empty() { l.source.clone() } else { l.comment.clone() };
            let row = Row::new(
                ElementId::Name(format!("books-activity-{i}").into()),
                vec![
                    text_cell(window, day(l.date), 13.0, 500, t.fg2, true),
                    text_cell(window, words, 13.0, 500, t.fg, false),
                    money_cell(window, t, l.debit_cents, 500, t.fg),
                    money_cell(window, t, l.credit_cents, 500, t.fg),
                    text_cell(window, cents_text(l.balance_cents), 14.0, 600, t.fg, true),
                ],
            )
            .height(38.);
            match l.entry {
                Some(id) => {
                    let open = open.clone();
                    row.on_click(move |_, w, cx| open(id, w, cx))
                }
                None => row,
            }
        })
        .collect();
    if !rows.is_empty() {
        rows.push(
            Row::new(
                "books-activity-opening",
                vec![
                    text_cell(window, day(a.from), 13.0, 500, t.fg3, true),
                    text_cell(window, "Opening balance", 13.0, 500, t.fg3, false),
                    Cell::new(div(), 0.0),
                    Cell::new(div(), 0.0),
                    text_cell(window, cents_text(a.opening_cents), 14.0, 500, t.fg3, true),
                ],
            )
            .height(38.),
        );
    }
    table(t, window, "books-activity", columns, rows, width, nothing(t, "Nothing recorded here this year"))
}

/// The lines of an entry, in a table `width` wide.
pub fn entry_lines(t: &Theme, window: &Window, e: &Entry, width: f32) -> Div {
    let columns = vec![Column::new("Account"), Column::new("Debit").right(), Column::new("Credit").right()];
    let rows = e
        .lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let mut name = format!("{} {}", l.account, l.name.as_deref().unwrap_or(""));
            if let Some(memo) = l.memo.as_ref().filter(|m| !m.is_empty()) {
                name.push_str(&format!(" \u{b7} {memo}"));
            }
            Row::new(
                ElementId::Name(format!("books-entry-line-{i}").into()),
                vec![text_cell(window, name, 13.0, 500, t.fg, false), money_cell(window, t, l.debit_cents, 500, t.fg), money_cell(window, t, l.credit_cents, 500, t.fg)],
            )
            .height(36.)
        })
        .collect();
    table(t, window, "books-entry-lines", columns, rows, width, None)
}

/// A financial statement: headings, accounts set in under them, and totals.
pub fn statement(t: &Theme, lines: &[StatementLine]) -> Div {
    let mut out = div().flex().flex_col().px(r(5.)).py(r(4.));
    for (i, l) in lines.iter().enumerate() {
        let (weight, color, inset, rule) = match l.kind.as_str() {
            "group" => (700, t.fg, 0.0, false),
            "H" => (600, t.fg2, 0.0, false),
            "T" | "S" => (600, t.fg, 0.0, true),
            "group-total" | "grand-total" => (700, t.fg, 0.0, true),
            _ => (500, t.fg2, 16.0, false),
        };
        let mut row = div().flex().items_baseline().justify_between().gap(r(4.)).py(px(4.)).pl(px(inset)).child(text(l.name.clone(), 13.5, weight, color).line_height(px(19.)).truncate());
        if let Some(cents) = l.amount_cents {
            row = row.child(text(cents_text(cents), 13.5, weight, color).font(crate::style::num_font(weight)).flex_none().line_height(px(19.)));
        }
        if rule {
            row = row.border_t_1().border_color(t.line);
        }
        if l.kind == "group" && i > 0 {
            row = row.mt(r(4.));
        }
        out = out.child(row);
    }
    out
}

/// The trial balance as the add-on worked it out.
pub fn trial_balance(t: &Theme, window: &Window, tb: &TrialBalance) -> Div {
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
                    money_cell(window, t, row.debit_cents, 500, t.fg),
                    money_cell(window, t, row.credit_cents, 500, t.fg),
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
    titled(t, "Trial balance", format!("as at {}", day(tb.as_of)), Some(tb.balanced), card(t).child(table(t, window, "books-tb", columns, rows, page_width(window) - 2.0, nothing(t, "No amounts posted yet"))))
}

/// A report under its title, its dates, and whether it balances.
pub fn titled(t: &Theme, title: &'static str, dates: String, balanced: Option<bool>, report: impl IntoElement) -> Div {
    let state = match balanced {
        Some(true) => badge(t, Tone::Green, "Balanced", true),
        Some(false) => badge(t, Tone::Red, "Out of balance", true),
        None => div(),
    };
    div()
        .child(group_head(div().flex().items_baseline().gap(r(2.)).child(section_title(t, title)).child(text(dates, 13.0, 500, t.fg3)), state))
        .child(report)
}
