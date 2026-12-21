//! CI draws the Books screen with the stand-in add-on from
//! `scripts/books-stand-in.sh`. This keeps that stand-in honest: it must
//! install the way Billable expects and answer in protocol 1.

#![cfg(unix)]

use std::{fs, path::Path, process::Command};

use billable_core::books::BooksAddon;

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
    engine.close().unwrap();
    engine.shut_down();
    fs::remove_dir_all(&work).unwrap();
}
