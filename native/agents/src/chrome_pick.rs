//! Which Claude in Chrome browser is this Mac's own.
//!
//! Claude in Chrome connects Claude Code to every Chrome signed in to the
//! same Claude account, on any computer, and a session uses the browser
//! picked last, which may be on another Mac. A headless Mac doing the jobs
//! then drives the person's laptop, and a take-over shows the wrong Chrome.
//!
//! The extension keeps its device id in this Mac's Chrome profile, so the
//! ids Claude Code lists (`get_chrome_browsers`) that show up in those files
//! are this Mac's. Billable picks that one (`select_chrome_browser`), which
//! Claude Code also remembers for the chats after.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// Claude in Chrome's extension id in the Chrome Web Store.
pub const EXTENSION_ID: &str = "fcoeoabgfenejglbffodgkkbkcdhcgfn";
/// Request ids Billable gives its own Chrome control requests.
pub const LIST_REQUEST: &str = "billable-chrome-list";
const SELECT_REQUEST: &str = "billable-chrome-select";
/// A file bigger than this isn't the extension's settings.
const MAX_FILE: u64 = 32 * 1024 * 1024;

pub fn list_line() -> String {
    json!({"type":"control_request","request_id":LIST_REQUEST,"request":{"subtype":"get_chrome_browsers"}}).to_string()
}

/// The device ids in a `get_chrome_browsers` answer, and the one in use.
pub fn browsers(response: &Value) -> (Vec<String>, Option<String>) {
    let list = response.get("browsers").and_then(Value::as_array).cloned().unwrap_or_default();
    let ids: Vec<String> = list.iter().filter_map(|b| b.get("device_id").and_then(Value::as_str)).filter(|id| valid(id)).map(str::to_string).collect();
    let current = list.iter().find(|b| b.get("current").and_then(Value::as_bool) == Some(true)).and_then(|b| b.get("device_id").and_then(Value::as_str)).map(str::to_string);
    (ids, current)
}

fn valid(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// What to send Claude Code once it has listed the browsers: pick this
/// Mac's. Nothing when none of them is this Mac's.
pub fn pick_lines(ids: &[String], local: &[String]) -> Vec<String> {
    let Some(mine) = ids.iter().find(|id| local.contains(id)) else {
        return Vec::new();
    };
    vec![json!({"type":"control_request","request_id":SELECT_REQUEST,"request":{"subtype":"select_chrome_browser","device_id":mine}}).to_string()]
}

/// The answer to Billable's pick, which needs nothing more.
pub fn is_own_answer(request_id: &str) -> bool {
    request_id == SELECT_REQUEST
}

/// Of `ids`, the ones found in this Mac's Chrome profiles.
pub fn local_ids(ids: &[String]) -> Vec<String> {
    match chrome_dir() {
        Some(dir) => found_in(&dir, ids),
        None => Vec::new(),
    }
}

fn chrome_dir() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join("Library/Application Support/Google/Chrome"))
}

/// Of `ids`, the ones written in the extension's own storage under any
/// profile in `chrome` (plain or UTF-16, as Chrome keeps strings).
pub fn found_in(chrome: &Path, ids: &[String]) -> Vec<String> {
    let mut files = Vec::new();
    let Ok(profiles) = std::fs::read_dir(chrome) else {
        return Vec::new();
    };
    for p in profiles.flatten() {
        if p.file_type().is_ok_and(|t| t.is_dir()) {
            extension_files(&p.path(), 0, false, &mut files);
        }
    }
    let mut out = Vec::new();
    for f in files {
        let Ok(bytes) = std::fs::read(&f) else {
            continue;
        };
        for id in ids {
            if !out.contains(id) && (contains(&bytes, id.as_bytes()) || contains(&bytes, &utf16(id))) {
                out.push(id.clone());
            }
        }
    }
    // In the order Claude Code listed them.
    ids.iter().filter(|id| out.contains(id)).cloned().collect()
}

/// Files under folders named for the extension (its settings, IndexedDB and
/// storage), but not its code.
fn extension_files(dir: &Path, depth: usize, inside: bool, out: &mut Vec<PathBuf>) {
    if depth > 6 || out.len() > 2000 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(kind) = e.file_type() else {
            continue;
        };
        let name = e.file_name().to_string_lossy().to_string();
        if kind.is_dir() {
            if name == "Extensions" || name == "Cache" || name == "Code Cache" || name == "GPUCache" {
                continue;
            }
            extension_files(&e.path(), depth + 1, inside || name.contains(EXTENSION_ID), out);
        } else if inside && kind.is_file() && e.metadata().is_ok_and(|m| m.len() <= MAX_FILE) {
            out.push(e.path());
        }
    }
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_this_macs_browser_in_the_extensions_storage() {
        let dir = std::env::temp_dir().join(format!("billable-chrome-{}", std::process::id()));
        let settings = dir.join("Default/Local Extension Settings").join(EXTENSION_ID);
        let other = dir.join("Profile 2/IndexedDB").join(format!("chrome-extension_{EXTENSION_ID}_0.indexeddb.leveldb"));
        let code = dir.join("Default/Extensions").join(EXTENSION_ID);
        for d in [&settings, &other, &code] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(settings.join("000003.log"), b"\x01\x02deviceId\"aaaa-1111\"\x00").unwrap();
        std::fs::write(other.join("000005.ldb"), utf16("cccc-3333")).unwrap();
        // Its code mentions an id, but that isn't where it keeps its own.
        std::fs::write(code.join("x.js"), b"bbbb-2222").unwrap();
        std::fs::write(dir.join("Default/Preferences"), b"bbbb-2222").unwrap();
        let ids: Vec<String> = ["bbbb-2222", "cccc-3333", "aaaa-1111"].iter().map(|s| s.to_string()).collect();
        assert_eq!(found_in(&dir, &ids), vec!["cccc-3333".to_string(), "aaaa-1111".to_string()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn picks_only_a_browser_on_this_mac() {
        let (ids, current) = browsers(&json!({"browsers":[{"device_id":"mbp-1","name":"Chrome","current":true},{"device_id":"mini-2","name":"Chrome"},{"device_id":"bad id!"}]}));
        assert_eq!(ids, vec!["mbp-1".to_string(), "mini-2".to_string()]);
        assert_eq!(current.as_deref(), Some("mbp-1"));
        let lines = pick_lines(&ids, &["mini-2".to_string()]);
        assert_eq!(lines.len(), 1);
        let select: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(select["request"], json!({"subtype":"select_chrome_browser","device_id":"mini-2"}));
        assert!(pick_lines(&ids, &[]).is_empty());
    }
}
