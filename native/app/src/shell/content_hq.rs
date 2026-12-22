//! FeedHQ inside Billable's window (ContentHQView.tsx, SuiteBar.tsx and
//! src/main/contenthq.ts). It's a separate website, so it runs in the Mac's
//! WebKit with its own cookie store, may only move between FeedHQ and
//! its Supabase backend, and sends Google sign-in to the Mac's browser (Google
//! refuses embedded browsers); FeedHQ hands the finished sign-in back as
//! a `billable://signin` link.
//!
//! The page also talks to the agents engine (FeedHQ's Agents screen) over
//! `window.ipc.postMessage`; only messages from FeedHQ's own origin are
//! passed on (services/agents.rs).

use std::cell::RefCell;
#[cfg(target_os = "macos")]
use std::ptr::NonNull;
use std::rc::Rc;

#[cfg(target_os = "macos")]
use block2::RcBlock;
#[cfg(target_os = "macos")]
use objc2::{rc::Retained, runtime::AnyObject, Message};
#[cfg(target_os = "macos")]
use objc2_foundation::{
    NSArray, NSCopying, NSDictionary, NSHTTPCookie, NSHTTPCookieDomain, NSHTTPCookieMaximumAge, NSHTTPCookieName, NSHTTPCookiePath,
    NSHTTPCookieSecure, NSHTTPCookieValue, NSString,
};
#[cfg(target_os = "macos")]
use objc2_web_kit::WKHTTPCookieStore;

use gpui::{
    div, img, prelude::*, px, App, Context, IntoElement, ParentElement, Render, Styled, Window,
};
use wry::{dpi::{LogicalPosition, LogicalSize}, NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder};
#[cfg(target_os = "macos")]
use wry::{WebViewBuilderExtDarwin, WebViewExtMacOS};

use super::{app::{glide, navigate}, caption, route::Route, timer_control::TimerControl};
use crate::{
    art::{Art, Gallery},
    components::{Button, Mascot, Mood, Motion},
    icons::Lucide,
    store,
    style::{r, text},
    theme::{inset, rgba4, shadow, theme},
};

pub const DEFAULT_URL: &str = "https://feedhq.app";
/// FeedHQ's first address. It still shows FeedHQ to Billable windows that
/// were signed in there and sends everyone else on to feedhq.app, so a new
/// window would be sent away before it could mark itself as Billable's.
const OLD_HOST: &str = "content-hq-live.vercel.app";
/// FeedHQ's addresses. They're one site: the window may move between them.
const FEEDHQ_HOSTS: [&str; 3] = ["feedhq.app", "www.feedhq.app", OLD_HOST];
/// FeedHQ's own cookie store (Electron's `persist:contenthq` partition).
#[cfg(target_os = "macos")]
const DATA_STORE: [u8; 16] = *b"billable-chq-v1\0";
/// Google says "this browser may not be secure" to embedded views; a plain
/// Safari identity avoids that for everything else FeedHQ loads.
#[cfg(target_os = "macos")]
const SAFARI_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";
/// Windows: the view is Edge (WebView2), so a plain Edge identity.
#[cfg(not(target_os = "macos"))]
const SAFARI_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";

/// The address from Settings, or the live workspace (contentHqUrl).
pub fn home_url(cx: &App) -> String {
    let raw = store::db(cx).get_settings().ok().and_then(|s| s.get("content_hq_url").map(str::to_string)).unwrap_or_default();
    let raw = raw.trim();
    let ok = raw.starts_with("https://") || raw.starts_with("http://localhost") || raw.starts_with("http://127.0.0.1");
    if raw.is_empty() || !ok { DEFAULT_URL.to_string() } else { raw.to_string() }
}

fn host_of(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    Some(rest.split(['/', '?', '#']).next().unwrap_or(rest))
}

fn hostname(host: &str) -> &str {
    host.split(':').next().unwrap_or(host)
}

