//! HTML → A4 PDF on Windows, standing in for Electron's
//! `webContents.printToPDF({ pageSize: 'A4', printBackground: true, margins: 0 })`.
//!
//! Every Windows 10 and 11 PC has Microsoft Edge, which is Chromium, so it
//! prints exactly as Electron did: Edge runs headless with a throwaway
//! profile, prints the page to a file, and quits. A4 with no margins and
//! printed backgrounds are asked for in the page's own CSS.

use std::{
    os::windows::process::CommandExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context as _, Result};
use gpui::{App, Task};

const NO_WINDOW: u32 = 0x0800_0000;
const TIMEOUT: Duration = Duration::from_secs(60);
/// What Electron's options did: A4, no margins, backgrounds printed.
const PRINT_CSS: &str = "<style>@page{size:A4;margin:0}html,body,*{-webkit-print-color-adjust:exact!important;print-color-adjust:exact!important}</style>";

/// Edge, else Chrome, in their usual install folders.
fn browser() -> Option<PathBuf> {
    let mut found = Vec::new();
    for var in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(var) {
            let base = PathBuf::from(base);
            found.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
            found.push(base.join(r"Google\Chrome\Application\chrome.exe"));
        }
    }
    found.into_iter().find(|p| p.is_file())
}

/// A temporary folder that's removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<TempDir> {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("billable-pdf-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(TempDir(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The page with the print settings added to its head.
fn with_print_css(html: &str) -> String {
    match html.find("</head>") {
        Some(i) => format!("{}{PRINT_CSS}{}", &html[..i], &html[i..]),
        None => format!("{PRINT_CSS}{html}"),
    }
}

fn file_url(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let encoded: String = s
        .chars()
        .map(|c| match c {
            ' ' => "%20".to_string(),
            '#' => "%23".to_string(),
            '%' => "%25".to_string(),
            c => c.to_string(),
        })
        .collect();
    format!("file:///{encoded}")
}

fn render(html: String) -> Result<Vec<u8>> {
    let exe = browser().ok_or_else(|| anyhow!("Microsoft Edge is needed to make PDFs, and it wasn't found"))?;
    let tmp = TempDir::new().context("Couldn't make a temporary folder")?;
    let page = tmp.0.join("page.html");
    let out = tmp.0.join("out.pdf");
    std::fs::write(&page, with_print_css(&html)).context("Couldn't write the page")?;
    let mut arg = std::ffi::OsString::from("--print-to-pdf=");
    arg.push(&out);
    let mut profile = std::ffi::OsString::from("--user-data-dir=");
    profile.push(tmp.0.join("profile"));
    let mut child = Command::new(exe)
        .args(["--headless", "--disable-gpu", "--no-first-run", "--no-default-browser-check", "--disable-extensions", "--no-pdf-header-footer", "--virtual-time-budget=2000"])
        .arg(profile)
        .arg(arg)
        .arg(file_url(&page))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(NO_WINDOW)
        .spawn()
        .context("Couldn't start Microsoft Edge")?;
    let started = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if started.elapsed() > TIMEOUT {
            let _ = child.kill();
            bail!("Printing took too long");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let bytes = std::fs::read(&out).context("Edge didn't produce a PDF")?;
    if !bytes.starts_with(b"%PDF") {
        bail!("Edge didn't produce a PDF");
    }
    Ok(bytes)
}

/// Render `html` to the PDF Electron's `printToPDF` made: A4, no margins,
/// backgrounds printed. Resolves with the file's bytes.
pub fn render_a4(html: String, cx: &mut App) -> Task<Result<Vec<u8>>> {
    cx.background_executor().spawn(async move { render(html) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_css_goes_in_the_head() {
        let out = with_print_css("<html><head><title>x</title></head><body></body></html>");
        assert!(out.contains(&format!("{PRINT_CSS}</head>")));
        assert!(with_print_css("<p>hi</p>").starts_with(PRINT_CSS));
    }
}
