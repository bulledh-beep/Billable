//! The bank lines still to go in the books. Each one is given a category,
//! matched to an entry that's already there, or left out. The add-on
//! suggests; nothing is recorded until the person presses the button.

use std::{collections::HashMap, sync::Arc};

use billable_core::books::{
    cents_text,
    files::{BankLine, BankLines, SortAs},
    ledger::Group,
};
use gpui::{div, prelude::*, px, AnyElement, Context, IntoElement, ParentElement, SharedString, Styled};

use super::{forms::choices, tables::day, BooksPage};
use crate::{
    components::{select, toast_error, toast_success, Button, EmptyState},
    services::books::{self, Ledger},
    style::{card, r, text},
    theme::Theme,
};

/// How many lines show at once. More come up as these are sorted.
const SHOWN: usize = 50;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pick {
    /// Not chosen yet.
    Later,
    Match(i64),
    Category(u32),
    LeaveOut,
}

#[derive(Default)]
pub struct Sorting {
    /// What the person chose, where it isn't what was suggested.
    picks: HashMap<i64, Pick>,
    taxes: HashMap<i64, String>,
    /// Why a line didn't go in.
    failed: HashMap<i64, String>,
    saving: bool,
}

impl Sorting {
    fn pick(&self, l: &BankLine) -> Pick {
        self.picks.get(&l.id).copied().unwrap_or(match (&l.matches, &l.usual) {
            (Some(m), _) => Pick::Match(m.journal_line),
            (None, Some(u)) => Pick::Category(u.account),
            (None, None) => Pick::Later,
        })
    }

    /// The tax code that goes with `category`: the one chosen, or the usual
    /// one when it's the usual category.
    fn tax(&self, l: &BankLine, category: u32) -> String {
        self.taxes.get(&l.id).cloned().unwrap_or_else(|| l.usual.as_ref().filter(|u| u.account == category).and_then(|u| u.tax_code.clone()).unwrap_or_default())
    }

    fn sort_as(&self, l: &BankLine) -> Option<SortAs> {
        match self.pick(l) {
            Pick::Later => None,
            Pick::Match(line) => Some(SortAs::Match(line)),
            Pick::Category(account) => Some(SortAs::Category { account, tax_code: Some(self.tax(l, account)).filter(|c| !c.is_empty()) }),
            Pick::LeaveOut => Some(SortAs::Ignore),
        }
    }

    fn ready(&self, bank: &BankLines) -> Vec<(i64, SortAs)> {
        bank.lines.iter().take(SHOWN).filter_map(|l| Some((l.id, self.sort_as(l)?))).collect()
    }
}

impl BooksPage {
    /// The account chooser and the button, for the bar over the list.
    pub(super) fn bank_bar(&self, bank: &BankLines, writable: bool, cx: &mut Context<Self>) -> gpui::Div {
        let mut bar = div().ml_auto().flex().items_center().gap(r(3.));
        if bank.accounts.len() > 1 {
            let options = bank.accounts.iter().map(|a| (a.number, SharedString::from(format!("{} ({} left)", a.name, a.unsorted)))).collect();
            let shown = bank.account.unwrap_or(0);
            bar = bar.child(div().w(px(240.)).child(select("books-bank-account", options, &shown, |n, _, cx| books::show_bank(n, cx), cx)));
        }
        let ready = self.sorting.ready(bank).len();
        if writable && !bank.lines.is_empty() {
            let label = match (self.sorting.saving, ready) {
                (true, _) => "Recording…".to_string(),
                (false, 0) => "Record".into(),
                (false, 1) => "Record 1 line".into(),
                (false, n) => format!("Record {n} lines"),
            };
            bar = bar.child(Button::primary("books-bank-record", label).small().disabled(self.sorting.saving || ready == 0).on_click(cx.listener(|p, _, _, cx| p.record_bank(cx))));
        }
        bar
    }

    fn record_bank(&mut self, cx: &mut Context<Self>) {
        let Some(ledger) = books::view().ledger else { return };
        let Some(bank) = &ledger.bank else { return };
        let lines = self.sorting.ready(bank);
        if lines.is_empty() || self.sorting.saving {
            return;
        }
        self.sorting.saving = true;
        self.sorting.failed.clear();
        cx.notify();
        let this = cx.weak_entity();
        books::change(cx, move |e| e.sort_bank_lines(&lines), move |answer, cx| {
            let _ = this.update(cx, |p, cx| {
                p.sorting.saving = false;
                match answer {
                    Ok(s) => {
                        if s.sorted > 0 {
                            toast_success(if s.sorted == 1 { "1 line recorded".to_string() } else { format!("{} lines recorded", s.sorted) }, cx);
                        }
                        p.sorting.failed = s.failed.into_iter().map(|f| (f.id, f.message)).collect();
                    }
                    Err(e) => toast_error(e, cx),
                }
                cx.notify();
            });
        });
    }