fn is_feedhq_host(host: &str) -> bool {
    FEEDHQ_HOSTS.iter().any(|h| h.eq_ignore_ascii_case(host))
}

/// The same FeedHQ: the same address, or two of FeedHQ's own.
fn same_site(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || (is_feedhq_host(a) && is_feedhq_host(b))
}

/// The origins that are FeedHQ for this home address: its own, and every
/// FeedHQ address when it's one of them.
pub fn site_origins(home: &str) -> Vec<String> {
    let Some(own) = billable_agents::util::origin_of(home) else { return Vec::new() };
    let mut origins = vec![own];
    if host_of(home).is_some_and(is_feedhq_host) {
        for h in FEEDHQ_HOSTS {
            let o = format!("https://{h}");
            if !origins.contains(&o) {
                origins.push(o);
            }
        }
    }
    origins
}

/// `url` is a FeedHQ page (not its Supabase sign-in, nor anything else).
pub fn on_site(url: &str, home: &str) -> bool {
    billable_agents::util::origin_of(url).is_some_and(|o| site_origins(home).contains(&o))
}

/// Where FeedHQ is open: the origin the window is on, if that's FeedHQ,
/// else the address from Settings. A sign-in has to finish where it began.
pub fn site_url(cx: &App) -> String {
    let home = home_url(cx);
    page_url()
        .filter(|page| on_site(page, &home))
        .and_then(|page| billable_agents::util::origin_of(&page))
        .unwrap_or(home)
}

/// FeedHQ itself and its Supabase backend (isAllowedContentUrl).
fn allowed(url: &str, home: &str) -> bool {
    let local = url.starts_with("http://localhost") || url.starts_with("http://127.0.0.1");
    if !url.starts_with("https://") && !local {
        return url == "about:blank";
    }
    let (Some(h), Some(home_h)) = (host_of(url), host_of(home)) else { return false };
    same_site(h, home_h) || hostname(h).ends_with(".supabase.co")
}

/// The cookies that tell FeedHQ it's inside Billable (it then shows its
/// switch back to Billable and hands Google sign-in back to the window).
fn shell_cookies() -> Vec<(&'static str, String)> {
    vec![("billable_shell", "1".to_string())]
}

const SHELL_COOKIE_MAX_AGE: u32 = 31_536_000;

/// Sets [`shell_cookies`] as each FeedHQ page starts.
fn shell_cookie_script(origins: &[String], cookies: &[(&str, String)]) -> String {
    let sets: Vec<String> = cookies
        .iter()
        .map(|(name, value)| {
            format!(
                "document.cookie={}+'='+encodeURIComponent({})+'; path=/; max-age={SHELL_COOKIE_MAX_AGE}; samesite=lax'+s",
                serde_json::to_string(name).unwrap_or_default(),
                serde_json::to_string(value).unwrap_or_default()
            )
        })
        .collect();
    format!(
        "try{{if({}.includes(location.origin)){{var s=location.protocol==='https:'?'; secure':'';{}}}}}catch(e){{}}",
        serde_json::to_string(origins).unwrap_or_else(|_| "[]".into()),
        sets.join(";")
    )
}

/// Google's sign-in pages, which open in the Mac's browser (isGoogleSignInHost).
fn google_sign_in(url: &str) -> bool {
    if !url.starts_with("https://") {
        return false;
    }
    let Some(h) = host_of(url).map(hostname) else { return false };
    if h == "accounts.youtube.com" {
        return true;
    }
    let mut parts = h.splitn(3, '.');
    let (a, b, rest) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    (a == "accounts" || a == "consent") && b == "google" && !rest.is_empty()
}

fn open_outside(url: &str) {
    if url.starts_with("http://") || url.starts_with("https://") {
        crate::platform::open_url(url);
    }
}

