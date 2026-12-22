//! Working in a company file through the add-on (version 0.2.0 and later):
//! its accounts, entries and reports, and posting, correcting and reversing.
//!
//! The add-on does all of it. These are its answers, and the forms the person
//! fills in.

use std::path::Path;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value};

use super::engine::{date, CompanySummary, Engine, EngineError};

fn iso<S: Serializer>(d: &NaiveDate, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(&d.format("%Y-%m-%d"))
}

/// The five kinds of account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    Asset,
    Liability,
    Equity,
    Revenue,
    Expense,
}

impl Group {
    pub const ALL: [Group; 5] = [Group::Asset, Group::Liability, Group::Equity, Group::Revenue, Group::Expense];

    pub fn title(self) -> &'static str {
        match self {
            Group::Asset => "What the company has",
            Group::Liability => "What it owes",
            Group::Equity => "Owners\u{2019} equity",
            Group::Revenue => "Revenue",
            Group::Expense => "Expenses",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct LedgerAccount {
    pub number: u32,
    pub name: String,
    pub group: Group,
    /// "Bank", "Cash" or "Credit Card", when it's one of those.
    pub class: Option<String>,
    /// Entries can post to it (it isn't a heading or a total).
    pub postable: bool,
    /// Positive on the account's own side: a card that's owed money is positive.
    pub balance_cents: i64,
}

impl LedgerAccount {
    /// Money is paid from it or into it: a bank account, cash or a card.
    pub fn holds_money(&self) -> bool {
        matches!(self.class.as_deref(), Some("Bank" | "Cash" | "Credit Card"))
    }

    pub fn label(&self) -> String {
        format!("{} {}", self.number, self.name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct TaxCode {
    pub code: String,
    pub description: String,
    pub sales: bool,
    pub purchases: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct EntryLine {
    pub account: u32,
    pub name: Option<String>,
    pub debit_cents: i64,
    pub credit_cents: i64,
    pub memo: Option<String>,
}

/// The tax worked out on an entry or a preview.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct TaxAmount {
    pub name: String,
    /// The rate, as text ("5"), never a floating-point number.
    pub percent: String,
    pub amount_cents: i64,
    /// Tax paid that the company can claim back.
    pub claimable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    In,
    Out,
}

/// Money in or out of one account, for one category.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoneyForm {
    pub direction: Direction,
    #[serde(serialize_with = "iso", deserialize_with = "date")]
    pub date: NaiveDate,
    /// Where the money went or came from.
    pub account: u32,
    pub category: u32,
    pub amount_cents: i64,
    pub tax_code: Option<String>,
    /// The amount is the total, with the tax in it.
    pub tax_included: bool,
    /// A receipt or invoice number.
    pub source: String,
    pub comment: String,
}

/// One line of a journal entry being written: a debit or a credit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct JournalLine {
    pub account: u32,
    pub debit_cents: i64,
    pub credit_cents: i64,
    pub memo: String,
}

/// A journal entry being written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JournalForm {
    #[serde(serialize_with = "iso")]
    pub date: NaiveDate,
    pub source: String,
    pub comment: String,
    pub lines: Vec<JournalLine>,
}

/// Either way of writing an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryForm {
    Money(MoneyForm),
    Journal(JournalForm),
}

/// Which form corrects an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum CorrectAs {
    #[serde(rename = "money")]
    Money,
    #[serde(rename = "entry")]
    Journal,
}

/// A posted entry. The last four fields come only when one entry is asked for.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Entry {
    pub id: i64,
    #[serde(deserialize_with = "date")]
    pub date: NaiveDate,
    pub source: String,
    pub comment: String,
    pub total_cents: i64,
    pub lines: Vec<EntryLine>,
    pub user: String,
    pub posted_unix: Option<i64>,
    /// Why it reversed or corrected another entry.
    pub reason: Option<String>,
    pub reverses: Option<i64>,
    pub reversed_by: Option<i64>,
    pub corrects: Option<i64>,
    pub corrected_by: Option<i64>,
    #[serde(default)]
    pub taxes: Vec<TaxAmount>,
    #[serde(default)]
    pub can_reverse: bool,
    #[serde(default)]
    pub correct_as: Option<CorrectAs>,
    #[serde(default)]
    pub money: Option<MoneyForm>,
}

