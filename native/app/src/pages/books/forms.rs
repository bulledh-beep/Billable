//! The Books forms: money in or out, a journal entry, reversing an entry and
//! adding an account. Each keeps an id of its own, so however many times it's
//! sent, the add-on posts it once. The add-on works out the tax and checks
//! everything; what it says is wrong shows in the form.

use std::sync::Arc;

use billable_core::books::{
    cents_text,
    ledger::{cents_field, new_form_id, parse_cents, CorrectAs, Direction, Entry, EntryForm, Group, JournalForm, JournalLine, MoneyForm, Preview},
};
use chrono::{Local, NaiveDate};
use gpui::{div, prelude::*, px, AnyElement, App, AppContext, Context, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Window};
use gpui_component::input::{InputEvent, InputState};

use crate::{
    components::{
        fields::{checkbox, TextField},
        segmented, select, Button, DateChanged, DateInput, Modal, ModalSize, Segment,
    },
    icons::Lucide,
    services::books::{self, Ledger},
    style::{hint, label, r, text},
    theme::{theme, Theme},
};

pub enum FormEvent {
    /// The change was made: what to tell the person.
    Done(SharedString),
    Closed,
}

pub(super) fn typed(state: &Entity<InputState>, cx: &App) -> String {
    state.read(cx).value().trim().to_string()
}

pub(super) fn field(t: &Theme, name: &'static str, control: impl IntoElement) -> gpui::Div {
    div().flex_1().min_w_0().child(label(t, name)).child(control)
}

pub(super) fn row() -> gpui::Div {
    div().flex().gap(r(3.))
}

/// What the add-on said is wrong, under the fields.
pub(super) fn problem(t: &Theme, error: &Option<String>) -> Option<AnyElement> {
    error.as_ref().map(|e| text(e.clone(), 13.0, 600, t.red).line_height(px(18.)).into_any_element())
}

pub(super) type Choices = Vec<(u32, SharedString)>;

/// The accounts to choose from, in groups, the likeliest group first.
pub(super) fn choices(ledger: &Ledger, first: SharedString, groups: &[Group], keep: impl Fn(&billable_core::books::ledger::LedgerAccount) -> bool) -> Choices {
    let mut out = vec![(0, first)];
    for group in groups {
        out.extend(ledger.accounts.iter().filter(|a| a.postable && a.group == *group && keep(a)).map(|a| (a.number, a.label().into())));
    }
    out
}

/// A day up to today.
pub(super) fn day_input<T: 'static>(day: NaiveDate, cx: &mut Context<T>, on_change: impl Fn(&mut T, Option<NaiveDate>, &mut Context<T>) + 'static) -> (Entity<DateInput>, Subscription) {
    let input = cx.new(|cx| {
        let mut d = DateInput::date(Some(day), cx);
        d.set_max(Some(Local::now().date_naive()));
        d
    });
    let sub = cx.subscribe(&input, move |form, _, e: &DateChanged, cx| {
        if let DateChanged::Date(d) = e {
            on_change(form, *d, cx);
        }
    });
    (input, sub)
}

// ---------- Money in or out ----------

pub struct MoneyModal {
    ledger: Arc<Ledger>,
    id: String,
    /// The entry this corrects, if it isn't a new one.
    correcting: Option<i64>,
    direction: Direction,
    date: Option<NaiveDate>,
    date_input: Entity<DateInput>,
    account: u32,
    category: u32,
    tax_code: String,
    tax_included: bool,
    amount: Entity<InputState>,
    comment: Entity<InputState>,
    source: Entity<InputState>,
    reason: Entity<InputState>,
    /// The add-on's working-out of the form as it stands.
    preview: Option<Preview>,
    /// Which change of the form the last preview asked about.
    asked: u64,
    saving: bool,
    error: Option<String>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<FormEvent> for MoneyModal {}

impl MoneyModal {
    pub fn new(ledger: Arc<Ledger>, direction: Direction, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let bank = ledger.accounts.iter().find(|a| a.postable && a.class.as_deref() == Some("Bank")).map_or(0, |a| a.number);
        let blank = MoneyForm {
            direction,
            date: Local::now().date_naive(),
            account: bank,
            category: 0,
            amount_cents: 0,
            tax_code: None,
            tax_included: true,
            source: String::new(),
            comment: String::new(),
        };
        Self::filled(ledger, None, blank, window, cx)
    }