thread_local! {
    /// Links from the page, handled on the next tick with the app at hand.
    static FROM_VIEW: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// The view lives as long as the app. It's never dropped: at exit the
    /// thread's storage is torn down in no set order, and wry's teardown
    /// reaches into storage of its own that may be gone by then.
    static VIEW: RefCell<Option<std::mem::ManuallyDrop<Rc<WebView>>>> = const { RefCell::new(None) };
    /// The first page has loaded, so the view covers the placeholder for good.
    static LOADED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The first page has been asked for (after the cookies are ready).
    static STARTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Windows: the view's making, waiting for the app to be free (below).
    #[cfg(windows)]
    static PENDING: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    /// Windows: what went wrong making the view, for the placeholder.
    #[cfg(windows)]
    static BUILD_FAILED: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Windows: the view is being made (from the call to its end, as wry's
    /// own message loop can draw Billable meanwhile).
    #[cfg(windows)]
    static MAKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Windows: Billable is showing FeedHQ (the view is made later, so it
    /// needs to know whether to show when it's ready).
    #[cfg(windows)]
    static SHOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Windows: make the view outside GPUI's own work. WebView2 is made
/// asynchronously and wry waits for it by running a message loop of its
/// own; inside a render that loop runs GPUI's queued tasks while the app is
/// already borrowed, and Billable panics. A thread timer fires from GPUI's
/// main loop between messages, when nothing is borrowed.
#[cfg(windows)]
mod deferred {
    use wry::raw_window_handle::{HandleError, HasWindowHandle, RawWindowHandle, WindowHandle};
    use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::{KillTimer, SetTimer}};

    /// The window to put the view in, by its handle.
    pub struct Parent(pub RawWindowHandle);

    impl HasWindowHandle for Parent {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            // The main window outlives the view's making: it's made on the
            // next pass of the main loop.
            Ok(unsafe { WindowHandle::borrow_raw(self.0) })
        }
    }

    unsafe extern "system" fn fire(_: HWND, _: u32, id: usize, _: u32) {
        unsafe { KillTimer(std::ptr::null_mut(), id) };
        if let Some(make) = super::PENDING.with(|p| p.borrow_mut().take()) {
            make();
        }
        super::MAKING.with(|m| m.set(false));
    }

    /// Run `make` on the next pass of the main loop.
    pub fn soon(make: Box<dyn FnOnce()>) {
        super::MAKING.with(|m| m.set(true));
        super::PENDING.with(|p| *p.borrow_mut() = Some(make));
        unsafe { SetTimer(std::ptr::null_mut(), 0, 0, Some(fire)) };
    }
}

/// Take `billable://` links the page tried to open (connect links are only
/// honoured from here, never from a browser).
pub fn take_view_links() -> Vec<String> {
    FROM_VIEW.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

/// Load a URL in the view (billable://signin finishing a Google sign-in).
pub fn load(url: &str) {
    VIEW.with(|v| {
        if let Some(view) = v.borrow().as_ref() {
            let _ = view.load_url(url);
        }
    });
}

/// The view is up and has started loading FeedHQ.
pub fn view_exists() -> bool {
    VIEW.with(|v| v.borrow().is_some()) && STARTED.with(|s| s.get())
}

/// Windows: nothing to move natively (glide.rs).
#[cfg(not(target_os = "macos"))]
pub fn web_object() -> Option<glide::native::Object> {
    None
}

/// The WKWebView itself, for the move between the apps (glide.rs).
#[cfg(target_os = "macos")]
pub fn web_object() -> Option<glide::native::Object> {
    VIEW.with(|v| {
        let view = v.borrow();
        let web = view.as_ref()?.webview();
        // SAFETY: a live WKWebView, retained once more as a plain object.
        unsafe { objc2::rc::Retained::retain(objc2::rc::Retained::as_ptr(&web) as *mut objc2::runtime::AnyObject) }
    })
}

/// Hide the native view while Billable is showing.
pub fn hide() {
    #[cfg(windows)]
    SHOWN.with(|s| s.set(false));
    VIEW.with(|v| {
        if let Some(view) = v.borrow().as_ref() {
            let _ = view.set_visible(false);
        }
    });
}

/// The address the view is showing.
pub fn page_url() -> Option<String> {
    VIEW.with(|v| v.borrow().as_ref().and_then(|view| view.url().ok()))
}

pub(crate) fn script(js: &str) {
    run_script(js);
}

/// Run JavaScript in the view; false when there is no view yet.
pub(crate) fn run_script(js: &str) -> bool {
    VIEW.with(|v| match v.borrow().as_ref() {
        Some(view) => view.evaluate_script(js).is_ok(),
        None => false,
    })
}

pub struct ContentHq {
    timer: gpui::Entity<TimerControl>,
    failed: Option<String>,
}

impl ContentHq {
    pub fn new(timer: gpui::Entity<TimerControl>, _cx: &mut Context<Self>) -> Self {
        ContentHq { timer, failed: None }
    }

    /// Make the web view, or size and show it.
    pub fn ensure_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let size = window.viewport_size();
        let bounds = Rect {
            position: LogicalPosition::new(0.0, caption::SUITE_BAR as f64).into(),
            size: LogicalSize::new(f32::from(size.width) as f64, (f32::from(size.height) - caption::SUITE_BAR).max(0.0) as f64).into(),
        };
        #[cfg(windows)]
        {
            SHOWN.with(|s| s.set(true));
            if let Some(e) = BUILD_FAILED.with(|f| f.borrow_mut().take()) {
                self.failed = Some(e);
            }
            // Being made: draw again once it's there.
            if MAKING.with(|m| m.get()) {
                return;
            }
        }
        if VIEW.with(|v| v.borrow().is_some()) {
            VIEW.with(|v| {
                if let Some(view) = v.borrow().as_ref() {
                    let _ = view.set_bounds(bounds);
                    let _ = view.set_visible(true);
                }
            });
            return;
        }
        let home = home_url(cx);
        let nav_home = home.clone();
        let origins = site_origins(&home);
        let ipc_origins = origins.clone();
        // Also which Mac this is, and whether it has its FeedHQ connection,
        // so signing in on a new Mac connects it.
        let mut cookies = shell_cookies();
        cookies.push(("billable_device", crate::services::datasync::device_id()));
        let cookie = format!(
            "{};{}",
            shell_cookie_script(&origins, &cookies),
            crate::services::datasync::linked_script(&origins, crate::services::datasync::linked(), true)
        );
        #[cfg(target_os = "macos")]
        let builder = WebViewBuilder::new().with_data_store_identifier(DATA_STORE);
        // Windows: FeedHQ's own WebView2 profile folder in Billable's data.
        #[cfg(not(target_os = "macos"))]
        let builder = {
            let dir = billable_core::profiles::user_data_dir().join("FeedHQ WebView");
            // Lives as long as the view, which lives as long as the app.
            let context: &'static mut wry::WebContext = Box::leak(Box::new(wry::WebContext::new(Some(dir))));
            WebViewBuilder::new_with_web_context(context)
        };
        let builder = builder
            .with_bounds(bounds)
            .with_user_agent(SAFARI_UA)
            .with_initialization_script(cookie)
            .with_on_page_load_handler(|event, _| match event {
                PageLoadEvent::Started => crate::services::agents::page_loading(),
                PageLoadEvent::Finished => LOADED.with(|l| l.set(true)),
            })
            .with_ipc_handler(move |request| {
                // The frame that sent it must be FeedHQ itself: never its
                // Supabase pages, an iframe from elsewhere, or about:blank.
                let from = billable_agents::util::origin_of(&request.uri().to_string());
                if from.is_some_and(|f| ipc_origins.contains(&f)) {
                    crate::services::agents::from_page(request.into_body());
                }
            })
            .with_navigation_handler(move |url| {
                if url.starts_with("billable:") {
                    FROM_VIEW.with(|l| l.borrow_mut().push(url));
                    return false;
                }
                if allowed(&url, &nav_home) {
                    return true;
                }
                // Google sign-in and anything else open in the Mac's browser.
                open_outside(&url);
                false
            })
            .with_new_window_req_handler(|url, _| {
                if url.starts_with("billable:") {
                    FROM_VIEW.with(|l| l.borrow_mut().push(url));
                } else if google_sign_in(&url) || !url.is_empty() {
                    open_outside(&url);
                }
                NewWindowResponse::Deny
            });
        #[cfg(windows)]
        {
            use wry::raw_window_handle::HasWindowHandle;
            let parent = match window.window_handle() {
                Ok(h) => deferred::Parent(h.as_raw()),
                Err(e) => {
                    self.failed = Some(e.to_string());
                    return;
                }
            };
            if self.failed.is_some() {
                // Tried and failed: once is enough until Billable restarts.
                return;
            }
            deferred::soon(Box::new(move || match builder.build_as_child(&parent) {
                Ok(view) => {
                    if !SHOWN.with(|s| s.get()) {
                        let _ = view.set_visible(false);
                    }
                    VIEW.with(|v| *v.borrow_mut() = Some(std::mem::ManuallyDrop::new(Rc::new(view))));
                    // The start script marks the window as Billable's.
                    open_first_page(&home);
                }
                Err(e) => BUILD_FAILED.with(|f| *f.borrow_mut() = Some(e.to_string())),
            }));
            // Draw again once the view is made, to size it and show it.
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(std::time::Duration::from_millis(100)).await;
                    if !MAKING.with(|m| m.get()) {
                        let _ = this.update(cx, |_, cx| cx.notify());
                        break;
                    }
                }
            })
            .detach();
        }
        #[cfg(not(windows))]
        match builder.build_as_child(&*window) {
            Ok(view) => {
                #[cfg(target_os = "macos")]
                let store = unsafe { view.webview().configuration().websiteDataStore().httpCookieStore() };
                VIEW.with(|v| *v.borrow_mut() = Some(std::mem::ManuallyDrop::new(Rc::new(view))));
                self.failed = None;
                // The first page waits for the cookies; if the store never
                // answers, it opens anyway.
                #[cfg(target_os = "macos")]
                prepare_cookies(&store, home.clone());
                // Windows: the start script marks the window as Billable's.
                #[cfg(not(target_os = "macos"))]
                open_first_page(&home);
                cx.spawn(async move |_, cx| {
                    cx.background_executor().timer(std::time::Duration::from_secs(4)).await;
                    cx.update(|_| open_first_page(&home));
                })
                .detach();
            }
            Err(e) => self.failed = Some(e.to_string()),
        }
    }
}

