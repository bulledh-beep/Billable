//! Bringing in other programs' files: checking the books that were read
//! before they become a company, starting an empty company, and adding a bank
//! statement to an account.

use std::{collections::BTreeMap, sync::Arc};

use billable_core::books::{
    cents_text,
    files::{FoundAccount, FoundBank, FoundBooks, FoundSage, ImportChoices},
    ledger::Group,
};
use chrono::{Local, NaiveDate};
use gpui::{div, prelude::*, px, App, AppContext, Context, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Window};
use gpui_component::input::{InputEvent, InputState};

use super::{
    forms::{choices, day_input, field, finish, problem, row, typed, FormEvent},
    tables::day,
};
use crate::{
    components::{
        fields::{checkbox, TextField},
        select, Button, DateInput, Modal, ModalSize,
    },
    services::books::{self, Ledger},
    style::{hint, r, text},
    theme::{theme, Theme},
};

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// Imported and new companies are for trying out until go-live.
const TEST_NOTE: &str = "It\u{2019}s made as a test company, so you can try everything in it. Your own files aren\u{2019}t changed.";

fn words(t: &Theme, s: impl Into<SharedString>) -> gpui::Div {
    text(s, 13.0, 500, t.fg2).line_height(px(19.5)).whitespace_normal()
}

fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn span(first: Option<NaiveDate>, last: Option<NaiveDate>) -> String {
    match (first, last) {
        (Some(a), Some(b)) if a != b => format!(" from {} to {}", day(a), day(b)),
        (Some(a), _) => format!(" on {}", day(a)),
        _ => String::new(),
    }
}

fn months<M: 'static>(id: &'static str, month: u32, cx: &mut Context<M>, set: impl Fn(&mut M, u32) + 'static) -> impl IntoElement {
    let this = cx.weak_entity();
    let options = MONTHS.iter().enumerate().map(|(i, m)| (i as u32 + 1, SharedString::from(*m))).collect();
    select(id, options, &month, move |v, _, cx| {
        let _ = this.update(cx, |m, cx| {
            set(m, v);
            cx.notify();
        });
    }, cx)
}

// ---------- Checking books before they're brought in ----------

/// What was read: another program's books, or an old Sage company.
pub enum Found {
    Books(FoundBooks),
    Sage(FoundSage),
}

pub struct ImportModal {
    found: Found,
    name: Entity<InputState>,
    month: u32,
    opening: Option<NaiveDate>,
    opening_input: Entity<DateInput>,
    /// Kinds the person changed, by the account's index.
    groups: BTreeMap<usize, Group>,
    /// Every account is listed, not only the ones to check.
    all: bool,
    saving: bool,
    error: Option<String>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<FormEvent> for ImportModal {}

impl ImportModal {
    pub fn new(found: Found, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let company = match &found {
            Found::Books(b) => b.company.clone().unwrap_or_default(),
            Found::Sage(s) => s.company.clone(),
        };
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("The company\u{2019}s name").default_value(company));
        let on_name = cx.subscribe(&name, |m: &mut Self, _, e: &InputEvent, cx| match e {
            InputEvent::PressEnter { .. } => m.save(cx),
            _ => cx.notify(),
        });
        let today = Local::now().date_naive();
        let (opening_input, on_day) = day_input(today, cx, |m: &mut Self, d, cx| {
            m.opening = d;
            cx.notify();
        });
        name.update(cx, |s, cx| s.focus(window, cx));
        ImportModal { found, name, month: 1, opening: Some(today), opening_input, groups: BTreeMap::new(), all: false, saving: false, error: None, focus: cx.focus_handle(), _subs: vec![on_name, on_day] }
    }

    fn choices(&self, cx: &App) -> Option<ImportChoices> {
        let name = typed(&self.name, cx);
        let opening_date = match &self.found {
            Found::Books(b) if b.needs_opening_date => Some(self.opening?),
            _ => None,
        };
        (!name.is_empty()).then(|| ImportChoices { name, fiscal_month: self.month, opening_date, groups: self.groups.clone() })
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(choices) = self.choices(cx).filter(|_| !self.saving) else { return };
        self.saving = true;
        self.error = None;
        cx.notify();
        let this = cx.weak_entity();
        books::import_files(choices, cx, move |answer, cx| {
            let _ = this.update(cx, |m, cx| {
                m.saving = false;
                finish(answer, "The books are in", &mut m.error, cx);
            });
        });
    }