    /// To correct entry `id`, filled in as it was posted.
    pub fn correct(ledger: Arc<Ledger>, id: i64, was: MoneyForm, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::filled(ledger, Some(id), was, window, cx)
    }

    fn filled(ledger: Arc<Ledger>, correcting: Option<i64>, form: MoneyForm, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let amount = if form.amount_cents == 0 { String::new() } else { cents_field(form.amount_cents) };
        let amount = cx.new(|cx| InputState::new(window, cx).placeholder("0.00").default_value(amount));
        let comment = cx.new(|cx| InputState::new(window, cx).placeholder("Who and what for").default_value(form.comment));
        let source = cx.new(|cx| InputState::new(window, cx).placeholder("Receipt or invoice no.").default_value(form.source));
        let reason = cx.new(|cx| InputState::new(window, cx).placeholder("What was wrong"));
        let (date_input, date_sub) = day_input(form.date, cx, |m: &mut Self, d, cx| {
            m.date = d;
            m.changed(cx);
        });
        let mut subs = vec![date_sub];
        for input in [&amount, &comment, &source, &reason] {
            subs.push(cx.subscribe(input, |m: &mut Self, _, e: &InputEvent, cx| match e {
                InputEvent::PressEnter { .. } => m.save(cx),
                InputEvent::Change => m.changed(cx),
                _ => cx.notify(),
            }));
        }
        amount.update(cx, |s, cx| s.focus(window, cx));
        let mut modal = MoneyModal {
            ledger,
            id: new_form_id(),
            correcting,
            direction: form.direction,
            date: Some(form.date),
            date_input,
            account: form.account,
            category: form.category,
            tax_code: form.tax_code.unwrap_or_default(),
            tax_included: form.tax_included,
            amount,
            comment,
            source,
            reason,
            preview: None,
            asked: 0,
            saving: false,
            error: None,
            focus: cx.focus_handle(),
            _subs: subs,
        };
        modal.changed(cx);
        modal
    }

    /// The form, once everything it needs is there.
    fn form(&self, cx: &App) -> Option<MoneyForm> {
        let amount_cents = parse_cents(&typed(&self.amount, cx)).filter(|c| *c > 0)?;
        if self.account == 0 || self.category == 0 {
            return None;
        }
        Some(MoneyForm {
            direction: self.direction,
            date: self.date?,
            account: self.account,
            category: self.category,
            amount_cents,
            tax_code: Some(self.tax_code.clone()).filter(|c| !c.is_empty()),
            tax_included: self.tax_included,
            source: typed(&self.source, cx),
            comment: typed(&self.comment, cx),
        })
    }

    fn ready(&self, cx: &App) -> bool {
        self.form(cx).is_some() && (self.correcting.is_none() || !typed(&self.reason, cx).is_empty())
    }

    /// Asks the add-on to work the form out again.
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.asked += 1;
        let asked = self.asked;
        cx.notify();
        let Some(form) = self.form(cx) else {
            self.preview = None;
            return;
        };
        let this = cx.weak_entity();
        books::ask(cx, move |e| e.preview(&form), move |answer, cx| {
            let _ = this.update(cx, |m, cx| {
                if m.asked != asked {
                    return;
                }
                match answer {
                    Ok(p) => m.preview = Some(p),
                    Err(e) => {
                        m.preview = None;
                        m.error = Some(e);
                    }
                }
                cx.notify();
            });
        });
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.form(cx).filter(|_| !self.saving && self.ready(cx)) else { return };
        let done = match (self.correcting, form.direction) {
            (Some(_), _) => "Entry corrected",
            (None, Direction::In) => "Money in recorded",
            (None, Direction::Out) => "Money out recorded",
        };
        self.saving = true;
        self.error = None;
        cx.notify();
        send(self.correcting, EntryForm::Money(form), typed(&self.reason, cx), self.id.clone(), cx, move |m, answer, cx| {
            m.saving = false;
            finish(answer, done, &mut m.error, cx);
        });
    }
}

