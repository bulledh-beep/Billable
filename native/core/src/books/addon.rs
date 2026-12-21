//! Installing and removing the Books add-on.
//!
//! The add-on is one program file. Installing copies it into
//! `<user data>/addons/books/`, checks that it starts and introduces itself
//! as the Books add-on, and writes `addon.json` with its version and SHA-256.
//! Before each start the file is checked against that hash, so a file that
//! changed since it was installed isn't run.
//!
//! The copy is written fresh (not copied with the file system's extras), so a
//! downloaded file's quarantine or "from the internet" mark doesn't follow
//! it. Company files never live in this folder: removing the add-on leaves
//! every company file where the person saved it.

use std::{
    fmt, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::engine::{Engine, EngineError};

/// The program's file name in the add-on folder.
pub const PROGRAM: &str = if cfg!(windows) { "tally-books.exe" } else { "tally-books" };

/// Where a new copy waits while it's checked. Windows only runs `.exe` files.
const STAGING: &str = if cfg!(windows) { "tally-books-new.exe" } else { "tally-books-new" };

const META: &str = "addon.json";

/// A file bigger than this isn't the add-on (it's a few megabytes).
pub(crate) const MAX_SIZE: u64 = 256 * 1024 * 1024;

/// What's installed, from `addon.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub version: String,
    pub protocol: u32,
    /// The company file schema version this add-on writes.
    pub schema: u32,
    /// The program file's SHA-256, in hex.
    pub sha256: String,
    pub size: u64,
    /// When it was installed, RFC 3339 in UTC.
    pub installed_at: String,
}

#[derive(Debug)]
pub enum AddonError {
    /// The chosen file couldn't be read.
    Read(io::Error),
    /// The chosen file isn't a program for this computer.
    NotAProgram,
    /// It's a program, but not the Books add-on.
    NotBooks(EngineError),
    /// The add-on folder couldn't be written.
    Write(io::Error),
    /// Books isn't installed.
    NotInstalled,
    /// The installed program isn't the file that was installed.
    Changed,
    /// The add-on didn't start, or speaks another protocol.
    Engine(EngineError),
}