/// One page of entries, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Entries {
    pub entries: Vec<Entry>,
    /// How many there are in all.
    pub total: u64,
}

/// What a money form would post.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Preview {
    pub total_cents: i64,
    pub net_cents: i64,
    pub taxes: Vec<TaxAmount>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ActivityLine {
    pub entry: Option<i64>,
    #[serde(deserialize_with = "date")]
    pub date: NaiveDate,
    pub source: String,
    pub comment: String,
    pub debit_cents: i64,
    pub credit_cents: i64,
    pub balance_cents: i64,
}

/// One account's entries with its running balance, oldest first.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Activity {
    pub number: u32,
    pub name: String,
    #[serde(deserialize_with = "date")]
    pub from: NaiveDate,
    pub opening_cents: i64,
    pub closing_cents: i64,
    pub lines: Vec<ActivityLine>,
}

/// A line of a financial statement. `kind` is `group`, `H` (heading), `A`,
/// `G`, `X` (accounts), `S`, `T`, `group-total` or `grand-total`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct StatementLine {
    pub kind: String,
    pub number: Option<u32>,
    pub name: String,
    pub amount_cents: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct IncomeStatement {
    #[serde(deserialize_with = "date")]
    pub from: NaiveDate,
    #[serde(deserialize_with = "date")]
    pub to: NaiveDate,
    pub lines: Vec<StatementLine>,
    pub total_revenue_cents: i64,
    pub total_expense_cents: i64,
    pub net_income_cents: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct BalanceSheet {
    #[serde(deserialize_with = "date")]
    pub as_of: NaiveDate,
    pub lines: Vec<StatementLine>,
    pub total_assets_cents: i64,
    pub balanced: bool,
}

#[derive(Deserialize)]
struct Accounts {
    accounts: Vec<LedgerAccount>,
}

#[derive(Deserialize)]
struct TaxCodes {
    tax_codes: Vec<TaxCode>,
}

impl EntryForm {
    fn to_value(&self) -> Value {
        match self {
            EntryForm::Money(m) => json!(m),
            EntryForm::Journal(j) => json!(j),
        }
    }
}

impl Engine {
    /// Makes the sample company at `path`, where there's no file yet, and
    /// opens it.
    pub fn create_sample(&mut self, path: &Path, user: &str) -> Result<CompanySummary, EngineError> {
        self.call("create_sample", json!({"path": path.to_string_lossy(), "user": user}))
    }

    pub fn accounts(&mut self) -> Result<Vec<LedgerAccount>, EngineError> {
        self.call::<Accounts>("accounts", json!({})).map(|a| a.accounts)
    }

    pub fn tax_codes(&mut self) -> Result<Vec<TaxCode>, EngineError> {
        self.call::<TaxCodes>("tax_codes", json!({})).map(|t| t.tax_codes)
    }

    pub fn entries(&mut self, search: &str, limit: usize) -> Result<Entries, EngineError> {
        self.call("entries", json!({"search": search, "limit": limit}))
    }

    pub fn entry(&mut self, id: i64) -> Result<Entry, EngineError> {
        self.call("entry", json!({"id": id}))
    }

    pub fn activity(&mut self, account: u32) -> Result<Activity, EngineError> {
        self.call("account", json!({"number": account}))
    }

    pub fn income_statement(&mut self) -> Result<IncomeStatement, EngineError> {
        self.call("income_statement", json!({}))
    }

    pub fn balance_sheet(&mut self) -> Result<BalanceSheet, EngineError> {
        self.call("balance_sheet", json!({}))
    }

    /// Works out the tax on a money form without posting it.
    pub fn preview(&mut self, form: &MoneyForm) -> Result<Preview, EngineError> {
        self.call("preview_money", json!(form))
    }

    /// Posts a form. `form_id` is the form's own id: sent twice, it posts once.
    pub fn post(&mut self, form: &EntryForm, form_id: &str) -> Result<Entry, EngineError> {
        let mut params = form.to_value();
        params["ref"] = json!(form_id);
        let method = match form {
            EntryForm::Money(_) => "post_money",
            EntryForm::Journal(_) => "post_entry",
        };
        self.call(method, params)
    }

    /// Reverses entry `id` and posts `form` in its place, both or neither.
    pub fn correct(&mut self, id: i64, form: &EntryForm, reason: &str, form_id: &str) -> Result<Entry, EngineError> {
        let key = match form {
            EntryForm::Money(_) => "money",
            EntryForm::Journal(_) => "entry",
        };
        self.call("correct", json!({"id": id, "reason": reason, "ref": form_id, key: form.to_value()}))
    }

    /// Posts the opposite of entry `id`.
    pub fn reverse(&mut self, id: i64, reason: &str) -> Result<Entry, EngineError> {
        self.call("reverse", json!({"id": id, "reason": reason}))
    }

    /// `class` is "Bank", "Cash", "Credit Card" or empty.
    pub fn add_account(&mut self, number: u32, name: &str, class: &str) -> Result<(), EngineError> {
        self.call::<Value>("add_account", json!({"number": number, "name": name, "class": class})).map(|_| ())
    }
}

/// Dollars as typed (`1,050`, `$12.5`, `.99`) to whole cents, or `None` if it
/// isn't an amount. Text to integer, never through a floating-point number.
pub fn parse_cents(typed: &str) -> Option<i64> {
    let s: String = typed.trim().trim_start_matches('$').chars().filter(|c| !matches!(c, ',' | ' ' | '\u{a0}')).collect();
    let (dollars, cents) = s.split_once('.').unwrap_or((&s, ""));
    if (dollars.is_empty() && cents.is_empty()) || cents.len() > 2 || !dollars.chars().chain(cents.chars()).all(|c| c.is_ascii_digit()) {
        return None;
    }
    let dollars: i64 = if dollars.is_empty() { 0 } else { dollars.parse().ok()? };
    let cents: i64 = format!("{cents:0<2}").parse().ok()?;
    dollars.checked_mul(100)?.checked_add(cents)
}

/// Whole cents as they'd be typed in an amount field: `105000` → `1050.00`.
pub fn cents_field(cents: i64) -> String {
    super::cents_text(cents).chars().filter(|c| !matches!(c, '$' | ',')).collect()
}

/// A new id for a form, so that sending it twice posts it once.
pub fn new_form_id() -> String {
    let mut id = [0u8; 16];
    // Without the system's randomness, the time still tells forms apart.
    if getrandom::fill(&mut id).is_err() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        id = nanos.to_le_bytes();
    }
    format!("billable-{}", id.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_dollars_to_cents() {
        for (typed, cents) in [("12", 1_200), ("12.5", 1_250), ("$1,050.00", 105_000), (".99", 99), ("0.07", 7), (" 8.10 ", 810), ("3.", 300), ("1 000", 100_000)] {
            assert_eq!(parse_cents(typed), Some(cents), "{typed}");
        }
        for typed in ["", ".", "$", "-5", "1.234", "1e3", "abc", "12.x", "1.2.3", "99999999999999999999"] {
            assert_eq!(parse_cents(typed), None, "{typed}");
        }
        for cents in [0, 5, 99, 100, 105_000, 123_456_789] {
            assert_eq!(parse_cents(&cents_field(cents)), Some(cents));
        }
    }

    #[test]
    fn form_ids_differ() {
        assert_ne!(new_form_id(), new_form_id());
    }

    #[test]
    fn a_money_form_reads_back_as_it_was_sent() {
        let form = MoneyForm {
            direction: Direction::Out,
            date: NaiveDate::from_ymd_opt(2026, 12, 22).unwrap(),
            account: 2150,
            category: 5510,
            amount_cents: 2_100,
            tax_code: Some("G".into()),
            tax_included: true,
            source: "R-1".into(),
            comment: "Lunch".into(),
        };
        let sent = json!(form);
        assert_eq!(sent["direction"], "out");
        assert_eq!(sent["date"], "2026-12-22");
        assert_eq!(serde_json::from_value::<MoneyForm>(sent).unwrap(), form);
    }
}