/// Posts a form, or corrects an entry with it.
fn send<M: 'static>(correcting: Option<i64>, form: EntryForm, reason: String, id: String, cx: &mut Context<M>, done: impl FnOnce(&mut M, Result<Entry, String>, &mut Context<M>) + 'static) {
    let this = cx.weak_entity();
    books::change(
        cx,
        move |e| match correcting {
            Some(entry) => e.correct(entry, &form, &reason, &id),
            None => e.post(&form, &id),
        },
        move |answer, cx| {
            let _ = this.update(cx, |m, cx| done(m, answer, cx));
        },
    );
}

/// Closes the form when it worked; otherwise shows why it didn't.
pub(super) fn finish<T, M: EventEmitter<FormEvent>>(answer: Result<T, String>, done: &'static str, error: &mut Option<String>, cx: &mut Context<M>) {
    match answer {
        Ok(_) => cx.emit(FormEvent::Done(done.into())),
        Err(e) => {
            *error = Some(e);
            cx.notify();
        }
    }
}

impl Render for MoneyModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let this = cx.weak_entity();
        let money_in = self.direction == Direction::In;

        // Where the money is: bank accounts and cards first, then anything
        // else that can be owed or owned (a bill to pay, a shareholder).
        let mut accounts = choices(&self.ledger, "Choose an account".into(), &[Group::Asset, Group::Liability], |a| a.holds_money());
        accounts.extend(choices(&self.ledger, "".into(), &[Group::Asset, Group::Liability], |a| !a.holds_money()).into_iter().skip(1));
        let groups: &[Group] = if money_in {
            &[Group::Revenue, Group::Asset, Group::Liability, Group::Equity, Group::Expense]
        } else {
            &[Group::Expense, Group::Asset, Group::Liability, Group::Equity, Group::Revenue]
        };
        let categories = choices(&self.ledger, "Choose a category".into(), groups, |a| a.number != self.account);
        let mut codes: Vec<(String, SharedString)> = vec![(String::new(), "No sales tax".into())];
        codes.extend(self.ledger.tax_codes.iter().filter(|c| if money_in { c.sales } else { c.purchases }).map(|c| (c.code.clone(), c.description.clone().into())));

        let (a, c, x) = (this.clone(), this.clone(), this.clone());
        let account = select("books-money-account", accounts, &self.account, move |v, _, cx| {
            let _ = a.update(cx, |m, cx| {
                m.account = v;
                if m.category == v {
                    m.category = 0;
                }
                m.changed(cx);
            });
        }, cx);
        let category = select("books-money-category", categories, &self.category, move |v, _, cx| {
            let _ = c.update(cx, |m, cx| {
                m.category = v;
                m.changed(cx);
            });
        }, cx);
        let tax = select("books-money-tax", codes, &self.tax_code, move |v, _, cx| {
            let _ = x.update(cx, |m, cx| {
                m.tax_code = v;
                m.changed(cx);
            });
        }, cx);

        let mut body = div().flex().flex_col().gap(r(4.));
        let d = this.clone();
        body = body.child(div().flex().child(segmented(
            "books-money-direction",
            &self.direction,
            vec![Segment::new(Direction::In, "Money in"), Segment::new(Direction::Out, "Money out")],
            move |v, _, cx| {
                let _ = d.update(cx, |m, cx| {
                    m.direction = v;
                    // The category was for the other way round, and a code may be too.
                    m.category = 0;
                    m.tax_code.clear();
                    m.changed(cx);
                });
            },
            cx,
        )));
        body = body
            .child(row().child(field(&t, "Amount", TextField::new(&self.amount).tabular().leading_text("$"))).child(field(&t, "Date", self.date_input.clone())))
            .child(row().child(field(&t, if money_in { "Received into" } else { "Paid from" }, account)).child(field(&t, "Category", category)))
            .child(row().child(field(&t, "Description", TextField::new(&self.comment))).child(field(&t, "Reference", TextField::new(&self.source))))
            .child(row().items_end().child(field(&t, "Sales tax", tax)).child(self.includes_tax(&t, cx)));
        if self.correcting.is_some() {
            body = body.child(
                field(&t, "Why it\u{2019}s being corrected", TextField::new(&self.reason)).child(hint(&t, "The first entry stays in the books with its reversal, and this one takes its place.")),
            );
        }
        body = body.child(self.working_out(&t)).children(problem(&t, &self.error));

        let (e1, e2, e3) = (this.clone(), this.clone(), this);
        let title = match (self.correcting, money_in) {
            (Some(id), _) => format!("Correct entry {id}"),
            (None, true) => "Money in".into(),
            (None, false) => "Money out".into(),
        };
        let save = match (self.saving, self.correcting) {
            (true, _) => "Saving…",
            (false, Some(_)) => "Save correction",
            (false, None) => "Record",
        };
        Modal::new("books-money", title, move |_, cx| {
            let _ = e1.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        })
        .focus(&self.focus)
        .child(body)
        .footer(Button::secondary("books-money-cancel", "Cancel").on_click(move |_, _, cx| {
            let _ = e2.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        }))
        .footer(Button::primary("books-money-save", save).disabled(self.saving || !self.ready(cx)).on_click(move |_, _, cx| {
            let _ = e3.update(cx, |m, cx| m.save(cx));
        }))
    }
}

