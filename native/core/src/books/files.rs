//! Other programs' files: what the add-on says it read, bringing it in as a
//! new company, sorting bank lines, and the files it makes for the
//! accountant. Needs a Books add-on from [`FILES_FROM`] on.
//!
//! The add-on reads the files itself; Billable only passes on where they are.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    engine::{date, optional_date, CompanySummary, Engine, EngineError},
    ledger::Group,
};

/// The first add-on version that opens other programs' files.
pub const FILES_FROM: &str = "0.3.0";

/// How long reading or bringing in files may take: an old Sage company is
/// copied, checked and read table by table.
const FILES_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// The add-on's code for dates that could be day first or month first.
pub const ASK_DATES: &str = "dates";

/// Whether version `installed` is at least `from` ("0.10.0" is after "0.2.0").
pub fn at_least(installed: &str, from: &str) -> bool {
    let parts = |s: &str| s.split(['.', '-']).take(3).map(|p| p.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    parts(installed) >= parts(from)
}

/// Which way round dates like 03/04/2026 are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateOrder {
    MonthFirst,
    DayFirst,
}

/// What the chosen files turned out to be.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ReadFiles {
    /// A company file: open it.
    Company { path: PathBuf },
    /// Books from QuickBooks, Xero or a spreadsheet.
    Books(FoundBooks),
    /// An old Sage 50 company.
    Sage(FoundSage),
    /// Bank or card statements.
    Bank(FoundBank),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct FoundBooks {
    pub company: Option<String>,
    pub accounts: Vec<FoundAccount>,
    /// How many entries.
    pub entries: u64,
    pub opening_balances: bool,
    /// The opening balances don't say which day they're for.
    pub needs_opening_date: bool,
    #[serde(default, deserialize_with = "optional_date")]
    pub first: Option<NaiveDate>,
    #[serde(default, deserialize_with = "optional_date")]
    pub last: Option<NaiveDate>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct FoundAccount {
    pub index: usize,
    pub code: Option<String>,
    pub name: String,
    pub group: Group,
    /// The file didn't say what kind of account it is.
    pub guessed: bool,
    pub debit_cents: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct FoundSage {
    pub company: String,
    pub accounts: u64,
    pub entries: u64,
    #[serde(default, deserialize_with = "optional_date")]
    pub first: Option<NaiveDate>,
    #[serde(default, deserialize_with = "optional_date")]
    pub last: Option<NaiveDate>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct FoundBank {
    pub files: Vec<String>,
    pub lines: u64,
    #[serde(default, deserialize_with = "optional_date")]
    pub first: Option<NaiveDate>,
    #[serde(default, deserialize_with = "optional_date")]
    pub last: Option<NaiveDate>,
    pub in_cents: i64,
    pub out_cents: i64,
    /// The first few lines.
    pub sample: Vec<SampleLine>,
    /// The account it looks like it's for.
    pub account: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct SampleLine {
    #[serde(deserialize_with = "date")]
    pub date: NaiveDate,
    pub description: String,
    pub amount_cents: i64,
}

/// How to bring books in as a new company.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportChoices {
    pub name: String,
    /// The month the fiscal year starts in, 1 to 12.
    pub fiscal_month: u32,
    pub opening_date: Option<NaiveDate>,
    /// Accounts whose kind the person changed, by index.
    pub groups: BTreeMap<usize, Group>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct AddedLines {
    pub added: u64,
    /// Lines that were already there from an earlier file.
    pub skipped: u64,
}

/// The bank lines that aren't in the books yet, for one account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct BankLines {
    /// Every account that has had a statement added.
    pub accounts: Vec<BankAccountLeft>,
    /// The account `lines` are for.
    pub account: Option<u32>,
    pub total: u64,
    pub lines: Vec<BankLine>,
}

impl BankLines {
    /// How many are left in every account.
    pub fn left(&self) -> usize {
        self.accounts.iter().map(|a| a.unsorted).sum()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct BankAccountLeft {
    pub number: u32,
    pub name: String,
    pub unsorted: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct BankLine {
    pub id: i64,
    #[serde(deserialize_with = "date")]
    pub date: NaiveDate,
    pub description: String,
    /// Money in is positive.
    pub amount_cents: i64,
    /// An entry already in the books that looks like the same thing.
    #[serde(rename = "match")]
    pub matches: Option<BankMatch>,
    /// Where lines worded like it went before.
    pub usual: Option<UsualCategory>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct BankMatch {
    pub journal_line: i64,
    pub entry: i64,
    #[serde(deserialize_with = "date")]
    pub date: NaiveDate,
    pub comment: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct UsualCategory {
    pub account: u32,
    pub tax_code: Option<String>,
}

/// What to do with a bank line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SortAs {
    /// A new entry: to or from this account, tax included.
    Category { account: u32, tax_code: Option<String> },
    /// It's already in the books, as this entry line.
    Match(i64),
    /// Leave it out of the books.
    Ignore,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Sorted {
    pub sorted: u64,
    pub failed: Vec<NotSorted>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct NotSorted {
    pub id: i64,
    pub message: String,
}

/// A file the add-on can make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Export {
    /// Every report, in one Excel workbook.
    Workbook,
    /// The income statement, balance sheet and trial balance as a PDF.
    Statements,
    /// Every entry, as CSV.
    Journal,
}

impl Export {
    fn code(self) -> &'static str {
        match self {
            Export::Workbook => "workbook",
            Export::Statements => "statements",
            Export::Journal => "journal",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Export::Workbook => "xlsx",
            Export::Statements => "pdf",
            Export::Journal => "csv",
        }
    }

    /// The name to suggest: "Example Co statements 2026-12-22.pdf".
    pub fn file_name(self, company: &str, day: NaiveDate) -> String {
        let what = match self {
            Export::Workbook => "books",
            Export::Statements => "statements",
            Export::Journal => "journal",
        };
        format!("{} {what} {}.{}", file_stem(company), day.format("%Y-%m-%d"), self.extension())
    }
}

/// A company's name as a file name Windows and macOS both take.
pub fn file_stem(company: &str) -> String {
    let clean: String = company.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { ' ' } else { c }).take(80).collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean = clean.trim_matches(['.', ' ']);
    // Names Windows keeps for itself, with or without an extension.
    let base = clean.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") || (base.len() == 4 && (base.starts_with("COM") || base.starts_with("LPT")));
    if clean.is_empty() || reserved {
        "Company".into()
    } else {
        clean.into()
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl Engine {
    /// Runs `f` with the long wait that files need.
    fn patiently<T>(&mut self, f: impl FnOnce(&mut Engine) -> Result<T, EngineError>) -> Result<T, EngineError> {
        let usual = self.timeout();
        self.set_timeout(FILES_TIMEOUT);
        let result = f(self);
        self.set_timeout(usual);
        result
    }

    /// Reads files the person chose and says what they are. Nothing is
    /// changed; the add-on keeps what it read for [`Engine::import_files`]
    /// or [`Engine::import_bank`].
    pub fn read_files(&mut self, paths: &[PathBuf], order: Option<DateOrder>) -> Result<ReadFiles, EngineError> {
        let mut params = json!({"paths": paths.iter().map(|p| path_text(p)).collect::<Vec<_>>()});
        if let Some(order) = order {
            params["date_order"] = json!(match order {
                DateOrder::MonthFirst => "month_first",
                DateOrder::DayFirst => "day_first",
            });
        }
        self.patiently(|e| e.call("read_files", params))
    }

    /// Makes a new company at `path`, where there's no file yet, from the
    /// books last read, and opens it.
    pub fn import_files(&mut self, path: &Path, user: &str, choices: &ImportChoices) -> Result<CompanySummary, EngineError> {
        let groups: BTreeMap<String, Group> = choices.groups.iter().map(|(i, g)| (i.to_string(), *g)).collect();
        let mut params = json!({"path": path_text(path), "user": user, "name": choices.name, "fiscal_month": choices.fiscal_month, "groups": groups});
        if let Some(day) = choices.opening_date {
            params["opening_date"] = json!(day.format("%Y-%m-%d").to_string());
        }
        self.patiently(|e| e.call("import_files", params))
    }

    /// Makes a new, empty company at `path` and opens it.
    pub fn create_company(&mut self, path: &Path, user: &str, name: &str, fiscal_month: u32) -> Result<CompanySummary, EngineError> {
        self.call("create_company", json!({"path": path_text(path), "user": user, "name": name, "fiscal_month": fiscal_month}))
    }

    /// Adds the bank statements last read to `account`. `turn_around` swaps
    /// money in and out.
    pub fn import_bank(&mut self, account: u32, turn_around: bool) -> Result<AddedLines, EngineError> {
        self.patiently(|e| e.call("import_bank", json!({"account": account, "negate": turn_around})))
    }

    /// The lines still to sort for `account`, or for the first account that
    /// has any.
    pub fn bank_lines(&mut self, account: Option<u32>) -> Result<BankLines, EngineError> {
        self.call("bank_lines", json!({"account": account}))
    }

    /// Puts bank lines in the books. One that fails doesn't stop the rest.
    pub fn sort_bank_lines(&mut self, lines: &[(i64, SortAs)]) -> Result<Sorted, EngineError> {
        let lines: Vec<Value> = lines
            .iter()
            .map(|(id, how)| match how {
                SortAs::Category { account, tax_code } => json!({"id": id, "category": account, "tax_code": tax_code}),
                SortAs::Match(line) => json!({"id": id, "match": line}),
                SortAs::Ignore => json!({"id": id, "ignore": true}),
            })
            .collect();
        self.patiently(|e| e.call("sort_bank_lines", json!({"lines": lines})))
    }

    /// Makes a file for the accountant, for the fiscal year so far.
    pub fn export(&mut self, what: Export, path: &Path) -> Result<(), EngineError> {
        self.patiently(|e| e.call::<Value>("export", json!({"what": what.code(), "path": path_text(path)}))).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number() {
        for (installed, from, yes) in [("0.2.0", "0.2.0", true), ("0.1.10", "0.2.0", false), ("0.10.0", "0.3.0", true), ("1.0.0", "0.3.0", true), ("0.0.0-stand-in", "0.2.0", false)] {
            assert_eq!(at_least(installed, from), yes, "{installed} {from}");
        }
    }

    #[test]
    fn file_names_work_everywhere() {
        assert_eq!(file_stem("Example Media: Films / TV Ltd."), "Example Media Films TV Ltd");
        assert_eq!(file_stem("  "), "Company");
        assert_eq!(file_stem("con"), "Company");
        assert_eq!(file_stem("../../x"), "x");
        let day = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        assert_eq!(Export::Statements.file_name("Example Co", day), "Example Co statements 2026-12-22.pdf");
    }

    #[test]
    fn what_the_files_were() {
        let bank: ReadFiles = serde_json::from_value(json!({
            "kind": "bank", "files": ["a.csv"], "lines": 1, "first": "2026-03-01", "last": "2026-03-01", "in_cents": 0, "out_cents": 450,
            "sample": [{"date": "2026-03-01", "description": "Coffee", "amount_cents": -450}], "account": null
        }))
        .unwrap();
        assert!(matches!(bank, ReadFiles::Bank(b) if b.sample[0].amount_cents == -450 && b.account.is_none()));
        let company: ReadFiles = serde_json::from_value(json!({"kind": "company", "path": "/x.tally"})).unwrap();
        assert_eq!(company, ReadFiles::Company { path: "/x.tally".into() });
    }
}
