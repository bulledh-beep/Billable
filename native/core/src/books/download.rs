//! Getting the Books add-on from FeedHQ, for the Install button in
//! Settings → Add-ons.
//!
//! FeedHQ (`/api/billable/addons/books`, with the phone connection's token)
//! offers the newest build for this computer: its version, and the SHA-256
//! and size of the program. The program comes gzipped. It's un-gzipped here
//! and refused unless it's exactly the program that was offered, before
//! anything runs it; then it's installed like a chosen file
//! ([`super::BooksAddon::install_program`]), which runs it once to check that
//! it's the Books add-on.
//!
//! The HTTP is the app's; this holds the parts worth testing.

use std::{fmt, io::Read};

use flate2::read::GzDecoder;
use serde::Deserialize;

use super::{
    addon::{sha256_hex, MAX_SIZE},
    engine::ENGINE_NAME,
};

/// Which build of the add-on this computer runs. The Mac build is universal
/// (Apple silicon and Intel).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Mac,
    Windows,
}

impl Platform {
    /// This computer's, or `None` where there's no build of the add-on.
    pub fn this() -> Option<Platform> {
        if cfg!(target_os = "macos") {
            Some(Platform::Mac)
        } else if cfg!(windows) {
            Some(Platform::Windows)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Mac => "mac",
            Platform::Windows => "windows",
        }
    }
}

const PATH: &str = "/api/billable/addons/books";

/// Where to ask what's on offer.
pub fn offer_url(origin: &str, platform: Platform) -> String {
    format!("{}{PATH}?platform={}", origin.trim_end_matches('/'), platform.as_str())
}

/// Where to download the offered version (gzipped).
pub fn download_url(origin: &str, offer: &Offer) -> String {
    format!("{}{PATH}?platform={}&version={}", origin.trim_end_matches('/'), offer.platform.as_str(), offer.version)
}

/// The build FeedHQ offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub version: String,
    /// The protocol it speaks: Billable can run it only if this is
    /// [`super::PROTOCOL`].
    pub protocol: u32,
    /// The company file schema it writes.
    pub schema: u32,
    pub platform: Platform,
    /// SHA-256 of the program itself (not the gzip), hex.
    pub sha256: String,
    pub size: u64,
    pub packed_size: u64,
}

impl Offer {
    /// Whether this Billable can run it.
    pub fn runs_here(&self) -> bool {
        self.protocol == super::PROTOCOL
    }

    /// Whether it's newer than the installed `version`.
    pub fn is_newer_than(&self, version: &str) -> bool {
        match (numbers(&self.version), numbers(version)) {
            (Some(offered), Some(installed)) => offered > installed,
            // Something unexpected installed (a hand-built copy): offer ours.
            _ => self.version != version,
        }
    }
}

/// `"1.2.3"` → `(1, 2, 3)`.
fn numbers(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.');
    let mut next = || parts.next().filter(|p| !p.is_empty() && p.len() <= 6 && p.bytes().all(|b| b.is_ascii_digit()))?.parse().ok();
    let v = (next()?, next()?, next()?);
    parts.next().is_none().then_some(v)
}

