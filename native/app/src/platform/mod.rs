//! Platform glue: the main window, the menu bar (or taskbar tray) item, the
//! app menu, the global shortcut, `billable://` links and the About panel.

pub mod menus;
#[cfg(target_os = "macos")]
#[path = "pdf_mac.rs"]
pub mod pdf;
#[cfg(not(target_os = "macos"))]
#[path = "pdf_windows.rs"]
pub mod pdf;
pub mod secrets;
pub mod tray;
#[cfg(windows)]
pub mod windows;

use std::{cell::RefCell, time::Duration};

use global_hotkey::{
    hotkey::{Code, HotKey, Modifiers},
    GlobalHotKeyEvent, GlobalHotKeyManager,
};
use gpui::{App, AnyWindowHandle, Window};

use crate::{store, timer};

/// What Billable calls the computer it's on, in words the person reads
/// ("this Mac", "this PC"): data sync and the phone treat both the same.
#[cfg(target_os = "macos")]
pub const COMPUTER: &str = "Mac";
#[cfg(not(target_os = "macos"))]
pub const COMPUTER: &str = "PC";

thread_local! {
    static PENDING_SIGNIN: RefCell<Option<String>> = const { RefCell::new(None) };
    static PENDING_CONNECT: RefCell<Option<String>> = const { RefCell::new(None) };
    static LINKS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static MAIN: RefCell<Option<AnyWindowHandle>> = const { RefCell::new(None) };
    static HOTKEYS: RefCell<Option<GlobalHotKeyManager>> = const { RefCell::new(None) };
}

pub fn set_main_window(handle: AnyWindowHandle) {
    MAIN.with(|m| *m.borrow_mut() = Some(handle));
}

/// Run `f` in the main window, if it's open.
pub fn with_main_window(cx: &mut App, f: impl FnOnce(&mut Window, &mut App)) {
    let Some(handle) = MAIN.with(|m| *m.borrow()) else { return };
    let mut f = Some(f);
    let _ = handle.update(cx, |_, window, cx| {
        if let Some(f) = f.take() {
            f(window, cx)
        }
    });
}

/// Bring the window forward, opening it again if it was closed (the app
/// keeps running in the menu bar, like Electron's).
pub fn show_main_window(cx: &mut App) {
    let alive = MAIN.with(|m| *m.borrow()).is_some_and(|h| cx.windows().contains(&h));
    if alive {
        with_main_window(cx, |w, _| w.activate_window());
    } else {
        crate::open_main_window(cx);
    }
    cx.activate(true);
}

/// `billable://` links from macOS arrive before GPUI can act on them; they
/// wait here until the next tick.
pub fn queue_link(url: String) {
    LINKS.with(|l| l.borrow_mut().push(url));
}

/// contenthq.ts: `billable://switch?to=billable|content` opens that side of
/// the window. (`billable://connect` is only accepted from Billable's own
/// FeedHQ view, so it is handled there, not here.)
fn handle_links(cx: &mut App) {
    let links: Vec<String> = LINKS.with(|l| std::mem::take(&mut *l.borrow_mut()));
    for url in links {
        let Some(rest) = url.strip_prefix("billable://") else { continue };
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        if path.trim_end_matches('/') == "signin" {
            // billable://signin?code=…&next=… from the Mac's browser: Google is
            // done, so finish signing in inside the window (finishSignIn).
            let param = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(&format!("{k}="))).map(|v| v.to_string());
            let code = param("code").unwrap_or_default();
            let next = param("next").filter(|n| n.starts_with('/') && !n.starts_with("//")).unwrap_or_else(|| "/home".into());
            show_main_window(cx);
            with_main_window(cx, |w, cx| crate::shell::navigate_path("/content", w, cx));
            if code.len() >= 8 && code.len() <= 128 && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                // Where the window is, which holds the sign-in's verifier.
                let site = crate::shell::content_hq::site_url(cx);
                let callback = format!("{}/auth/callback?code={code}&next={next}", site.trim_end_matches('/'));
                PENDING_SIGNIN.with(|p| *p.borrow_mut() = Some(callback));
            }
            continue;
        }
        if path.trim_end_matches('/') == "finish" {
            // billable://finish?to=/api/…/callback?… from the Mac's browser:
            // TikTok, Instagram, Google and the rest are done with an account
            // connection started in the window, so finish it there, where its
            // state cookie and FeedHQ sign-in are (connect-handoff.ts).
            show_main_window(cx);
            with_main_window(cx, |w, cx| crate::shell::navigate_path("/content", w, cx));
            let to = query.split('&').find_map(|kv| kv.strip_prefix("to=")).map(billable_agents::util::url_decode);
            if let Some(to) = to.filter(|t| connect_callback(t)) {
                let site = crate::shell::content_hq::site_url(cx);
                PENDING_SIGNIN.with(|p| *p.borrow_mut() = Some(format!("{}{to}", site.trim_end_matches('/'))));
            }
            continue;
        }
        if path.trim_end_matches('/') == "oauth" {
            // FeedHQ's sign-in for the agents, finished in the Mac's browser.
            // The engine only takes one it started (state and PKCE).
            crate::services::agents::handle_oauth_link(&url, cx);
            continue;
        }
        if path.trim_end_matches('/') == "switch" {
            let to = query.split('&').find_map(|kv| kv.strip_prefix("to=")).unwrap_or("billable");
            show_main_window(cx);
            let target = if to == "content" { "/content" } else { "/" };
            with_main_window(cx, move |w, cx| crate::shell::navigate_path(target, w, cx));
        }
    }
}

