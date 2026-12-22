//! The Books add-on for real. Set `BILLABLE_BOOKS_ADDON` to a `tally-books`
//! program and `BILLABLE_BOOKS_COMPANY` to a test company file, and this
//! installs the program into a throwaway data folder, opens a copy of the
//! file and reads its trial balance. Skipped when they aren't set: the
//! add-on is built elsewhere, so this repository's CI doesn't have it.

use std::{fs, path::PathBuf};

use std::io::Write;

use billable_core::books::{
    cents_text, download,
    ledger::{new_form_id, Direction, EntryForm, JournalForm, JournalLine, MoneyForm},
    BooksAddon, Offer, Platform,
};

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

/// Working in the sample company, the way the Books screens do. Needs only
/// `BILLABLE_BOOKS_ADDON`.
#[test]
fn works_in_the_sample_company() {
    let Some(program) = std::env::var_os("BILLABLE_BOOKS_ADDON") else {
        eprintln!("skipped: set BILLABLE_BOOKS_ADDON to run it");
        return;
    };
    let data = std::env::temp_dir().join(new_form_id());
    fs::create_dir_all(&data).unwrap();
    let addon = BooksAddon::in_user_data(&data);
    addon.install(&PathBuf::from(program), chrono::Utc::now()).unwrap();
    let mut engine = addon.start().unwrap();
    let today = chrono::Local::now().date_naive();
    engine.set_today(today);
    let company = engine.create_sample(&data.join("Sample.tally"), "Billable test").unwrap();
    assert!(company.test_file);
    assert_eq!(company.writable, Some(true));
    assert_eq!(company.session_date, today);

    let accounts = engine.accounts().unwrap();
    assert!(accounts.iter().any(|a| a.holds_money() && a.postable));
    let codes = engine.tax_codes().unwrap();
    assert!(codes.iter().any(|c| c.code == "G" && c.purchases));
    let before = engine.entries("", 10).unwrap();
    assert_eq!(before.entries.len(), 10);

    let mut money = MoneyForm {
        direction: Direction::Out,
        date: today,
        account: 2150,
        category: 5510,
        amount_cents: 2_100,
        tax_code: Some("G".into()),
        tax_included: true,
        source: "R-77".into(),
        comment: "Team lunch".into(),
    };
    let preview = engine.preview(&money).unwrap();
    assert_eq!((preview.net_cents, preview.taxes[0].amount_cents), (2_000, 100));
    let id = new_form_id();
    let posted = engine.post(&EntryForm::Money(money.clone()), &id).unwrap();
    assert_eq!(engine.post(&EntryForm::Money(money.clone()), &id).unwrap(), posted);
    assert_eq!(posted.money.as_ref(), Some(&money));
    money.amount_cents = 4_200;
    let fixed = engine.correct(posted.id, &EntryForm::Money(money), "Half the bill", &new_form_id()).unwrap();
    assert_eq!(fixed.corrects, Some(posted.id));
    let undone = engine.reverse(fixed.id, "Not ours").unwrap();
    assert_eq!(undone.reverses, Some(fixed.id));

    let line = |account, debit_cents, credit_cents| JournalLine { account, debit_cents, credit_cents, memo: String::new() };
    let journal = JournalForm { date: today, source: String::new(), comment: "Move to petty cash".into(), lines: vec![line(1080, 5_000, 0), line(1060, 0, 5_000)] };
    engine.post(&EntryForm::Journal(journal), &new_form_id()).unwrap();
    engine.add_account(5630, "Studio rent", "").unwrap();

    assert_eq!(engine.entries("", 10).unwrap().total, before.total + 5);
    let cash = engine.activity(1080).unwrap();
    assert_eq!((cash.lines.len(), cash.closing_cents), (1, 5_000));
    let income = engine.income_statement().unwrap();
    assert_eq!(income.net_income_cents, income.total_revenue_cents - income.total_expense_cents);
    assert!(engine.balance_sheet().unwrap().balanced);
    assert!(engine.trial_balance(None).unwrap().balanced);
    engine.shut_down();
    fs::remove_dir_all(&data).unwrap();
}