impl MoneyModal {
    fn includes_tax(&self, t: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let slot = div().flex_1().min_w_0().h(px(34.)).flex().items_center().gap(r(2.));
        if self.tax_code.is_empty() {
            return slot;
        }
        slot.child(checkbox(t, "books-money-included", self.tax_included, false).on_click(cx.listener(|m, _, _, cx| {
            m.tax_included = !m.tax_included;
            m.changed(cx);
        })))
        .child(text("The amount includes the tax", 13.0, 500, t.fg2))
    }

    /// What the add-on says will post.
    fn working_out(&self, t: &Theme) -> gpui::Div {
        let line = |name: String, cents: i64, strong: bool| {
            let (weight, color) = if strong { (700, t.fg) } else { (500, t.fg2) };
            div()
                .flex()
                .justify_between()
                .gap(r(3.))
                .child(text(name, 13.0, weight, color).line_height(px(20.)))
                .child(text(cents_text(cents), 13.0, weight, color).font(crate::style::num_font(weight)).line_height(px(20.)))
        };
        let mut panel = div().rounded(px(10.)).bg(t.fg.opacity(0.04)).px(r(3.5)).py(r(2.5)).flex().flex_col();
        match &self.preview {
            None => panel = panel.child(text("Fill in the amount, account and category to see what will be recorded.", 13.0, 500, t.fg3).line_height(px(20.))),
            Some(p) => {
                let category = self.ledger.account(self.category).map(|a| a.name.clone()).unwrap_or_default();
                panel = panel.child(line(category, p.net_cents, false));
                for tax in &p.taxes {
                    let note = if self.direction == Direction::In || tax.claimable { "" } else { ", part of the cost" };
                    panel = panel.child(line(format!("{} {}%{note}", tax.name, tax.percent), tax.amount_cents, false));
                }
                panel = panel.child(line(if self.direction == Direction::In { "Total in".into() } else { "Total out".into() }, p.total_cents, true));
            }
        }
        panel
    }
}

// ---------- Journal entry ----------

struct JournalRow {
    key: usize,
    account: u32,
    debit: Entity<InputState>,
    credit: Entity<InputState>,
    memo: Entity<InputState>,
    _subs: Vec<Subscription>,
}