    fn account_row(&self, t: &Theme, a: &FoundAccount, cx: &mut Context<Self>) -> gpui::Div {
        let index = a.index;
        let group = self.groups.get(&index).copied().unwrap_or(a.group);
        let this = cx.weak_entity();
        let kinds = [(Group::Asset, "Asset: the company has it"), (Group::Liability, "Liability: the company owes it"), (Group::Equity, "Equity: the owners\u{2019} share"), (Group::Revenue, "Revenue: money earned"), (Group::Expense, "Expense: money spent")];
        let kind = select(SharedString::from(format!("books-kind-{index}")), kinds.iter().map(|(g, l)| (*g, SharedString::from(*l))).collect(), &group, move |g, _, cx| {
            let _ = this.update(cx, |m, cx| {
                m.groups.insert(index, g);
                cx.notify();
            });
        }, cx);
        let name = match &a.code {
            Some(code) if *code != a.name => format!("{code} {}", a.name),
            _ => a.name.clone(),
        };
        let balance = match a.debit_cents {
            0 => "No balance".to_string(),
            d if d > 0 => format!("{} debit", cents_text(d)),
            c => format!("{} credit", cents_text(-c)),
        };
        row()
            .items_center()
            .child(div().flex_1().min_w_0().child(text(name, 13.0, 600, t.fg).line_height(px(18.)).truncate()).child(text(balance, 12.0, 500, t.fg3).line_height(px(16.))))
            .child(div().w(px(250.)).flex_none().child(kind))
    }

    fn accounts(&self, t: &Theme, b: &FoundBooks, cx: &mut Context<Self>) -> gpui::Div {
        let guessed = b.accounts.iter().filter(|a| a.guessed).count();
        let mut part = div().flex().flex_col().gap(r(2.));
        if guessed > 0 {
            part = part.child(text("Check these accounts", 14.0, 700, t.fg).line_height(px(20.))).child(words(t, "The file didn\u{2019}t say what kind of accounts these are, so this is a guess from their names and numbers."));
        }
        for a in b.accounts.iter().filter(|a| a.guessed || self.all) {
            part = part.child(self.account_row(t, a, cx));
        }
        if guessed < b.accounts.len() {
            let label = if self.all { "Show fewer accounts".to_string() } else { format!("Show all {} accounts", b.accounts.len()) };
            part = part.child(div().flex().child(Button::ghost("books-import-all", label).small().on_click(cx.listener(|m, _, _, cx| {
                m.all = !m.all;
                cx.notify();
            }))));
        }
        part
    }
}

impl Render for ImportModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let mut body = div().flex().flex_col().gap(r(4.));
        let name = field(&t, "Company", TextField::new(&self.name));
        match &self.found {
            Found::Sage(s) => {
                body = body
                    .child(words(&t, format!("An old Sage 50 company with {} and {}{}.", count(s.accounts, "account", "accounts"), count(s.entries, "entry", "entries"), span(s.first, s.last))))
                    .child(row().child(name));
            }
            Found::Books(b) => {
                body = body.child(words(&t, format!("{} and {}{}.", count(b.accounts.len() as u64, "account", "accounts"), count(b.entries, "entry", "entries"), span(b.first, b.last))));
                for note in &b.notes {
                    body = body.child(words(&t, note.clone()).text_color(t.amber));
                }
                let month = months("books-import-month", self.month, cx, |m: &mut Self, v| m.month = v);
                body = body.child(row().child(name).child(field(&t, "Fiscal year starts in", month)));
                if b.needs_opening_date {
                    body = body.child(row().child(field(&t, "Opening balances are for the end of", self.opening_input.clone())).child(div().flex_1()));
                }
                body = body.child(self.accounts(&t, b, cx));
            }
        }
        body = body.child(hint(&t, TEST_NOTE)).children(problem(&t, &self.error));
        let this = cx.weak_entity();
        let (e1, e2, e3) = (this.clone(), this.clone(), this);
        Modal::new("books-import", "Bring in these books", move |_, cx| {
            let _ = e1.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        })
        .size(ModalSize::Lg)
        .focus(&self.focus)
        .child(body)
        .footer(Button::secondary("books-import-cancel", "Cancel").on_click(move |_, _, cx| {
            let _ = e2.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        }))
        .footer(Button::primary("books-import-save", if self.saving { "Bringing them in…" } else { "Bring them in" }).disabled(self.saving || self.choices(cx).is_none()).on_click(move |_, _, cx| {
            let _ = e3.update(cx, |m, cx| m.save(cx));
        }))
    }
}