/// A connection callback on FeedHQ: `/api/<name>[/<name>]/callback?…`, names
/// in lowercase letters and dashes, and a query with nothing that could
/// leave the path (no spaces, quotes, `#` or `\`).
fn connect_callback(to: &str) -> bool {
    let (path, query) = to.split_once('?').unwrap_or((to, ""));
    let Some(middle) = path.strip_prefix("/api/").and_then(|p| p.strip_suffix("/callback")) else { return false };
    let names: Vec<&str> = middle.split('/').collect();
    let name_ok = |n: &&str| !n.is_empty() && n.chars().all(|c| c.is_ascii_lowercase() || c == '-');
    (1..=2).contains(&names.len())
        && names.iter().all(name_ok)
        && to.len() <= 4096
        && query.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '#' | '\\' | '"' | '\'' | '<' | '>'))
}

/// A `billable://connect?token=` link from FeedHQ's own page in the
/// window: hand the token to phone sync to confirm.
pub fn phone_connect_from_view(token: String, _cx: &mut App) {
    PENDING_CONNECT.with(|p| *p.borrow_mut() = Some(token));
}

/// The connect token waiting for phone sync, if any.
pub fn take_phone_connect() -> Option<String> {
    PENDING_CONNECT.with(|p| p.borrow_mut().take())
}

/// Options for a file only this account may read: `0600` on the Mac; on
/// Windows the user's own profile folder already keeps others out.
pub fn private_file() -> std::fs::OpenOptions {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    o
}

/// Open a web address in the default browser.
pub fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(windows)]
    windows::shell_open(url);
}

/// Windows: Billable's own About box (version and copyright).
#[cfg(not(target_os = "macos"))]
pub fn about_panel(cx: &mut App) {
    show_main_window(cx);
    let version = env!("CARGO_PKG_VERSION");
    with_main_window(cx, |w, cx| {
        let _ = w.prompt(gpui::PromptLevel::Info, "Billable", Some(&format!("Version {version}\nTrack time. Invoice clients. Estimate your tax set-aside.")), &["OK"], cx);
    });
}

/// The standard About panel (Electron's `role: 'about'`).
#[cfg(target_os = "macos")]
pub fn about_panel(_cx: &mut App) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    if let Some(mtm) = MainThreadMarker::new() {
        let app = NSApplication::sharedApplication(mtm);
        unsafe { app.orderFrontStandardAboutPanel(None) };
    }
}

/// "Check for Updates…" in the app menu.
pub fn updater_check_from_menu(cx: &mut App) {
    show_main_window(cx);
    crate::services::updater::check_from_menu(cx);
}

/// ⌘⇧Space anywhere (Ctrl+Shift+Space on Windows, where Windows+Shift+Space
/// belongs to the system): stop a running timer, else bring Billable forward.
fn register_hotkey() {
    match GlobalHotKeyManager::new() {
        Ok(manager) => {
            let modifier = if cfg!(target_os = "macos") { Modifiers::SUPER } else { Modifiers::CONTROL };
            let key = HotKey::new(Some(modifier | Modifiers::SHIFT), Code::Space);
            if let Err(e) = manager.register(key) {
                eprintln!("Couldn't register the timer shortcut: {e}");
            }
            HOTKEYS.with(|h| *h.borrow_mut() = Some(manager));
        }
        Err(e) => eprintln!("Global shortcuts unavailable: {e}"),
    }
}

/// Set up the menus, menu bar item and shortcut, then poll their events
/// (they arrive on channels) and keep the tray's clock ticking.
pub fn init(cx: &mut App) {
    menus::init(cx);
    tray::init(cx);
    register_hotkey();
    cx.spawn(async move |cx| {
        let mut last_rev = 0u64;
        let mut ticks = 0u32;
        loop {
            cx.background_executor().timer(Duration::from_millis(100)).await;
            ticks += 1;
            cx.update(|cx| {
                    tray::handle_events(cx);
                    crate::shell::content_hq::handle_view_links(cx);
                    handle_links(cx);
                    if crate::shell::content_hq::view_exists() {
                        if let Some(url) = PENDING_SIGNIN.with(|p| p.borrow_mut().take()) {
                            crate::shell::content_hq::load(&url);
                        }
                    }
                    while let Ok(e) = GlobalHotKeyEvent::receiver().try_recv() {
                        if e.state == global_hotkey::HotKeyState::Pressed {
                            if store::store(cx).timer.active.is_some() {
                                timer::stop(cx);
                            } else {
                                show_main_window(cx);
                            }
                        }
                    }
                    let rev = store::rev(cx);
                    let running = store::store(cx).timer.active.is_some();
                    if rev != last_rev {
                        last_rev = rev;
                        menus::refresh(cx);
                        tray::refresh(cx);
                    } else if running && ticks % 10 == 0 {
                        tray::refresh(cx);
                    }
            });
        }
    })
    .detach();
}

#[cfg(test)]
mod finish_tests {
    use super::connect_callback;

    #[test]
    fn only_connection_callbacks_finish_in_the_window() {
        assert!(connect_callback("/api/social/tiktok/callback?code=abc&state=x.y"));
        assert!(connect_callback("/api/youtube/callback?code=4%2F0A&state=x.y&scope=a%20b"));
        assert!(connect_callback("/api/google-calendar/callback?code=a&state=b"));
        assert!(!connect_callback("/api/social/tiktok/connect?x=1"));
        assert!(!connect_callback("//evil.example/api/x/callback"));
        assert!(!connect_callback("/api/../settings/callback"));
        assert!(!connect_callback("/api/a/b/c/callback"));
        assert!(!connect_callback("/api/x/callback?a=b c"));
        assert!(!connect_callback("/api/x/callback?a=b#frag"));
        assert!(!connect_callback("/settings"));
        assert!(!connect_callback("https://evil.example/api/x/callback"));
    }
}
