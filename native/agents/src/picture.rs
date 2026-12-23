//! Pictures of a chat's page with its password boxes painted over.
//!
//! `send_browser_picture` on the `billable` server, for chats with Chrome
//! on: a picture of Chrome's window (never the desktop or another app) sent
//! to the FeedHQ address an errand was given. Before it leaves, Billable
//! asks macOS accessibility where Chrome's password boxes are, before and
//! after the capture in case the page moved, and paints over them. A plain
//! text box holding a login Billable just filled ("show password") counts.
//! When it can't be sure it found them all, it sends nothing.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{
    computer::{self, Region},
    takeover, vault,
};

pub const TOOL: &str = "send_browser_picture";
/// Painted this many points past each box, for borders and rounding.
const PAD: f64 = 4.0;
/// How long looking for the boxes may take, for each of the two looks.
const LOOK: Duration = Duration::from_secs(6);

pub fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": "Send the person a picture of the page you're working on in Chrome. Billable takes it, paints over any password box, and sends it. Use the url and token you were given for pictures (an errand's get_errand gives them as \"picture\"). The page must be showing what the caption says.",
        "inputSchema": {"type": "object", "properties": {
            "url": {"type": "string", "description": "Where pictures go, as given."},
            "token": {"type": "string", "description": "The picture token, as given. It stops working after a few hours: get a fresh one."},
            "site": {"type": "string", "description": "The site the page is on, e.g. corsair.com. Billable brings that tab to the front."},
            "caption": {"type": "string", "description": "What it shows, in plain words, under 120 characters."}
        }, "required": ["url", "token", "site", "caption"]}
    })
}

/// Only an errand's own picture address on the FeedHQ this Mac is connected to.
pub fn address_ok(origin: &str, url: &str) -> bool {
    let Some(rest) = url.strip_prefix(origin).and_then(|r| r.strip_prefix("/api/bots/errands/")) else {
        return false;
    };
    rest.strip_suffix("/shot").is_some_and(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
}

fn token_ok(token: &str) -> bool {
    token.starts_with("es_") && (20..=130).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `jpeg` shows `r`: paint `boxes` (display points) solid.
pub fn paint(jpeg: &[u8], r: Region, boxes: &[Region], quality: u8) -> Result<Vec<u8>, String> {
    if boxes.is_empty() {
        return Ok(jpeg.to_vec());
    }
    let options = zune_jpeg::zune_core::options::DecoderOptions::default().jpeg_set_out_colorspace(zune_jpeg::zune_core::colorspace::ColorSpace::RGB);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(zune_jpeg::zune_core::bytestream::ZCursor::new(jpeg), options);
    let mut rgb = decoder.decode().map_err(|e| format!("Couldn't read the picture: {e}"))?;
    let (w, h) = decoder.dimensions().ok_or("The picture was empty.")?;
    if w == 0 || h == 0 || rgb.len() != w * h * 3 || r.w <= 0.0 || r.h <= 0.0 {
        return Err("The picture was empty.".into());
    }
    let (kx, ky) = (w as f64 / r.w, h as f64 / r.h);
    for b in boxes {
        let edge = |v: f64, k: f64, max: usize| (v * k).clamp(0.0, max as f64) as usize;
        let (x0, x1) = (edge(b.x - r.x - PAD, kx, w), edge(b.x + b.w - r.x + PAD + 1.0 / kx, kx, w));
        let (y0, y1) = (edge(b.y - r.y - PAD, ky, h), edge(b.y + b.h - r.y + PAD + 1.0 / ky, ky, h));
        if x1 <= x0 {
            continue;
        }
        for y in y0..y1 {
            rgb[(y * w + x0) * 3..(y * w + x1) * 3].fill(0x2A);
        }
    }
    let mut out = Vec::with_capacity(jpeg.len());
    jpeg_encoder::Encoder::new(&mut out, quality).encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())?;
    Ok(out)
}

/// Where the password boxes in Chrome's front window are, in display
/// points. An error when they can't all be found.
pub fn password_boxes(limit: Duration) -> Result<Vec<Region>, String> {
    mac::password_boxes(Instant::now() + limit)
}

/// The page in front, checked: a web page, on `site`.
fn page_on(site: &str) -> Result<(), String> {
    let url = computer::chrome_url();
    takeover::page_ok(computer::chrome_window().is_some(), computer::front_app().as_deref(), url.as_deref())?;
    let host = url.as_deref().and_then(vault::normalize_site).unwrap_or_default();
    if !vault::site_matches(&host, &[site.to_string()]) {
        return Err(format!("Chrome is showing {}, not {site}. Bring the right page up and try again.", if host.is_empty() { "another page" } else { &host }));
    }
    Ok(())
}

/// Chrome's window showing `site`, with its password boxes painted over.
fn take(site: &str) -> Result<Vec<u8>, String> {
    page_on(site)?;
    let jpeg = painted()?;
    // Still the same page, so it's the one that was asked for.
    page_on(site)?;
    Ok(jpeg)
}

/// Chrome's front window as it is, with its password boxes painted over.
pub fn painted() -> Result<Vec<u8>, String> {
    let r = computer::chrome_window().ok_or("Chrome isn't open on the Mac.")?;
    let mut boxes = password_boxes(LOOK)?;
    let jpeg = match crate::shot::capture(r, takeover::LONG_SIDE, 85) {
        Some(shot) => shot?,
        None => computer::capture_region(r, takeover::LONG_SIDE, 85)?,
    };
    boxes.extend(password_boxes(LOOK)?);
    // Still in the same place, so the boxes line up.
    if computer::chrome_window() != Some(r) {
        return Err("Chrome's window moved while the picture was taken. Try again.".into());
    }
    paint(&jpeg, r, &boxes, 80)
}

/// `send_browser_picture`, start to end.
pub fn send(args: &Value) -> Result<String, String> {
    let text = |k: &str| args.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("");
    let (origin, _) = takeover::credentials().ok_or("Billable isn't connected to FeedHQ, so the picture can't be sent. Carry on without it.")?;
    if !address_ok(&origin, text("url")) || !token_ok(text("token")) {
        return Err("That isn't an address pictures can go to. Use the url and token exactly as you were given them.".into());
    }
    let site = vault::normalize_site(text("site")).ok_or("Name the site the page is on, like corsair.com.")?;
    let caption: String = crate::util::one_line(text("caption"), 120);
    let mut awake = computer::hold_display_awake();
    computer::show_chrome_tab(Some(&site));
    let jpeg = take(&site);
    if let Some(c) = awake.as_mut() {
        let _ = c.kill();
        let _ = c.wait();
    }
    upload(text("url"), text("token"), &caption, &jpeg?)
}

fn upload(url: &str, token: &str, caption: &str, jpeg: &[u8]) -> Result<String, String> {
    let mut res = takeover::http()
        .post(format!("{url}?caption={}", crate::util::url_encode(caption)))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "image/jpeg")
        .send(jpeg)
        .map_err(|_| "Couldn't reach FeedHQ. Try the picture once more, then carry on without it.".to_string())?;
    let status = res.status().as_u16();
    if status == 200 {
        return Ok("Sent.".into());
    }
    let body: Value = res.body_mut().read_to_string().ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let why = body.get("error").and_then(Value::as_str).map(|e| crate::util::cut(e, 200)).unwrap_or_else(|| format!("FeedHQ answered {status}."));
    Err(if status == 401 { "That token has stopped working. Get a fresh one and try again.".into() } else { why })
}