// ---------- A new company ----------

pub struct CompanyModal {
    name: Entity<InputState>,
    month: u32,
    /// A bank statement is waiting to go into it.
    for_statement: bool,
    saving: bool,
    error: Option<String>,
    focus: FocusHandle,
    _sub: Subscription,
}

impl EventEmitter<FormEvent> for CompanyModal {}

impl CompanyModal {
    pub fn new(for_statement: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("The company\u{2019}s name"));
        let sub = cx.subscribe(&name, |m: &mut Self, _, e: &InputEvent, cx| match e {
            InputEvent::PressEnter { .. } => m.save(cx),
            _ => cx.notify(),
        });
        name.update(cx, |s, cx| s.focus(window, cx));
        CompanyModal { name, month: 1, for_statement, saving: false, error: None, focus: cx.focus_handle(), _sub: sub }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let name = typed(&self.name, cx);
        if name.is_empty() || self.saving {
            return;
        }
        self.saving = true;
        self.error = None;
        cx.notify();
        let this = cx.weak_entity();
        books::create_company(name, self.month, cx, move |answer, cx| {
            let _ = this.update(cx, |m, cx| {
                m.saving = false;
                finish(answer, "The company is ready", &mut m.error, cx);
            });
        });
    }
}

impl Render for CompanyModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let about = if self.for_statement {
            "This is a bank statement, and it needs a company to go into. Name the company to start its books, and the statement goes in next."
        } else {
            "It starts with a chart of accounts for a small media company and BC\u{2019}s sales taxes. You can add accounts as you go."
        };
        let month = months("books-company-month", self.month, cx, |m: &mut Self, v| m.month = v);
        let body = div()
            .flex()
            .flex_col()
            .gap(r(4.))
            .child(words(&t, about))
            .child(field(&t, "Company", TextField::new(&self.name)))
            .child(field(&t, "Fiscal year starts in", month))
            .child(hint(&t, TEST_NOTE))
            .children(problem(&t, &self.error));
        let ready = !self.saving && !typed(&self.name, cx).is_empty();
        let this = cx.weak_entity();
        let (e1, e2, e3) = (this.clone(), this.clone(), this);
        Modal::new("books-company-new", "New company", move |_, cx| {
            let _ = e1.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        })
        .size(ModalSize::Sm)
        .focus(&self.focus)
        .child(body)
        .footer(Button::secondary("books-company-cancel", "Cancel").on_click(move |_, _, cx| {
            let _ = e2.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        }))
        .footer(Button::primary("books-company-save", if self.saving { "Making it…" } else { "Make the company" }).disabled(!ready).on_click(move |_, _, cx| {
            let _ = e3.update(cx, |m, cx| m.save(cx));
        }))
    }
}

// ---------- A bank statement ----------

pub struct StatementModal {
    ledger: Arc<Ledger>,
    found: FoundBank,
    account: u32,
    /// The file has money in and out the other way round.
    turned: bool,
    saving: bool,
    error: Option<String>,
    focus: FocusHandle,
}

impl EventEmitter<FormEvent> for StatementModal {}