/// Load FeedHQ for the first time (once).
fn open_first_page(home: &str) {
    if STARTED.with(|s| s.replace(true)) {
        return;
    }
    load(home);
}

/// A copy of `cookie` for another host, or a new cookie from scratch.
#[cfg(target_os = "macos")]
fn cookie_for(host: &str, from: Option<&NSHTTPCookie>, name: &str, value: &str) -> Option<Retained<NSHTTPCookie>> {
    let string = |s: &str| -> Retained<AnyObject> { Retained::into_super(Retained::into_super(NSString::from_str(s))) };
    let (keys, mut values): (Vec<Retained<NSString>>, Vec<Retained<AnyObject>>) = match from.and_then(|c| c.properties()) {
        Some(props) => props.to_vecs(),
        None => unsafe {
            let max_age = SHELL_COOKIE_MAX_AGE.to_string();
            let pairs: [(&NSString, &str); 6] = [
                (NSHTTPCookieName, name),
                (NSHTTPCookieValue, value),
                (NSHTTPCookieDomain, host),
                (NSHTTPCookiePath, "/"),
                (NSHTTPCookieMaximumAge, &max_age),
                (NSHTTPCookieSecure, "TRUE"),
            ];
            (pairs.iter().map(|(k, _)| (*k).copy()).collect(), pairs.iter().map(|(_, v)| string(v)).collect())
        },
    };
    let domain_key = unsafe { NSHTTPCookieDomain };
    let mut has_domain = false;
    for (k, v) in keys.iter().zip(values.iter_mut()) {
        if **k == *domain_key {
            // ".host" (a cookie for its subdomains too) stays that way.
            let old = v.downcast_ref::<NSString>().map(|s| s.to_string()).unwrap_or_default();
            *v = string(&if old.starts_with('.') { format!(".{host}") } else { host.to_string() });
            has_domain = true;
        }
    }
    let mut keys = keys;
    if !has_domain {
        keys.push(domain_key.copy());
        values.push(string(host));
    }
    let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
    let props = NSDictionary::from_retained_objects(&key_refs, &values);
    unsafe { NSHTTPCookie::cookieWithProperties(&props) }
}