/// Another program's journal becomes a company, a bank statement is sorted
/// into it, and the accountant's files come out. Needs only
/// `BILLABLE_BOOKS_ADDON`.
#[test]
fn opens_other_programs_files() {
    use billable_core::books::files::{DateOrder, Export, ImportChoices, ReadFiles, SortAs, ASK_DATES};
    use billable_core::books::ledger::Group;

    let Some(program) = std::env::var_os("BILLABLE_BOOKS_ADDON") else {
        eprintln!("skipped: set BILLABLE_BOOKS_ADDON to run it");
        return;
    };
    let data = std::env::temp_dir().join(new_form_id());
    fs::create_dir_all(&data).unwrap();
    let addon = BooksAddon::in_user_data(&data);
    addon.install(&PathBuf::from(program), chrono::Utc::now()).unwrap();
    let mut engine = addon.start().unwrap();
    engine.set_today(chrono::NaiveDate::from_ymd_opt(2026, 12, 22).unwrap());

    let journal = data.join("Journal.csv");
    fs::write(&journal, "Example Co,,,,\nJournal,,,,\nDate,Memo,Account,Debit,Credit\n03/04/2026,Tripod,Mystery,40.00,\n,,Chequing,,40.00\n").unwrap();
    let asked = engine.read_files(&[journal.clone()], None).unwrap_err();
    assert_eq!(asked.code(), Some(ASK_DATES), "{asked}");
    let ReadFiles::Books(found) = engine.read_files(&[journal], Some(DateOrder::DayFirst)).unwrap() else { panic!("not books") };
    assert_eq!(found.company.as_deref(), Some("Example Co"));
    assert_eq!(found.entries, 1);
    let mystery = found.accounts.iter().find(|a| a.name == "Mystery").unwrap();
    assert!(mystery.guessed);
    let choices = ImportChoices { name: "Example Co".into(), fiscal_month: 1, opening_date: None, groups: [(mystery.index, Group::Asset)].into() };
    let company = engine.import_files(&data.join("a.tally"), "sam", &choices).unwrap();
    assert!(company.test_file);
    assert_eq!(engine.accounts().unwrap().iter().find(|a| a.name == "Mystery").unwrap().group, Group::Asset);

    let company = engine.create_company(&data.join("b.tally"), "sam", "New Co", 4).unwrap();
    assert_eq!(company.fiscal_year.start.to_string(), "2026-04-01");
    assert_eq!(engine.bank_lines(None).unwrap().accounts, []);
    let statement = data.join("bank.csv");
    fs::write(&statement, "Date,Description,Amount\n2026-12-15,COFFEE BAR,-5.25\n2026-12-16,OLD,1.00\n").unwrap();
    let ReadFiles::Bank(bank) = engine.read_files(&[statement], None).unwrap() else { panic!("not a statement") };
    assert_eq!((bank.lines, bank.in_cents, bank.out_cents), (2, 100, 525));
    assert_eq!(engine.import_bank(1060, false).unwrap().added, 2);
    let left = engine.bank_lines(None).unwrap();
    assert_eq!((left.account, left.left()), (Some(1060), 2));
    let sorted = engine
        .sort_bank_lines(&[(left.lines[0].id, SortAs::Category { account: 5510, tax_code: Some("G".into()) }), (left.lines[1].id, SortAs::Ignore), (999, SortAs::Ignore)])
        .unwrap();
    assert_eq!((sorted.sorted, sorted.failed.len()), (2, 1));
    assert_eq!(engine.bank_lines(None).unwrap().left(), 0);
    for what in [Export::Workbook, Export::Statements, Export::Journal] {
        let to = data.join(what.file_name("New Co", company.session_date));
        engine.export(what, &to).unwrap();
        assert!(fs::metadata(to).unwrap().len() > 200);
    }
    engine.shut_down();
    fs::remove_dir_all(&data).unwrap();
}
