//! Books: the company's books, kept by the Books add-on.
//!
//! Books isn't part of Billable. It's a separate program that the person
//! installs from Settings → Add-ons, and it keeps a company file (a file of
//! its own, never a Billable profile). Billable runs the program with no
//! window and asks it for everything over a small protocol: JSON, one object
//! per line, on the program's stdin and stdout. Billable never opens the
//! company file itself and does no accounting: every amount it shows comes
//! from the add-on, in whole cents.
//!
//! - [`addon`]: installing, checking and removing the add-on program.
//! - [`download`]: getting it from FeedHQ for the Install button.
//! - [`engine`]: running it and asking it things (protocol 1).
//! - [`files`]: opening QuickBooks, Xero, Sage, spreadsheet and bank files, and exports.
//! - [`ledger`]: the entries, accounts and reports it answers with, and posting.
//!
//! Nothing from a Billable profile goes to the add-on, and data sync between
//! Macs doesn't carry the add-on or any company file.

pub mod addon;
pub mod download;
pub mod engine;
pub mod files;
pub mod ledger;

pub use addon::{AddonError, BooksAddon, Installed};
pub use download::{Answer, DownloadError, Offer, Platform};
pub use engine::{CompanySummary, Engine, EngineError, FiscalYear, Hello, TrialBalance, TrialBalanceRow, PROTOCOL};

/// Whole cents as dollars for the screen: `105000` → `"$1,050.00"`,
/// `-5` → `"-$0.05"`. Integer arithmetic only; the add-on did the sums.
pub fn cents_text(cents: i64) -> String {
    let abs = (cents as i128).unsigned_abs();
    let dollars = (abs / 100).to_string();
    let mut grouped = String::with_capacity(dollars.len() + dollars.len() / 3);
    for (i, ch) in dollars.chars().enumerate() {
        if i > 0 && (dollars.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{}${grouped}.{:02}", if cents < 0 { "-" } else { "" }, abs % 100)
}

#[cfg(test)]
mod tests {
    use super::cents_text;

    #[test]
    fn cents_as_dollars() {
        assert_eq!(cents_text(0), "$0.00");
        assert_eq!(cents_text(5), "$0.05");
        assert_eq!(cents_text(-5), "-$0.05");
        assert_eq!(cents_text(99_999), "$999.99");
        assert_eq!(cents_text(105_000), "$1,050.00");
        assert_eq!(cents_text(4_000_000), "$40,000.00");
        assert_eq!(cents_text(5_384_000), "$53,840.00");
        assert_eq!(cents_text(-123_456_789), "-$1,234,567.89");
        assert_eq!(cents_text(i64::MAX), "$92,233,720,368,547,758.07");
        assert_eq!(cents_text(i64::MIN), "-$92,233,720,368,547,758.08");
    }
}