impl StatementModal {
    pub fn new(ledger: Arc<Ledger>, found: FoundBank, cx: &mut Context<Self>) -> Self {
        // Only what the add-on recognised, or the only bank account there is:
        // a wrong guess here would be easy to miss.
        let mut money = ledger.accounts.iter().filter(|a| a.postable && a.holds_money());
        let only = money.next().filter(|_| money.next().is_none()).map(|a| a.number);
        let account = found.account.or(only).unwrap_or(0);
        StatementModal { ledger, found, account, turned: false, saving: false, error: None, focus: cx.focus_handle() }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.account == 0 || self.saving {
            return;
        }
        self.saving = true;
        self.error = None;
        cx.notify();
        let this = cx.weak_entity();
        books::import_bank(self.account, self.turned, cx, move |answer, cx| {
            let _ = this.update(cx, |m, cx| {
                m.saving = false;
                match answer {
                    Ok(a) => {
                        let already = if a.skipped > 0 { format!(", {} already there", a.skipped) } else { String::new() };
                        cx.emit(FormEvent::Done(format!("{} added{already}", count(a.added, "bank line", "bank lines")).into()));
                    }
                    Err(e) => {
                        m.error = Some(e);
                        cx.notify();
                    }
                }
            });
        });
    }
}

impl Render for StatementModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let f = &self.found;
        let (money_in, money_out) = if self.turned { (f.out_cents, f.in_cents) } else { (f.in_cents, f.out_cents) };
        let this = cx.weak_entity();
        let pick = this.clone();
        let mut accounts = choices(&self.ledger, "Choose an account".into(), &[Group::Asset, Group::Liability], |a| a.holds_money());
        accounts.extend(choices(&self.ledger, "".into(), &[Group::Asset, Group::Liability], |a| !a.holds_money()).into_iter().skip(1));
        let account = select("books-statement-account", accounts, &self.account, move |v, _, cx| {
            let _ = pick.update(cx, |m, cx| {
                m.account = v;
                m.error = None;
                cx.notify();
            });
        }, cx);
        let mut lines = div().rounded(px(10.)).bg(t.fg.opacity(0.04)).px(r(3.5)).py(r(2.5)).flex().flex_col();
        for l in &f.sample {
            let cents = if self.turned { -l.amount_cents } else { l.amount_cents };
            lines = lines.child(
                div()
                    .flex()
                    .gap(r(3.))
                    .child(text(day(l.date), 13.0, 500, t.fg3).line_height(px(21.)).w(px(92.)).flex_none())
                    .child(text(l.description.clone(), 13.0, 500, t.fg2).line_height(px(21.)).flex_1().min_w_0().truncate())
                    .child(text(cents_text(cents), 13.0, 600, if cents > 0 { t.green } else { t.fg }).font(crate::style::num_font(600)).line_height(px(21.)).flex_none()),
            );
        }
        let turn = div()
            .flex()
            .items_center()
            .gap(r(2.))
            .child(checkbox(&t, "books-statement-turn", self.turned, false).on_click(cx.listener(|m, _, _, cx| {
                m.turned = !m.turned;
                cx.notify();
            })))
            .child(words(&t, "Swap money in and money out, if purchases show without a minus"));
        let body = div()
            .flex()
            .flex_col()
            .gap(r(4.))
            .child(words(&t, format!("{}{}. {} in and {} out.", count(f.lines, "line", "lines"), span(f.first, f.last), cents_text(money_in), cents_text(money_out))))
            .child(lines)
            .child(turn)
            .child(field(&t, "Which account is it for?", account).child(hint(&t, "Nothing goes in the books yet. The lines wait under Bank for you to say what each one was.")))
            .children(problem(&t, &self.error));
        let (e1, e2, e3) = (this.clone(), this.clone(), this);
        Modal::new("books-statement", "Add a bank statement", move |_, cx| {
            let _ = e1.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        })
        .focus(&self.focus)
        .child(body)
        .footer(Button::secondary("books-statement-cancel", "Cancel").on_click(move |_, _, cx| {
            let _ = e2.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        }))
        .footer(Button::primary("books-statement-save", if self.saving { "Adding…" } else { "Add the lines" }).disabled(self.saving || self.account == 0).on_click(move |_, _, cx| {
            let _ = e3.update(cx, |m, cx| m.save(cx));
        }))
    }
}