/// Before the first page: mark the window as Billable's on FeedHQ's
/// address, so even the first request carries it, and carry a sign-in made
/// on FeedHQ's old address over to feedhq.app, so moving the window
/// there signs nobody out. Then open FeedHQ.
#[cfg(target_os = "macos")]
fn prepare_cookies(store: &WKHTTPCookieStore, home: String) {
    let Some(host) = host_of(&home).map(|h| hostname(h).to_ascii_lowercase()) else {
        open_first_page(&home);
        return;
    };
    let secure = home.starts_with("https://");
    let store_ref = store.retain();
    let block = RcBlock::new(move |all: NonNull<NSArray<NSHTTPCookie>>| {
        let all = unsafe { all.as_ref() }.to_vec();
        let plain = |c: &NSHTTPCookie| c.domain().to_string().trim_start_matches('.').to_ascii_lowercase();
        let mut add: Vec<Retained<NSHTTPCookie>> = Vec::new();
        let mut drop: Vec<Retained<NSHTTPCookie>> = Vec::new();
        if host != OLD_HOST && is_feedhq_host(&host) {
            let here: Vec<String> = all.iter().filter(|c| plain(c) == host).map(|c| format!("{}\n{}", c.name(), c.path())).collect();
            for c in all.iter().filter(|c| plain(c) == OLD_HOST) {
                if !here.contains(&format!("{}\n{}", c.name(), c.path())) {
                    add.extend(cookie_for(&host, Some(c), "", ""));
                }
                drop.push(c.clone());
            }
        }
        if secure {
            for (name, value) in shell_cookies() {
                add.extend(cookie_for(&host, None, name, &value));
            }
        }
        // The old address's copy goes once it's carried over, so signing
        // out later can't bring it back.
        for c in &drop {
            unsafe { store_ref.deleteCookie_completionHandler(c, None) };
        }
        if add.is_empty() {
            open_first_page(&home);
            return;
        }
        let left = Rc::new(std::cell::Cell::new(add.len()));
        for c in &add {
            let (left, home) = (left.clone(), home.clone());
            let done = RcBlock::new(move || {
                left.set(left.get() - 1);
                if left.get() == 0 {
                    open_first_page(&home);
                }
            });
            unsafe { store_ref.setCookie_completionHandler(c, Some(&done)) };
        }
    });
    unsafe { store.getAllCookies(&block) };
}