    pub(super) fn bank(&self, t: &Theme, ledger: &Arc<Ledger>, bank: &BankLines, writable: bool, cx: &mut Context<Self>) -> gpui::Div {
        if bank.lines.is_empty() {
            let empty = if bank.accounts.is_empty() {
                EmptyState::new("books-bank-none", "No bank statements yet", "Download a statement from your bank (OFX, QFX, QBO or CSV) and add it here. Then say what each line was.")
            } else {
                EmptyState::new("books-bank-done", "Every line is in the books", "Add the next statement when you have it. Lines that are already here are skipped.")
            };
            let this = cx.weak_entity();
            let empty = if writable {
                empty.action("Add a bank statement…", move |_, _, cx| {
                    let _ = this.update(cx, |p, cx| p.choose_files(cx));
                })
            } else {
                empty
            };
            return div().child(card(t).child(empty));
        }
        // The choices are the same for every line that goes the same way.
        let both = |first: &[Group]| -> Vec<(Pick, SharedString)> {
            let mut groups = first.to_vec();
            groups.extend(Group::ALL.iter().filter(|g| !first.contains(g)));
            choices(ledger, "".into(), &groups, |a| Some(a.number) != bank.account).into_iter().skip(1).map(|(n, l)| (Pick::Category(n), l)).collect()
        };
        let (into, out) = (both(&[Group::Revenue]), both(&[Group::Expense]));
        let mut list = card(t).flex().flex_col();
        for (i, l) in bank.lines.iter().take(SHOWN).enumerate() {
            let line = self.bank_line(t, ledger, l, if l.amount_cents > 0 { &into } else { &out }, writable, cx);
            list = list.child(div().px(r(5.)).py(r(2.5)).when(i > 0, |d| d.border_t_1().border_color(t.line)).child(line));
        }
        let mut body = div().child(list);
        if bank.total as usize > SHOWN {
            body = body.child(div().mt(r(3.)).flex().justify_center().child(text(format!("{} more after these", bank.total as usize - SHOWN), 13.0, 500, t.fg3)));
        }
        body
    }

    fn bank_line(&self, t: &Theme, ledger: &Ledger, l: &BankLine, categories: &[(Pick, SharedString)], writable: bool, cx: &mut Context<Self>) -> AnyElement {
        let id = l.id;
        let pick = self.sorting.pick(l);
        let mut options: Vec<(Pick, SharedString)> = vec![(Pick::Later, "What was it?".into())];
        if let Some(m) = &l.matches {
            let what = if m.comment.is_empty() { format!("entry {}", m.entry) } else { m.comment.clone() };
            options.push((Pick::Match(m.journal_line), format!("Already in: {what}, {}", day(m.date)).into()));
        }
        options.push((Pick::LeaveOut, "Leave it out".into()));
        options.extend(categories.iter().cloned());
        let this = cx.weak_entity();
        let choose = select(SharedString::from(format!("books-bank-{id}")), options, &pick, move |v, _, cx| {
            let _ = this.update(cx, |p, cx| {
                p.sorting.picks.insert(id, v);
                p.sorting.failed.remove(&id);
                cx.notify();
            });
        }, cx);
        let mut line = div()
            .flex()
            .items_center()
            .gap(r(3.))
            .child(text(day(l.date), 13.0, 500, t.fg3).w(px(92.)).flex_none())
            .child(text(l.description.clone(), 14.0, 500, t.fg).flex_1().min_w_0().truncate())
            .child(
                div()
                    .w(px(104.))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child(text(cents_text(l.amount_cents), 14.0, 600, if l.amount_cents > 0 { t.green } else { t.fg }).font(crate::style::num_font(600))),
            );
        if writable {
            line = line.child(div().w(px(260.)).flex_none().child(choose));
            let mut tax = div().w(px(150.)).flex_none();
            if let Pick::Category(account) = pick {
                let mut codes: Vec<(String, SharedString)> = vec![(String::new(), "No sales tax".into())];
                codes.extend(ledger.tax_codes.iter().filter(|c| if l.amount_cents > 0 { c.sales } else { c.purchases }).map(|c| (c.code.clone(), c.description.clone().into())));
                let this = cx.weak_entity();
                tax = tax.child(select(SharedString::from(format!("books-bank-tax-{id}")), codes, &self.sorting.tax(l, account), move |v, _, cx| {
                    let _ = this.update(cx, |p, cx| {
                        p.sorting.taxes.insert(id, v);
                        p.sorting.failed.remove(&id);
                        cx.notify();
                    });
                }, cx));
            }
            line = line.child(tax);
        }
        let failed = self.sorting.failed.get(&id).map(|e| text(e.clone(), 13.0, 600, t.red).mt(r(1.5)).line_height(px(18.)).whitespace_normal());
        div().child(line).children(failed).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use billable_core::books::files::{BankMatch, UsualCategory};

    fn line(matches: bool, usual: bool) -> BankLine {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        BankLine {
            id: 1,
            date,
            description: "Coffee".into(),
            amount_cents: -450,
            matches: matches.then(|| BankMatch { journal_line: 7, entry: 3, date, comment: String::new() }),
            usual: usual.then(|| UsualCategory { account: 5510, tax_code: Some("G".into()) }),
        }
    }

    #[test]
    fn suggestions_stand_until_changed() {
        let mut s = Sorting::default();
        assert_eq!(s.sort_as(&line(false, false)), None);
        assert_eq!(s.sort_as(&line(true, true)), Some(SortAs::Match(7)));
        assert_eq!(s.sort_as(&line(false, true)), Some(SortAs::Category { account: 5510, tax_code: Some("G".into()) }));
        // The usual tax code belongs to the usual category only.
        s.picks.insert(1, Pick::Category(5200));
        assert_eq!(s.sort_as(&line(false, true)), Some(SortAs::Category { account: 5200, tax_code: None }));
        s.picks.insert(1, Pick::Later);
        assert_eq!(s.sort_as(&line(true, true)), None);
    }
}
