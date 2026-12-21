//! The Books add-on for real. Set `BILLABLE_BOOKS_ADDON` to a `tally-books`
//! program and `BILLABLE_BOOKS_COMPANY` to a test company file, and this
//! installs the program into a throwaway data folder, opens a copy of the
//! file and reads its trial balance. Skipped when they aren't set: the
//! add-on is built elsewhere, so this repository's CI doesn't have it.

use std::{fs, path::PathBuf};

use std::io::Write;

use billable_core::books::{cents_text, download, BooksAddon, Offer, Platform};

#[test]
fn installs_the_real_addon_and_reads_a_test_company() {
    let (Some(program), Some(company)) = (std::env::var_os("BILLABLE_BOOKS_ADDON"), std::env::var_os("BILLABLE_BOOKS_COMPANY")) else {
        eprintln!("skipped: set BILLABLE_BOOKS_ADDON and BILLABLE_BOOKS_COMPANY to run it");
        return;
    };
    let mut id = [0u8; 8];
    getrandom::fill(&mut id).unwrap();
    let data = std::env::temp_dir().join(format!("billable-books-real-{}", id.iter().map(|b| format!("{b:02x}")).collect::<String>()));
    fs::create_dir_all(&data).unwrap();
    // A copy: opening a company file records it in the file's audit log.
    let copy = data.join("Test company.tally");
    fs::copy(PathBuf::from(&company), &copy).unwrap();

    let addon = BooksAddon::in_user_data(&data);
    let installed = addon.install(&PathBuf::from(program), chrono::Utc::now()).unwrap();
    assert_eq!(installed.protocol, 1);
    eprintln!("installed tally-books {} (schema {})", installed.version, installed.schema);

    let mut engine = addon.start().unwrap();
    assert_eq!(engine.trial_balance(None).unwrap_err().code(), Some("no_company"));
    let summary = engine.open(&copy, "Billable test").unwrap();
    eprintln!("{} · {} to {} · {} accounts", summary.name, summary.fiscal_year.start, summary.fiscal_year.end, summary.accounts);
    assert!(summary.accounts > 0);
    let tb = engine.trial_balance(None).unwrap();
    assert!(tb.balanced);
    assert_eq!(tb.total_debit_cents, tb.rows.iter().map(|r| r.debit_cents).sum::<i64>());
    assert_eq!(tb.total_credit_cents, tb.rows.iter().map(|r| r.credit_cents).sum::<i64>());
    eprintln!("trial balance {}: {} rows, {} / {}", tb.as_of, tb.rows.len(), cents_text(tb.total_debit_cents), cents_text(tb.total_credit_cents));
    let missing = engine.open(&data.join("nowhere.tally"), "Billable test").unwrap_err();
    assert_eq!(missing.code(), Some("company_file"));
    engine.shut_down();

    // The Install button: the same program, gzipped as FeedHQ serves it,
    // checked against the offer and installed from the bytes.
    let bytes = fs::read(PathBuf::from(std::env::var_os("BILLABLE_BOOKS_ADDON").unwrap())).unwrap();
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gzip.write_all(&bytes).unwrap();
    let gzip = gzip.finish().unwrap();
    let offer = Offer {
        version: installed.version.clone(),
        protocol: installed.protocol,
        schema: installed.schema,
        platform: Platform::Mac,
        sha256: installed.sha256.clone(),
        size: installed.size,
        packed_size: gzip.len() as u64,
    };
    let program = download::unpack(&gzip, &offer).unwrap();
    let again = addon.install_program(&program, chrono::Utc::now()).unwrap();
    assert_eq!((again.version.as_str(), again.sha256.as_str()), (installed.version.as_str(), installed.sha256.as_str()));
    let mut engine = addon.start().unwrap();
    assert!(engine.open(&copy, "Billable test").unwrap().accounts > 0);
    engine.shut_down();

    addon.remove().unwrap();
    assert!(addon.installed().is_none());
    assert!(copy.exists());
    fs::remove_dir_all(&data).unwrap();
}
