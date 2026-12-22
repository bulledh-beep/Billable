//! CI draws the Books screen with the stand-in add-on from
//! `scripts/books-stand-in.sh`. This keeps that stand-in honest: it must
//! install the way Billable expects and answer in protocol 1.

#![cfg(unix)]

use std::{fs, path::Path, process::Command};

use billable_core::books::{files::ReadFiles, BooksAddon};

#[test]
fn the_stand_in_addon_speaks_protocol_1() {
    let mut id = [0u8; 8];
    getrandom::fill(&mut id).unwrap();
    let work = std::env::temp_dir().join(format!("billable-books-stand-in-{}", id.iter().map(|b| format!("{b:02x}")).collect::<String>()));
    let data = work.join("data");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/books-stand-in.sh");
    let status = Command::new("bash").arg(&script).arg(&data).status().unwrap();
    assert!(status.success());

    let addon = BooksAddon::in_user_data(&data);
    let installed = addon.installed().expect("the stand-in is installed");
    assert_eq!(installed.protocol, 1);
    let prefs: serde_json::Value = serde_json::from_str(&fs::read_to_string(data.join("ui-prefs.json")).unwrap()).unwrap();
    let company = prefs["books_company_file"].as_str().unwrap();
    assert!(Path::new(company).is_file());

    let mut engine = addon.start().unwrap();
    let summary = engine.open(Path::new(company), "CI").unwrap();
    assert_eq!(summary.path, company);
    let tb = engine.trial_balance(None).unwrap();
    assert!(tb.balanced);
    assert_eq!(tb.total_debit_cents, tb.rows.iter().map(|r| r.debit_cents).sum::<i64>());
    assert_eq!(tb.total_credit_cents, tb.rows.iter().map(|r| r.credit_cents).sum::<i64>());
    assert_eq!(tb.total_debit_cents, tb.total_credit_cents);
    // Every answer the Books screens are drawn from reads as it should.
    assert_eq!(summary.writable, Some(true));
    let accounts = engine.accounts().unwrap();
    assert_eq!(accounts.len() as u32, summary.accounts);
    assert!(!engine.tax_codes().unwrap().is_empty());
    let entries = engine.entries("", 100).unwrap();
    assert_eq!(entries.entries.len() as u64, entries.total);
    for e in &entries.entries {
        let (debits, credits) = e.lines.iter().fold((0, 0), |(d, c), l| (d + l.debit_cents, c + l.credit_cents));
        assert_eq!((debits, credits), (e.total_cents, e.total_cents), "entry {}", e.id);
    }
    let income = engine.income_statement().unwrap();
    assert_eq!(income.net_income_cents, income.total_revenue_cents - income.total_expense_cents);
    assert!(engine.balance_sheet().unwrap().balanced);
    let bank = engine.bank_lines(None).unwrap();
    assert_eq!(bank.lines.len() as u64, bank.total);
    assert!(matches!(engine.read_files(&[], None).unwrap(), ReadFiles::Books(b) if b.accounts.iter().any(|a| a.guessed)));
    engine.close().unwrap();
    engine.shut_down();
    fs::remove_dir_all(&work).unwrap();
}