/// What FeedHQ said when asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Offer(Offer),
    /// The token was refused: this computer isn't connected any more.
    Refused,
    /// This FeedHQ account may not have Books (FeedHQ's words).
    NotAllowed(String),
    /// No build for this computer, or a FeedHQ without add-ons.
    Unavailable,
    Failed(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOffer {
    name: String,
    version: String,
    protocol: u32,
    schema: u32,
    platform: String,
    sha256: String,
    size: u64,
    packed_size: u64,
}

#[derive(Deserialize)]
struct OfferBody {
    ok: bool,
    addon: Option<RawOffer>,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: Option<String>,
}

/// Reads FeedHQ's answer to [`offer_url`] for `platform`.
pub fn read_offer(status: u16, body: &str, platform: Platform) -> Answer {
    match status {
        200 => {
            let garbled = || Answer::Failed("FeedHQ's answer about Books didn't make sense. Try again later.".into());
            let Ok(OfferBody { ok: true, addon: Some(raw) }) = serde_json::from_str::<OfferBody>(body) else { return garbled() };
            let valid = raw.name == ENGINE_NAME
                && raw.platform == platform.as_str()
                && numbers(&raw.version).is_some()
                && raw.sha256.len() == 64
                && raw.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && (1..=MAX_SIZE).contains(&raw.size)
                && (1..=MAX_SIZE).contains(&raw.packed_size);
            if !valid {
                return garbled();
            }
            Answer::Offer(Offer { version: raw.version, protocol: raw.protocol, schema: raw.schema, platform, sha256: raw.sha256, size: raw.size, packed_size: raw.packed_size })
        }
        401 => Answer::Refused,
        403 => Answer::NotAllowed(
            serde_json::from_str::<ErrorBody>(body)
                .ok()
                .and_then(|b| b.error)
                .filter(|e| !e.trim().is_empty() && e.len() <= 300)
                .unwrap_or_else(|| "This FeedHQ account can't download Books.".into()),
        ),
        404 => Answer::Unavailable,
        s => Answer::Failed(format!("FeedHQ answered {s}. Try again later.")),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DownloadError {
    /// The gzip didn't un-gzip.
    Damaged,
    /// It un-gzipped, but isn't the program that was offered.
    NotOffered,
}

impl fmt::Display for DownloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DownloadError::Damaged => write!(f, "The Books download from FeedHQ was damaged. Try again."),
            DownloadError::NotOffered => write!(f, "The Books download from FeedHQ isn't the program it offered, so Billable won't run it. Try again."),
        }
    }
}

impl std::error::Error for DownloadError {}