impl fmt::Display for AddonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AddonError::Read(e) => write!(f, "Couldn't read that file: {e}"),
            AddonError::NotAProgram => write!(f, "That file isn't a program for this computer. Choose the tally-books file from the Books add-on download."),
            AddonError::NotBooks(_) => write!(f, "That program isn't the Books add-on. Choose the tally-books file from the Books add-on download."),
            AddonError::Write(e) => write!(f, "Couldn't save the add-on: {e}"),
            AddonError::NotInstalled => write!(f, "Books isn't installed. Install it in Settings → Add-ons."),
            AddonError::Changed => write!(f, "The Books add-on's file has changed since it was installed, so Billable won't run it. Install it again in Settings → Add-ons."),
            AddonError::Engine(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for AddonError {}

/// The Books add-on's folder.
#[derive(Clone, Debug)]
pub struct BooksAddon {
    dir: PathBuf,
}

impl BooksAddon {
    /// The add-on in Billable's data folder (`billable_core::user_data_dir()`).
    pub fn in_user_data(user_data: &Path) -> BooksAddon {
        BooksAddon { dir: user_data.join("addons").join("books") }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn program(&self) -> PathBuf {
        self.dir.join(PROGRAM)
    }

    /// What's installed, or `None`.
    pub fn installed(&self) -> Option<Installed> {
        let meta = fs::read(self.dir.join(META)).ok()?;
        let installed: Installed = serde_json::from_slice(&meta).ok()?;
        self.program().is_file().then_some(installed)
    }

    /// Checks the installed program against its hash and starts it.
    pub fn start(&self) -> Result<Engine, AddonError> {
        let installed = self.installed().ok_or(AddonError::NotInstalled)?;
        let bytes = fs::read(self.program()).map_err(|_| AddonError::NotInstalled)?;
        if sha256_hex(&bytes) != installed.sha256 {
            return Err(AddonError::Changed);
        }
        Engine::spawn(&self.program()).map_err(AddonError::Engine)
    }

    /// Installs (or replaces) the add-on from `source`, a file the person
    /// chose. Any running copy of the add-on must be stopped first
    /// ([`Engine::shut_down`]).
    pub fn install(&self, source: &Path, now: DateTime<Utc>) -> Result<Installed, AddonError> {
        let size = fs::metadata(source).map_err(AddonError::Read)?.len();
        if size > MAX_SIZE {
            return Err(AddonError::NotAProgram);
        }
        let bytes = fs::read(source).map_err(AddonError::Read)?;
        self.install_program(&bytes, now)
    }

    /// Installs (or replaces) the add-on from the program's bytes, such as a
    /// download already checked against what FeedHQ offered
    /// ([`super::download::unpack`]). The same checks as a chosen file: it
    /// has to look like a program and introduce itself as the add-on. Any
    /// running copy must be stopped first.
    pub fn install_program(&self, bytes: &[u8], now: DateTime<Utc>) -> Result<Installed, AddonError> {
        if bytes.len() as u64 > MAX_SIZE || !looks_like_program(bytes) {
            return Err(AddonError::NotAProgram);
        }
        fs::create_dir_all(&self.dir).map_err(AddonError::Write)?;
        let staging = self.dir.join(STAGING);
        let _ = fs::remove_file(&staging);
        write_program(&staging, bytes).map_err(AddonError::Write)?;
        // Run the new copy once: it has to say it's the Books add-on.
        let hello = match Engine::spawn(&staging) {
            Ok(engine) => {
                let hello = engine.hello().clone();
                engine.shut_down();
                hello
            }
            Err(e) => {
                let _ = fs::remove_file(&staging);
                return Err(match e {
                    EngineError::Protocol { .. } => AddonError::Engine(e),
                    other => AddonError::NotBooks(other),
                });
            }
        };
        if let Err(e) = fs::rename(&staging, self.program()) {
            let _ = fs::remove_file(&staging);
            return Err(AddonError::Write(e));
        }
        let installed = Installed {
            version: hello.version,
            protocol: hello.protocol,
            schema: hello.schema,
            sha256: sha256_hex(bytes),
            size: bytes.len() as u64,
            installed_at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        };
        let meta = serde_json::to_vec_pretty(&installed).map_err(|e| AddonError::Write(io::Error::other(e)))?;
        let temp = self.dir.join(format!("{META}.new"));
        fs::write(&temp, meta).and_then(|()| fs::rename(&temp, self.dir.join(META))).map_err(AddonError::Write)?;
        Ok(installed)
    }

    /// Removes the add-on. Company files aren't here and aren't touched.
    /// Any running copy must be stopped first.
    pub fn remove(&self) -> io::Result<()> {
        for name in [META, PROGRAM, STAGING] {
            match fs::remove_file(self.dir.join(name)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        // Only if nothing else is left in it.
        let _ = fs::remove_dir(&self.dir);
        Ok(())
    }
}

/// Whether `bytes` start like a program this computer could run: a Windows
/// program on Windows; a Mac (Mach-O, including universal) or Linux (ELF)
/// program, or a script with a `#!` line, elsewhere. Anything else is
/// refused before it's run.
pub fn looks_like_program(bytes: &[u8]) -> bool {
    if cfg!(windows) {
        return bytes.starts_with(b"MZ");
    }
    const MAGIC: [&[u8]; 7] = [
        b"\x7fELF",
        &[0xfe, 0xed, 0xfa, 0xce],
        &[0xfe, 0xed, 0xfa, 0xcf],
        &[0xce, 0xfa, 0xed, 0xfe],
        &[0xcf, 0xfa, 0xed, 0xfe],
        &[0xca, 0xfe, 0xba, 0xbe],
        b"#!",
    ];
    MAGIC.iter().any(|m| bytes.starts_with(m))
}

fn write_program(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let mut id = [0u8; 8];
        getrandom::fill(&mut id).unwrap();
        let dir = std::env::temp_dir().join(format!("billable-books-{name}-{}", sha256_hex(&id)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn spots_programs() {
        assert!(!looks_like_program(b""));
        assert!(!looks_like_program(b"name,amount\n"));
        assert!(!looks_like_program(b"SQLite format 3\0"));
        if cfg!(windows) {
            assert!(looks_like_program(b"MZ\x90\0"));
            assert!(!looks_like_program(b"\x7fELF"));
        } else {
            assert!(looks_like_program(&[0xcf, 0xfa, 0xed, 0xfe, 7, 0, 0, 1]));
            assert!(looks_like_program(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2]));
            assert!(looks_like_program(b"\x7fELF\x02"));
            assert!(looks_like_program(b"#!/bin/sh\n"));
            assert!(!looks_like_program(b"MZ\x90\0"));
        }
    }

    #[test]
    fn nothing_installed_at_first() {
        let data = temp_dir("empty");
        let addon = BooksAddon::in_user_data(&data);
        assert_eq!(addon.installed(), None);
        assert!(matches!(addon.start(), Err(AddonError::NotInstalled)));
        addon.remove().unwrap();
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn refuses_a_file_that_is_not_a_program() {
        let data = temp_dir("not-program");
        let source = data.join("chart.csv");
        fs::write(&source, "number,name\n1060,Chequing\n").unwrap();
        let addon = BooksAddon::in_user_data(&data);
        assert!(matches!(addon.install(&source, Utc::now()), Err(AddonError::NotAProgram)));
        assert_eq!(addon.installed(), None);
        fs::remove_dir_all(&data).unwrap();
    }

    /// The add-on stand-ins below are shell scripts: they say hello and then
    /// answer `close` until stdin ends, like the real program.
    #[cfg(unix)]
    mod with_programs {
        use super::*;

        fn script(dir: &Path, name: &str, hello: &str) -> PathBuf {
            let path = dir.join(name);
            let body = format!(
                "#!/bin/sh\necho '{hello}'\nwhile read line; do\n  id=$(echo \"$line\" | sed 's/.*\"id\":\\([0-9]*\\).*/\\1/')\n  echo \"{{\\\"id\\\":$id,\\\"ok\\\":{{}}}}\"\ndone\n"
            );
            fs::write(&path, body).unwrap();
            path
        }

        const HELLO: &str = r#"{"hello":{"name":"tally-books","protocol":1,"version":"0.1.1","schema":8}}"#;

        #[test]
        fn installs_checks_starts_and_removes() {
            let data = temp_dir("install");
            let source = script(&data, "tally-books-download", HELLO);
            let addon = BooksAddon::in_user_data(&data);
            let now = DateTime::parse_from_rfc3339("2026-12-21T19:00:00-07:00").unwrap().with_timezone(&Utc);
            let installed = addon.install(&source, now).unwrap();
            assert_eq!(installed.version, "0.1.1");
            assert_eq!(installed.protocol, 1);
            assert_eq!(installed.schema, 8);
            assert_eq!(installed.installed_at, "2026-12-22T02:00:00Z");
            assert_eq!(installed.sha256, sha256_hex(&fs::read(&source).unwrap()));
            assert_eq!(addon.installed(), Some(installed.clone()));
            assert!(!addon.dir().join(STAGING).exists());
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(addon.program()).unwrap().permissions().mode() & 0o777, 0o755);
            }

            // The Install button hands over the downloaded bytes instead.
            let again = addon.install_program(&fs::read(&source).unwrap(), now).unwrap();
            assert_eq!(again.sha256, installed.sha256);
            assert!(matches!(addon.install_program(b"name,amount\n", now), Err(AddonError::NotAProgram)));
            assert_eq!(addon.installed(), Some(again));

            let mut engine = addon.start().unwrap();
            assert_eq!(engine.hello().name, "tally-books");
            engine.close().unwrap();
            engine.shut_down();

            // A company file elsewhere in the data folder survives removal.
            let company = data.join("Test Co.tally");
            fs::write(&company, "company").unwrap();
            addon.remove().unwrap();
            assert_eq!(addon.installed(), None);
            assert!(!addon.dir().exists());
            assert!(company.exists());
            fs::remove_dir_all(&data).unwrap();
        }

        #[test]
        fn a_changed_program_is_not_run() {
            let data = temp_dir("changed");
            let source = script(&data, "download", HELLO);
            let addon = BooksAddon::in_user_data(&data);
            addon.install(&source, Utc::now()).unwrap();
            let mut bytes = fs::read(addon.program()).unwrap();
            bytes.extend_from_slice(b"# changed\n");
            fs::write(addon.program(), bytes).unwrap();
            assert!(matches!(addon.start(), Err(AddonError::Changed)));
            fs::remove_dir_all(&data).unwrap();
        }

        #[test]
        fn refuses_another_program_and_keeps_the_installed_one() {
            let data = temp_dir("other");
            let addon = BooksAddon::in_user_data(&data);
            let good = script(&data, "good", HELLO);
            let first = addon.install(&good, Utc::now()).unwrap();

            let other = script(&data, "other", r#"{"hello":{"name":"not-books","protocol":1,"version":"1","schema":1}}"#);
            assert!(matches!(addon.install(&other, Utc::now()), Err(AddonError::NotBooks(_))));
            let silent = data.join("silent");
            fs::write(&silent, "#!/bin/sh\nexit 0\n").unwrap();
            assert!(matches!(addon.install(&silent, Utc::now()), Err(AddonError::NotBooks(_))));
            let newer = script(&data, "newer", r#"{"hello":{"name":"tally-books","protocol":2,"version":"0.9.0","schema":12}}"#);
            let e = addon.install(&newer, Utc::now()).unwrap_err();
            assert!(matches!(e, AddonError::Engine(EngineError::Protocol { theirs: 2 })));
            assert!(e.to_string().contains("different Billable"));

            assert_eq!(addon.installed(), Some(first));
            assert!(!addon.dir().join(STAGING).exists());
            fs::remove_dir_all(&data).unwrap();
        }

        #[test]
        fn replaces_an_older_version() {
            let data = temp_dir("replace");
            let addon = BooksAddon::in_user_data(&data);
            addon.install(&script(&data, "old", HELLO), Utc::now()).unwrap();
            let newer = script(&data, "new", r#"{"hello":{"name":"tally-books","protocol":1,"version":"0.2.0","schema":9}}"#);
            let installed = addon.install(&newer, Utc::now()).unwrap();
            assert_eq!(installed.version, "0.2.0");
            assert_eq!(addon.start().unwrap().hello().version, "0.2.0");
            fs::remove_dir_all(&data).unwrap();
        }
    }
}