/// The app switch with FeedHQ showing (SuiteSwitch value="content").
fn suite_switch(cx: &mut App) -> impl IntoElement {
    let t = theme(cx);
    let content_mark = cx.global_mut::<Gallery>().get(Art::ContentMark, 18.0);
    let billable_icon = glide::icon(glide::SuiteApp::Billable, 18.0, cx);
    let thumb = if t.dark {
        vec![inset(0.0, 0.5, 0.0, 0.0, rgba4(255, 255, 255, 0.1)), shadow(0.0, 1.0, 3.0, 0.0, rgba4(0, 0, 0, 0.45))]
    } else {
        vec![shadow(0.0, 1.0, 2.0, 0.0, rgba4(20, 20, 40, 0.14)), shadow(0.0, 3.0, 10.0, -4.0, rgba4(20, 20, 40, 0.2))]
    };
    caption::controls(div())
        .flex()
        .items_center()
        .p(px(3.))
        .rounded_full()
        .bg(t.fg.opacity(0.055))
        .shadow(vec![inset(0.0, 0.0, 0.0, 0.5, gpui::Rgba { a: 0.08, ..t.fg.to_rgb() })])
        .child(
            div()
                .id("suite-billable")
                .flex()
                .items_center()
                .h(px(26.))
                .px(px(7.))
                .opacity(if t.dark { 0.7 } else { 0.5 })
                .hover(|s| s.opacity(1.0))
                .cursor_pointer()
                .on_click(|_, w, cx| super::app::navigate_back(w, cx))
                .child(billable_icon),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(r(1.5))
                .h(px(26.))
                .pl(px(4.))
                .pr(px(10.))
                .rounded_full()
                .bg(if t.dark { t.panel2 } else { t.panel })
                .shadow(thumb)
                .child(img(content_mark).size(px(18.)).flex_none())
                .child(text("FeedHQ", 12.0, 600, t.fg).line_height(px(16.))),
        )
}