pub struct JournalModal {
    ledger: Arc<Ledger>,
    id: String,
    correcting: Option<i64>,
    date: Option<NaiveDate>,
    date_input: Entity<DateInput>,
    comment: Entity<InputState>,
    source: Entity<InputState>,
    reason: Entity<InputState>,
    rows: Vec<JournalRow>,
    next_key: usize,
    saving: bool,
    error: Option<String>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<FormEvent> for JournalModal {}

/// The lines as typed: the entry's lines, and how far apart the sides are.
struct Typed {
    lines: Vec<JournalLine>,
    debits: i64,
    credits: i64,
    /// Something typed isn't an amount, or a line isn't finished.
    unfinished: bool,
}

impl JournalModal {
    pub fn new(ledger: Arc<Ledger>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::filled(ledger, None, window, cx)
    }

    /// To correct `entry`, filled in as it was posted.
    pub fn correct(ledger: Arc<Ledger>, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::filled(ledger, Some(entry), window, cx)
    }

    fn filled(ledger: Arc<Ledger>, was: Option<&Entry>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let date = was.map_or_else(|| Local::now().date_naive(), |e| e.date);
        let comment = cx.new(|cx| InputState::new(window, cx).placeholder("What it\u{2019}s for").default_value(was.map(|e| e.comment.clone()).unwrap_or_default()));
        let source = cx.new(|cx| InputState::new(window, cx).placeholder("Optional").default_value(was.map(|e| e.source.clone()).unwrap_or_default()));
        let reason = cx.new(|cx| InputState::new(window, cx).placeholder("What was wrong"));
        let (date_input, date_sub) = day_input(date, cx, |m: &mut Self, d, cx| {
            m.date = d;
            cx.notify();
        });
        let mut subs = vec![date_sub];
        for input in [&comment, &source, &reason] {
            subs.push(cx.subscribe(input, |_, _, _: &InputEvent, cx| cx.notify()));
        }
        comment.update(cx, |s, cx| s.focus(window, cx));
        let mut modal = JournalModal {
            ledger,
            id: new_form_id(),
            correcting: was.map(|e| e.id),
            date: Some(date),
            date_input,
            comment,
            source,
            reason,
            rows: vec![],
            next_key: 0,
            saving: false,
            error: None,
            focus: cx.focus_handle(),
            _subs: subs,
        };
        match was {
            Some(e) => {
                for l in &e.lines {
                    modal.add_row(l.account, l.debit_cents, l.credit_cents, l.memo.clone().unwrap_or_default(), window, cx);
                }
            }
            None => {
                for _ in 0..2 {
                    modal.add_row(0, 0, 0, String::new(), window, cx);
                }
            }
        }
        modal
    }

    fn add_row(&mut self, account: u32, debit: i64, credit: i64, memo: String, window: &mut Window, cx: &mut Context<Self>) {
        let amount = |cents: i64| if cents == 0 { String::new() } else { cents_field(cents) };
        let debit = cx.new(|cx| InputState::new(window, cx).placeholder("0.00").default_value(amount(debit)));
        let credit = cx.new(|cx| InputState::new(window, cx).placeholder("0.00").default_value(amount(credit)));
        let memo = cx.new(|cx| InputState::new(window, cx).placeholder("Optional").default_value(memo));
        let subs = [&debit, &credit, &memo]
            .into_iter()
            .map(|input| {
                cx.subscribe(input, |m: &mut Self, _, e: &InputEvent, cx| {
                    if matches!(e, InputEvent::Change) {
                        m.error = None;
                    }
                    cx.notify();
                })
            })
            .collect();
        self.rows.push(JournalRow { key: self.next_key, account, debit, credit, memo, _subs: subs });
        self.next_key += 1;
        cx.notify();
    }

    fn typed(&self, cx: &App) -> Typed {
        let mut out = Typed { lines: vec![], debits: 0, credits: 0, unfinished: false };
        for row in &self.rows {
            let (debit, credit, memo) = (typed(&row.debit, cx), typed(&row.credit, cx), typed(&row.memo, cx));
            if row.account == 0 && debit.is_empty() && credit.is_empty() && memo.is_empty() {
                continue;
            }
            let amount = |s: &str| if s.is_empty() { Some(0) } else { parse_cents(s) };
            let (Some(debit_cents), Some(credit_cents)) = (amount(&debit), amount(&credit)) else {
                out.unfinished = true;
                continue;
            };
            // Exactly one side of a line has an amount.
            if row.account == 0 || (debit_cents == 0) == (credit_cents == 0) {
                out.unfinished = true;
            }
            out.debits = out.debits.saturating_add(debit_cents);
            out.credits = out.credits.saturating_add(credit_cents);
            out.lines.push(JournalLine { account: row.account, debit_cents, credit_cents, memo });
        }
        out
    }