#[cfg(not(target_os = "macos"))]
mod mac {
    use super::*;
    pub fn password_boxes(_: Instant) -> Result<Vec<Region>, String> {
        Err("Pictures of the browser need a Mac.".into())
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::{
        ffi::{c_char, c_void, CString},
        sync::atomic::{AtomicI32, Ordering},
    };

    use super::*;

    type Ref = *const c_void;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateApplication(pid: i32) -> Ref;
        fn AXUIElementCopyAttributeValue(element: Ref, attribute: Ref, value: *mut Ref) -> i32;
        fn AXUIElementSetAttributeValue(element: Ref, attribute: Ref, value: Ref) -> i32;
        fn AXUIElementSetMessagingTimeout(element: Ref, seconds: f32) -> i32;
        fn AXValueGetValue(value: Ref, kind: u32, out: *mut c_void) -> u8;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: Ref;
        fn CFRelease(r: Ref);
        fn CFRetain(r: Ref) -> Ref;
        fn CFGetTypeID(r: Ref) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFArrayGetTypeID() -> usize;
        fn CFStringCreateWithCString(alloc: Ref, s: *const c_char, encoding: u32) -> Ref;
        fn CFStringGetLength(s: Ref) -> isize;
        fn CFStringGetCString(s: Ref, buf: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFArrayGetCount(array: Ref) -> isize;
        fn CFArrayGetValueAtIndex(array: Ref, index: isize) -> Ref;
    }
    const UTF8: u32 = 0x0800_0100;
    const POINT: u32 = 1;
    const SIZE: u32 = 2;
    /// kAXErrorCannotComplete: Chrome didn't answer in time.
    const NO_ANSWER: i32 = -25204;
    const MAX_ELEMENTS: usize = 60_000;
    /// Nothing under these is a box you type in.
    const LEAVES: &[&str] = &["AXStaticText", "AXImage", "AXMenuBar", "AXMenu", "AXSlider", "AXProgressIndicator", "AXCheckBox", "AXRadioButton"];

    /// The Chrome Billable last asked for its web pages' accessibility tree.
    static ASKED: AtomicI32 = AtomicI32::new(0);

    struct Cf(Ref);
    impl Drop for Cf {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) }
            }
        }
    }

    fn cfstr(s: &str) -> Cf {
        let c = CString::new(s).unwrap_or_default();
        Cf(unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) })
    }

    /// The attribute names the walk asks for, made once.
    struct Names {
        role: Cf,
        subrole: Cf,
        children: Cf,
        position: Cf,
        size: Cf,
        value: Cf,
    }

    fn get(el: Ref, name: &Cf) -> Result<Option<Cf>, String> {
        let mut out: Ref = std::ptr::null();
        match unsafe { AXUIElementCopyAttributeValue(el, name.0, &mut out) } {
            0 if !out.is_null() => Ok(Some(Cf(out))),
            NO_ANSWER => Err(slow()),
            _ => Ok(None),
        }
    }

    fn slow() -> String {
        "Billable couldn't check the whole page for password boxes, so it sent no picture. Let the page finish loading and try once more.".into()
    }

    fn string(v: &Cf) -> String {
        unsafe {
            if CFGetTypeID(v.0) != CFStringGetTypeID() {
                return String::new();
            }
            // Up to 4 bytes a UTF-16 unit; a long text box is only read so far.
            let size = (CFStringGetLength(v.0).clamp(0, 20_000) * 4 + 1) as usize;
            let mut buf = vec![0 as c_char; size];
            if CFStringGetCString(v.0, buf.as_mut_ptr(), size as isize, UTF8) == 0 {
                return String::new();
            }
            std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
        }
    }

    fn children(v: &Cf) -> Vec<Cf> {
        unsafe {
            if CFGetTypeID(v.0) != CFArrayGetTypeID() {
                return Vec::new();
            }
            (0..CFArrayGetCount(v.0)).map(|i| CFArrayGetValueAtIndex(v.0, i)).filter(|c| !c.is_null()).map(|c| Cf(CFRetain(c))).collect()
        }
    }

    fn frame(el: Ref, n: &Names) -> Result<Option<Region>, String> {
        let (Some(p), Some(s)) = (get(el, &n.position)?, get(el, &n.size)?) else { return Ok(None) };
        let (mut at, mut size) = ([0f64; 2], [0f64; 2]);
        let ok = unsafe { AXValueGetValue(p.0, POINT, at.as_mut_ptr().cast()) != 0 && AXValueGetValue(s.0, SIZE, size.as_mut_ptr().cast()) != 0 };
        Ok(ok.then_some(Region { x: at[0], y: at[1], w: size[0], h: size[1] }))
    }

    /// The boxes under `window`, and whether a web page was there to look in.
    fn look(window: &Cf, n: &Names, until: Instant) -> Result<(Vec<Region>, bool), String> {
        let mut found = Vec::new();
        let mut page = false;
        let mut seen = 0usize;
        let mut todo = vec![Cf(unsafe { CFRetain(window.0) })];
        while let Some(el) = todo.pop() {
            seen += 1;
            if seen > MAX_ELEMENTS || Instant::now() >= until {
                return Err(slow());
            }
            let role = get(el.0, &n.role)?.map(|v| string(&v)).unwrap_or_default();
            if LEAVES.contains(&role.as_str()) {
                continue;
            }
            let sub = if role.starts_with("AXText") || role.contains("Field") || role == "AXComboBox" { get(el.0, &n.subrole)?.map(|v| string(&v)).unwrap_or_default() } else { String::new() };
            let hide = match vault::focus_of(&role, &sub) {
                vault::Focus::Password => true,
                vault::Focus::Text => get(el.0, &n.value)?.is_some_and(|v| vault::holds_filled(&string(&v))),
                vault::Focus::Other(_) => false,
            };
            if hide {
                // Found, but not where: nothing safe to send.
                found.push(frame(el.0, n)?.ok_or_else(slow)?);
                continue;
            }
            let kids = get(el.0, &n.children)?.map(|v| children(&v)).unwrap_or_default();
            page |= role == "AXWebArea" && !kids.is_empty();
            todo.extend(kids);
        }
        Ok((found, page))
    }

    pub fn password_boxes(until: Instant) -> Result<Vec<Region>, String> {
        if unsafe { AXIsProcessTrusted() } == 0 {
            return Err("Billable needs Accessibility to find password boxes, so it sent no picture. The person can turn it on in Agents → Tools. Carry on without pictures.".into());
        }
        let pid = computer::chrome_pid().ok_or("Chrome isn't open on the Mac.")?;
        let app = Cf(unsafe { AXUIElementCreateApplication(pid) });
        if app.0.is_null() {
            return Err("Chrome isn't open on the Mac.".into());
        }
        unsafe {
            AXUIElementSetMessagingTimeout(app.0, 2.0);
            // Chrome builds its web pages' accessibility tree only when asked to.
            AXUIElementSetAttributeValue(app.0, cfstr("AXManualAccessibility").0, kCFBooleanTrue);
            AXUIElementSetAttributeValue(app.0, cfstr("AXEnhancedUserInterface").0, kCFBooleanTrue);
        }
        if ASKED.swap(pid, Ordering::SeqCst) != pid {
            std::thread::sleep(Duration::from_millis(900));
        }
        let n = Names { role: cfstr("AXRole"), subrole: cfstr("AXSubrole"), children: cfstr("AXChildren"), position: cfstr("AXPosition"), size: cfstr("AXSize"), value: cfstr("AXValue") };
        loop {
            // The window the picture shows, not another of Chrome's.
            let shown = computer::chrome_window().ok_or("Chrome isn't open on the Mac.")?;
            let main = get(app.0, &cfstr("AXMainWindow"))?;
            if let Some(w) = main {
                let near = frame(w.0, &n)?.is_some_and(|f| f.x <= shown.x + 8.0 && f.y <= shown.y + 8.0 && f.x + f.w >= shown.x + shown.w - 8.0 && f.y + f.h >= shown.y + shown.h - 8.0);
                if near {
                    let (boxes, page) = look(&w, &n, until)?;
                    if page {
                        return Ok(boxes);
                    }
                }
            }
            if Instant::now() + Duration::from_millis(400) >= until {
                return Err(slow());
            }
            std::thread::sleep(Duration::from_millis(400));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: Region = Region { x: 100.0, y: 50.0, w: 400.0, h: 300.0 };

    fn white(w: u16, h: u16) -> Vec<u8> {
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90).encode(&vec![255u8; w as usize * h as usize * 3], w, h, jpeg_encoder::ColorType::Rgb).unwrap();
        out
    }

    fn pixels(jpeg: &[u8]) -> (Vec<u8>, usize) {
        let mut d = zune_jpeg::JpegDecoder::new(zune_jpeg::zune_core::bytestream::ZCursor::new(jpeg));
        let p = d.decode().unwrap();
        (p, d.dimensions().unwrap().0)
    }

    #[test]
    fn paints_over_password_boxes_only() {
        // A Retina picture: two pixels a point.
        let jpeg = white(800, 600);
        let b = Region { x: 200.0, y: 150.0, w: 100.0, h: 30.0 };
        let painted = paint(&jpeg, R, &[b], 90).unwrap();
        assert_eq!(computer::jpeg_size(&painted), Some((800, 600)));
        let (p, w) = pixels(&painted);
        let at = |x: usize, y: usize| p[(y * w + x) * 3];
        for (x, y) in [(200, 200), (398, 258), (300, 230)] {
            assert!(at(x, y) < 70, "{x},{y} shows");
        }
        for (x, y) in [(170, 230), (430, 230), (300, 170), (300, 290)] {
            assert!(at(x, y) > 220, "{x},{y} was painted");
        }
    }

    #[test]
    fn boxes_off_the_picture_are_harmless() {
        let jpeg = white(400, 300);
        let off = [Region { x: -500.0, y: 0.0, w: 50.0, h: 20.0 }, Region { x: 480.0, y: 340.0, w: 900.0, h: 900.0 }];
        let (p, w) = pixels(&paint(&jpeg, R, &off, 90).unwrap());
        assert!(p[(100 * w + 100) * 3] > 220);
        assert!(p[(298 * w + 398) * 3] < 70);
        assert_eq!(paint(&jpeg, R, &[], 90).unwrap(), jpeg);
        assert!(paint(b"not a jpeg", R, &off, 90).is_err());
    }

    #[test]
    fn pictures_go_only_to_this_feedhqs_errands() {
        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let o = "https://feedhq.app";
        assert!(address_ok(o, &format!("{o}/api/bots/errands/{id}/shot")));
        for bad in [
            format!("https://feedhq.app.evil.com/api/bots/errands/{id}/shot"),
            format!("https://evil.com/api/bots/errands/{id}/shot"),
            format!("{o}/api/bots/errands/../../x/shot"),
            format!("{o}/api/bots/errands/{id}/shot?x=1"),
            format!("{o}/api/bots/errands/{id}"),
        ] {
            assert!(!address_ok(o, &bad), "{bad}");
        }
        assert!(token_ok("es_abc123_ABCDEFGHIJKLMNOPQRST-_"));
        assert!(!token_ok("bhq_ABCDEFGHIJKLMNOPQRSTUV"));
        assert!(!token_ok("es_ABCDEFGHIJKLMNOPQRST\r\nX: y"));
    }
}