impl Render for ContentHq {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_view(window, cx);
        let t = theme(cx);
        let bar = caption::drags(div().id("suite-bar"))
            .h(px(caption::SUITE_BAR))
            .flex_none()
            .flex()
            .items_center()
            .gap(r(1.))
            .pl(px(caption::LEAD))
            .pr(caption::trail(r(3.), window))
            .border_b_1()
            .border_color(t.line)
            .bg(t.sidebar)
            .child(suite_switch(cx))
            .child(
                caption::controls(div())
                    .flex()
                    .items_center()
                    .gap(r(0.5))
                    .ml(r(3.))
                    .child(Button::icon_button("chq-back", Lucide::ArrowLeft).small().tooltip("Back").on_click(|_, _, _| script("history.back()")))
                    .child(Button::icon_button("chq-forward", Lucide::ArrowRight).small().tooltip("Forward").on_click(|_, _, _| script("history.forward()")))
                    .child(Button::icon_button("chq-reload", Lucide::RotateCw).small().tooltip("Reload").on_click(|_, _, _| script("location.reload()")))
                    .child(Button::icon_button("chq-open", Lucide::ExternalLink).small().tooltip("Open in browser").on_click(|_, _, _| {
                        VIEW.with(|v| {
                            if let Some(url) = v.borrow().as_ref().and_then(|view| view.url().ok()) {
                                open_outside(&url);
                            }
                        })
                    })),
            )
            .child(div().flex_1())
            .child(caption::timer(self.timer.clone()));
        // Under the native view: what shows while it loads, or why it can't.
        // While the apps glide, the ground shows around the moving page
        // instead; once a page has loaded the view covers this for good, so
        // the mascot (always moving) isn't kept drawing out of sight.
        let body = div().relative().flex_1().flex().flex_col().items_center().justify_center().text_center().px(r(6.));
        let body = match &self.failed {
            None if glide::running() => body,
            None if LOADED.with(|l| l.get()) => body.bg(t.bg),
            None => body
                .bg(t.bg)
                .child(Mascot::new("chq-wave", Mood::Wave, 92.0).motion(Motion::Bob))
                .child(text("Opening FeedHQ…", 16.0, 600, t.fg).mt(r(3.))),
            Some(err) => body
                .bg(t.bg)
                .child(Mascot::new("chq-worried", Mood::Worried, 92.0))
                .child(text("Couldn't reach FeedHQ", 17.0, 700, t.fg).mt(r(3.)))
                .child(text(format!("{err} Check your internet connection or the address in Settings."), 13.0, 500, t.fg3).max_w(px(360.)).mt(r(1.)))
                .child(
                    div()
                        .flex()
                        .gap(r(2.))
                        .mt(r(4.))
                        .child(Button::secondary("chq-settings", "Open Settings").on_click(|_, w, cx| navigate(Route::Settings, w, cx))),
                ),
        };
        div().size_full().flex().flex_col().child(bar).child(body)
    }
}