    fn form(&self, cx: &App) -> Option<JournalForm> {
        let t = self.typed(cx);
        if t.unfinished || t.lines.len() < 2 || t.debits != t.credits || (self.correcting.is_some() && typed(&self.reason, cx).is_empty()) {
            return None;
        }
        Some(JournalForm { date: self.date?, source: typed(&self.source, cx), comment: typed(&self.comment, cx), lines: t.lines })
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.form(cx).filter(|_| !self.saving) else { return };
        let done = if self.correcting.is_some() { "Entry corrected" } else { "Journal entry posted" };
        self.saving = true;
        self.error = None;
        cx.notify();
        send(self.correcting, EntryForm::Journal(form), typed(&self.reason, cx), self.id.clone(), cx, move |m, answer, cx| {
            m.saving = false;
            finish(answer, done, &mut m.error, cx);
        });
    }
}

impl Render for JournalModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let this = cx.weak_entity();
        const AMOUNT: f32 = 120.0;
        const REMOVE: f32 = 27.0;
        let head = |s: &'static str| text(s, 12.0, 600, t.fg3).line_height(px(16.));
        let mut lines = div().flex().flex_col().gap(r(2.)).child(
            div()
                .flex()
                .gap(r(2.))
                .child(head("Account").flex_1())
                .child(head("Debit").w(px(AMOUNT)))
                .child(head("Credit").w(px(AMOUNT)))
                .child(head("Note").flex_1())
                .child(div().w(px(REMOVE))),
        );
        let accounts = choices(&self.ledger, "Choose an account".into(), &Group::ALL, |_| true);
        let removable = self.rows.len() > 2;
        for row in &self.rows {
            let key = row.key;
            let pick = this.clone();
            let account = select(SharedString::from(format!("books-line-{key}")), accounts.clone(), &row.account, move |v, _, cx| {
                let _ = pick.update(cx, |m, cx| {
                    if let Some(row) = m.rows.iter_mut().find(|r| r.key == key) {
                        row.account = v;
                    }
                    m.error = None;
                    cx.notify();
                });
            }, cx);
            let remove = Button::icon_button(SharedString::from(format!("books-line-{key}-remove")), Lucide::X).small().tooltip("Remove this line").disabled(!removable).on_click(cx.listener(move |m, _, _, cx| {
                m.rows.retain(|r| r.key != key);
                cx.notify();
            }));
            lines = lines.child(
                div()
                    .flex()
                    .items_center()
                    .gap(r(2.))
                    .child(div().flex_1().min_w_0().child(account))
                    .child(div().w(px(AMOUNT)).child(TextField::new(&row.debit).tabular()))
                    .child(div().w(px(AMOUNT)).child(TextField::new(&row.credit).tabular()))
                    .child(div().flex_1().min_w_0().child(TextField::new(&row.memo)))
                    .child(remove),
            );
        }
        let typed = self.typed(cx);
        let apart = typed.debits - typed.credits;
        let balance = match apart {
            0 if typed.debits > 0 => text(format!("Balanced at {}", cents_text(typed.debits)), 13.0, 600, t.green),
            0 => text("Debits and credits have to match", 13.0, 500, t.fg3),
            a if a > 0 => text(format!("Credits are {} short", cents_text(a)), 13.0, 600, t.amber),
            a => text(format!("Debits are {} short", cents_text(-a)), 13.0, 600, t.amber),
        };
        lines = lines.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(Button::ghost("books-line-add", "Add a line").icon(Lucide::Plus).small().on_click(cx.listener(|m, _, w, cx| m.add_row(0, 0, 0, String::new(), w, cx))))
                .child(balance),
        );
        let mut body = div()
            .flex()
            .flex_col()
            .gap(r(4.))
            .child(
                row()
                    .child(field(&t, "Description", TextField::new(&self.comment)))
                    .child(field(&t, "Reference", TextField::new(&self.source)))
                    .child(field(&t, "Date", self.date_input.clone())),
            )
            .child(lines);
        if self.correcting.is_some() {
            body = body.child(
                field(&t, "Why it\u{2019}s being corrected", TextField::new(&self.reason)).child(hint(&t, "The first entry stays in the books with its reversal, and this one takes its place.")),
            );
        }
        body = body.children(problem(&t, &self.error));

        let (e1, e2, e3) = (this.clone(), this.clone(), this);
        let title = self.correcting.map_or_else(|| "Journal entry".into(), |id| format!("Correct entry {id}"));
        let save = match (self.saving, self.correcting) {
            (true, _) => "Saving…",
            (false, Some(_)) => "Save correction",
            (false, None) => "Post entry",
        };
        Modal::new("books-journal", title, move |_, cx| {
            let _ = e1.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        })
        .size(ModalSize::Xl)
        .focus(&self.focus)
        .child(body)
        .footer(Button::secondary("books-journal-cancel", "Cancel").on_click(move |_, _, cx| {
            let _ = e2.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        }))
        .footer(Button::primary("books-journal-save", save).disabled(self.saving || self.form(cx).is_none()).on_click(move |_, _, cx| {
            let _ = e3.update(cx, |m, cx| m.save(cx));
        }))
    }
}