/// Un-gzips the download and checks it's exactly the offered program (its
/// size and SHA-256). Never reads more than the offered size plus one byte.
pub fn unpack(gzip: &[u8], offer: &Offer) -> Result<Vec<u8>, DownloadError> {
    let mut program = Vec::with_capacity(offer.size.min(MAX_SIZE) as usize);
    GzDecoder::new(gzip).take(offer.size + 1).read_to_end(&mut program).map_err(|_| DownloadError::Damaged)?;
    if program.len() as u64 != offer.size || sha256_hex(&program) != offer.sha256 {
        return Err(DownloadError::NotOffered);
    }
    Ok(program)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::{write::GzEncoder, Compression};

    use super::*;

    const HASH: &str = "0025c937316c2427899fc2b471d8fa15a6c4e0be835de1ce6ed8ab1b35078aef";

    fn body(platform: &str, version: &str, sha256: &str, size: u64) -> String {
        format!(r#"{{"ok":true,"addon":{{"name":"tally-books","version":"{version}","protocol":1,"schema":8,"platform":"{platform}","sha256":"{sha256}","size":{size},"packedSize":2332744}}}}"#)
    }

    fn offer_for(program: &[u8]) -> Offer {
        Offer { version: "0.1.1".into(), protocol: 1, schema: 8, platform: Platform::Mac, sha256: sha256_hex(program), size: program.len() as u64, packed_size: 1 }
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut e = GzEncoder::new(Vec::new(), Compression::default());
        e.write_all(bytes).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn urls() {
        assert_eq!(offer_url("https://feedhq.app", Platform::Mac), "https://feedhq.app/api/billable/addons/books?platform=mac");
        assert_eq!(offer_url("https://feedhq.app/", Platform::Windows), "https://feedhq.app/api/billable/addons/books?platform=windows");
        let offer = Offer { platform: Platform::Windows, ..offer_for(b"MZ") };
        assert_eq!(download_url("https://feedhq.app", &offer), "https://feedhq.app/api/billable/addons/books?platform=windows&version=0.1.1");
    }

    #[test]
    fn reads_an_offer() {
        let answer = read_offer(200, &body("mac", "0.1.1", HASH, 4487424), Platform::Mac);
        assert_eq!(
            answer,
            Answer::Offer(Offer { version: "0.1.1".into(), protocol: 1, schema: 8, platform: Platform::Mac, sha256: HASH.into(), size: 4487424, packed_size: 2332744 })
        );
    }

    #[test]
    fn refuses_an_offer_that_does_not_add_up() {
        let failed = |a: Answer| matches!(a, Answer::Failed(_));
        // Another computer's build.
        assert!(failed(read_offer(200, &body("windows", "0.1.1", HASH, 10), Platform::Mac)));
        // Versions are numbers, so they can go in the download link as they are.
        assert!(failed(read_offer(200, &body("mac", "0.1.1&x=1", HASH, 10), Platform::Mac)));
        assert!(failed(read_offer(200, &body("mac", "0.1", HASH, 10), Platform::Mac)));
        assert!(failed(read_offer(200, &body("mac", "0.1.1", "abc", 10), Platform::Mac)));
        assert!(failed(read_offer(200, &body("mac", "0.1.1", &HASH.to_uppercase(), 10), Platform::Mac)));
        assert!(failed(read_offer(200, &body("mac", "0.1.1", HASH, 0), Platform::Mac)));
        assert!(failed(read_offer(200, &body("mac", "0.1.1", HASH, MAX_SIZE + 1), Platform::Mac)));
        assert!(failed(read_offer(200, &body("mac", "0.1.1", HASH, 10).replace("tally-books", "other"), Platform::Mac)));
        assert!(failed(read_offer(200, r#"{"ok":false}"#, Platform::Mac)));
        assert!(failed(read_offer(200, "<html>", Platform::Mac)));
    }

    #[test]
    fn reads_refusals() {
        assert_eq!(read_offer(401, "", Platform::Mac), Answer::Refused);
        assert_eq!(read_offer(403, r#"{"ok":false,"code":"not_allowed","error":"Not for you."}"#, Platform::Mac), Answer::NotAllowed("Not for you.".into()));
        assert_eq!(read_offer(403, "<html>", Platform::Mac), Answer::NotAllowed("This FeedHQ account can't download Books.".into()));
        // An older FeedHQ without the route answers 404 too.
        assert_eq!(read_offer(404, "<html>", Platform::Mac), Answer::Unavailable);
        assert!(matches!(read_offer(500, "", Platform::Mac), Answer::Failed(m) if m.contains("500")));
    }

    #[test]
    fn compares_versions() {
        let offer = |v: &str| Offer { version: v.into(), ..offer_for(b"x") };
        assert!(offer("0.1.2").is_newer_than("0.1.1"));
        assert!(offer("0.10.0").is_newer_than("0.9.9"));
        assert!(offer("1.0.0").is_newer_than("0.99.99"));
        assert!(!offer("0.1.1").is_newer_than("0.1.1"));
        assert!(!offer("0.1.0").is_newer_than("0.1.1"));
        assert!(offer("0.1.1").is_newer_than("dev"));
        assert!(offer("0.1.1").runs_here());
        assert!(!Offer { protocol: 2, ..offer("0.2.0") }.runs_here());
    }

    #[test]
    fn unpacks_the_offered_program() {
        let program = b"\xcf\xfa\xed\xfe the add-on".to_vec();
        assert_eq!(unpack(&gzip(&program), &offer_for(&program)).unwrap(), program);
    }

    #[test]
    fn refuses_anything_else() {
        let program = b"\xcf\xfa\xed\xfe the add-on".to_vec();
        let offer = offer_for(&program);
        // Damaged on the way.
        let mut cut = gzip(&program);
        cut.truncate(cut.len() / 2);
        assert_eq!(unpack(&cut, &offer), Err(DownloadError::Damaged));
        assert_eq!(unpack(b"not gzip", &offer), Err(DownloadError::Damaged));
        // Same size, other bytes.
        let mut other = program.clone();
        other[5] ^= 1;
        assert_eq!(unpack(&gzip(&other), &offer), Err(DownloadError::NotOffered));
        // Longer than offered: refused without reading it all.
        let mut longer = program.clone();
        longer.extend(std::iter::repeat_n(0u8, 1 << 20));
        assert_eq!(unpack(&gzip(&longer), &offer), Err(DownloadError::NotOffered));
        assert_eq!(unpack(&gzip(&program[..4]), &offer), Err(DownloadError::NotOffered));
    }
}