/// Handle `billable://` links the page tried to open: connect (phone sync,
/// only from FeedHQ's own origin), oauth (FeedHQ's sign-in for the
/// agents), switch, signin.
pub fn handle_view_links(cx: &mut App) {
    for url in take_view_links() {
        let Some(rest) = url.strip_prefix("billable://") else { continue };
        let (kind, query) = rest.split_once('?').unwrap_or((rest, ""));
        let param = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(&format!("{k}="))).map(|v| v.to_string());
        match kind.trim_end_matches('/') {
            "connect" => {
                let page = page_url().unwrap_or_default();
                if on_site(&page, &home_url(cx)) {
                    if let Some(token) = param("token") {
                        crate::platform::phone_connect_from_view(token, cx);
                    }
                }
            }
            "oauth" => {
                crate::services::agents::handle_oauth_link(&url, cx);
            }
            _ => crate::platform::queue_link(url),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules() {
        let home = "https://content-hq-live.vercel.app";
        assert!(allowed("https://content-hq-live.vercel.app/home", home));
        assert!(allowed("https://abc.supabase.co/auth/v1", home));
        assert!(!allowed("https://evil.example/", home));
        assert!(!allowed("http://content-hq-live.vercel.app/", home));
        assert!(google_sign_in("https://accounts.google.com/o/oauth2"));
        assert!(google_sign_in("https://accounts.google.ca/x"));
        assert!(!google_sign_in("https://google.com/"));
    }

    #[test]
    fn feedhq_addresses_are_one_site() {
        // A new window opens feedhq.app; one set up before keeps the old
        // address, which may send it on to feedhq.app.
        for home in [DEFAULT_URL, "https://content-hq-live.vercel.app", "https://feedhq.app/"] {
            assert!(allowed("https://feedhq.app/login", home), "{home}");
            assert!(allowed("https://www.feedhq.app/", home), "{home}");
            assert!(allowed("https://content-hq-live.vercel.app/home", home), "{home}");
            assert!(!allowed("https://feedhq.app.evil.example/", home), "{home}");
            assert!(!allowed("https://evil-feedhq.app/", home), "{home}");
            assert!(!allowed("http://feedhq.app/", home), "{home}");
            assert!(on_site("https://FeedHQ.app/agents", home));
            assert!(on_site("https://content-hq-live.vercel.app/agents", home));
            assert!(!on_site("https://abc.supabase.co/auth/v1/authorize", home));
            assert!(!on_site("https://accounts.google.com/", home));
        }
        assert_eq!(site_origins(DEFAULT_URL), ["https://feedhq.app", "https://www.feedhq.app", "https://content-hq-live.vercel.app"]);
        // Somewhere else (a local FeedHQ) is only itself.
        assert_eq!(site_origins("http://localhost:3000/"), ["http://localhost:3000"]);
        assert!(!allowed("https://feedhq.app/", "http://localhost:3000"));
        assert!(allowed("http://localhost:3000/login", "http://localhost:3000"));
    }

    #[test]
    fn shell_cookie_on_every_feedhq_origin() {
        let js = shell_cookie_script(&site_origins(DEFAULT_URL), &shell_cookies());
        assert!(js.contains(r#"["https://feedhq.app","https://www.feedhq.app","https://content-hq-live.vercel.app"].includes(location.origin)"#), "{js}");
        assert!(js.contains(r#"document.cookie="billable_shell"+'='+encodeURIComponent("1")+'; path=/; max-age=31536000; samesite=lax'+s"#), "{js}");
        assert!(js.starts_with("try{") && js.ends_with("}catch(e){}"), "{js}");
    }
}