// ---------- Reversing an entry ----------

pub struct ReverseModal {
    entry: Entry,
    reason: Entity<InputState>,
    saving: bool,
    error: Option<String>,
    focus: FocusHandle,
    _sub: Subscription,
}

impl EventEmitter<FormEvent> for ReverseModal {}

impl ReverseModal {
    pub fn new(entry: Entry, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let reason = cx.new(|cx| InputState::new(window, cx).placeholder("Entered twice, not ours…"));
        let sub = cx.subscribe(&reason, |m: &mut Self, _, e: &InputEvent, cx| match e {
            InputEvent::PressEnter { .. } => m.save(cx),
            _ => cx.notify(),
        });
        reason.update(cx, |s, cx| s.focus(window, cx));
        ReverseModal { entry, reason, saving: false, error: None, focus: cx.focus_handle(), _sub: sub }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let reason = typed(&self.reason, cx);
        if self.saving || reason.is_empty() {
            return;
        }
        self.saving = true;
        self.error = None;
        cx.notify();
        let id = self.entry.id;
        let this = cx.weak_entity();
        books::change(cx, move |e| e.reverse(id, &reason), move |answer, cx| {
            let _ = this.update(cx, |m, cx| {
                m.saving = false;
                finish(answer, "Entry reversed", &mut m.error, cx);
            });
        });
    }
}

impl Render for ReverseModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let this = cx.weak_entity();
        let what = if self.entry.comment.is_empty() { format!("entry {}", self.entry.id) } else { format!("\u{201c}{}\u{201d}", self.entry.comment) };
        let body = div()
            .flex()
            .flex_col()
            .gap(r(4.))
            .child(
                text(format!("This posts the opposite of {what} for {}, so the two cancel out. Both stay in the books.", cents_text(self.entry.total_cents)), 13.0, 500, t.fg2)
                    .line_height(px(19.5))
                    .whitespace_normal(),
            )
            .child(field(&t, "Why", TextField::new(&self.reason)))
            .children(problem(&t, &self.error));
        let (e1, e2, e3) = (this.clone(), this.clone(), this);
        let ready = !self.saving && !typed(&self.reason, cx).is_empty();
        Modal::new("books-reverse", format!("Reverse entry {}", self.entry.id), move |_, cx| {
            let _ = e1.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        })
        .size(ModalSize::Sm)
        .focus(&self.focus)
        .child(body)
        .footer(Button::secondary("books-reverse-cancel", "Cancel").on_click(move |_, _, cx| {
            let _ = e2.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        }))
        .footer(Button::primary("books-reverse-save", if self.saving { "Reversing…" } else { "Reverse entry" }).disabled(!ready).on_click(move |_, _, cx| {
            let _ = e3.update(cx, |m, cx| m.save(cx));
        }))
    }
}

// ---------- Adding an account ----------

pub struct AccountModal {
    number: Entity<InputState>,
    name: Entity<InputState>,
    class: String,
    saving: bool,
    error: Option<String>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<FormEvent> for AccountModal {}

impl AccountModal {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let number = cx.new(|cx| InputState::new(window, cx).placeholder("5630"));
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Studio rent"));
        let on_input = |m: &mut Self, _: Entity<InputState>, e: &InputEvent, cx: &mut Context<Self>| match e {
            InputEvent::PressEnter { .. } => m.save(cx),
            InputEvent::Change => {
                m.error = None;
                cx.notify();
            }
            _ => cx.notify(),
        };
        let subs = vec![cx.subscribe(&number, on_input), cx.subscribe(&name, on_input)];
        number.update(cx, |s, cx| s.focus(window, cx));
        AccountModal { number, name, class: String::new(), saving: false, error: None, focus: cx.focus_handle(), _subs: subs }
    }

    fn filled(&self, cx: &App) -> Option<(u32, String)> {
        let name = typed(&self.name, cx);
        let number = typed(&self.number, cx).parse().ok()?;
        (!name.is_empty()).then_some((number, name))
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some((number, name)) = self.filled(cx).filter(|_| !self.saving) else { return };
        self.saving = true;
        self.error = None;
        cx.notify();
        let class = self.class.clone();
        let this = cx.weak_entity();
        books::change(cx, move |e| e.add_account(number, &name, &class), move |answer, cx| {
            let _ = this.update(cx, |m, cx| {
                m.saving = false;
                finish(answer, "Account added", &mut m.error, cx);
            });
        });
    }
}

impl Render for AccountModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let this = cx.weak_entity();
        let pick = this.clone();
        let kinds = [("", "Any other account"), ("Bank", "Bank account"), ("Cash", "Cash"), ("Credit Card", "Credit card")];
        let kind = select("books-account-kind", kinds.iter().map(|(v, l)| (v.to_string(), SharedString::from(*l))).collect(), &self.class, move |v, _, cx| {
            let _ = pick.update(cx, |m, cx| {
                m.class = v;
                cx.notify();
            });
        }, cx);
        let body = div()
            .flex()
            .flex_col()
            .gap(r(4.))
            .child(row().child(field(&t, "Number", TextField::new(&self.number).tabular())).child(field(&t, "Kind", kind)))
            .child(field(&t, "Name", TextField::new(&self.name)).child(hint(&t, "Numbers from 1000 are what the company has, 2000 what it owes, 3000 equity, 4000 revenue and 5000 expenses.")))
            .children(problem(&t, &self.error));
        let (e1, e2, e3) = (this.clone(), this.clone(), this);
        Modal::new("books-account-new", "Add an account", move |_, cx| {
            let _ = e1.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        })
        .size(ModalSize::Sm)
        .focus(&self.focus)
        .child(body)
        .footer(Button::secondary("books-account-cancel", "Cancel").on_click(move |_, _, cx| {
            let _ = e2.update(cx, |_, cx| cx.emit(FormEvent::Closed));
        }))
        .footer(Button::primary("books-account-save", if self.saving { "Adding…" } else { "Add account" }).disabled(self.saving || self.filled(cx).is_none()).on_click(move |_, _, cx| {
            let _ = e3.update(cx, |m, cx| m.save(cx));
        }))
    }
}

/// The form that corrects `entry`, if it can be corrected.
pub enum Correction {
    Money(MoneyForm),
    Journal,
}

pub fn correction(entry: &Entry) -> Option<Correction> {
    match (entry.correct_as?, &entry.money) {
        (CorrectAs::Money, Some(form)) => Some(Correction::Money(form.clone())),
        (CorrectAs::Money, None) => None,
        (CorrectAs::Journal, _) => Some(Correction::Journal),
    }
}
