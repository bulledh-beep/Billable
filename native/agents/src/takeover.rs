//! Taking over the browser (FeedHQ docs/bots.md, "Take over the browser").
//!
//! A chat driving Chrome that meets something only the person can do (a
//! CAPTCHA, a sign-in code, a "press and hold") calls `hand_browser_to_person`
//! on the `billable` server. The call waits, so the chat is paused, while:
//!
//! 1. Billable asks FeedHQ for a takeover (`POST /api/agents/takeover`,
//!    Bearer bhq_…). FeedHQ texts the person a link (and pushes it).
//! 2. Billable checks in with `POST /api/agents/takeover/<id>/mac` in a loop:
//!    the newest picture of Chrome's window (a JPEG, only when it changed),
//!    and the last input it played. It gets back the inputs still to play
//!    (taps, scrolls, drags, typing and keys, at fractions of the picture)
//!    and the takeover's state.
//! 3. When the person taps Done (or the link runs out, or the chat is
//!    stopped), the call answers and the chat carries on.
//!
//! Only Billable sees the screen and moves the mouse, so it needs Screen
//! Recording and Accessibility, as for the computer tools.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

use base64::Engine as _;
use serde_json::{json, Value};

use crate::computer::{self, Region};

pub const TOOL: &str = "hand_browser_to_person";
/// Pictures are at most this many pixels on their long side.
pub(crate) const LONG_SIDE: u32 = 1400;
pub(crate) const QUALITY: u32 = 60;
/// How long Billable keeps trying to reach FeedHQ before giving up.
const OFFLINE_LIMIT: Duration = Duration::from_secs(120);

static CREDS: Mutex<Option<(String, String)>> = Mutex::new(None);

/// FeedHQ's address and this Mac's phone-sync token (set while connected).
pub fn set_credentials(origin: &str, token: &str) {
    if let Ok(mut c) = CREDS.lock() {
        *c = Some((origin.trim_end_matches('/').to_string(), token.to_string()));
    }
}

pub fn clear_credentials() {
    if let Ok(mut c) = CREDS.lock() {
        *c = None;
    }
}

pub(crate) fn credentials() -> Option<(String, String)> {
    CREDS.lock().ok().and_then(|c| c.clone())
}

/// The tool, for `tools/list` (chats with Chrome on).
pub fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": "Hand Chrome to the person when the page needs something only they can do: a CAPTCHA or \"I'm not a robot\" check, a sign-in or verification code, a press-and-hold, or a sign-in only they should type. \
They get a text with a link that opens this browser live on their phone, where they tap and type, then hand it back. This call waits until they're done (up to 20 minutes), so don't touch the browser meanwhile. \
Get the page to the step that needs them first. Afterwards, look at the page again before carrying on. Never use it for card or payment details.",
        "inputSchema": {"type": "object", "properties": {
            "reason": {"type": "string", "description": "What they need to do, in a few plain words, e.g. \"Solve the CAPTCHA on bestbuy.ca\" or \"Type the code Amazon texted you\"."},
            "site": {"type": "string", "description": "The site the page is on, e.g. bestbuy.ca. Billable brings that tab to the front for them."}
        }, "required": ["reason"]}
    })
}

/// What the takeover sees and does: the Mac's screen, or a fake in tests.
pub trait Screen: Send {
    /// Before the first picture: Chrome to the front, the display on.
    fn prepare(&mut self) {}
    /// The chat's page in front (its site, if it said).
    fn focus(&mut self, _site: Option<&str>) {}
    /// The part of the screen to show (Chrome's window).
    fn region(&mut self) -> Region;
    fn capture(&mut self, r: Region) -> Result<Vec<u8>, String>;
    /// Play one input at `r`.
    fn play(&mut self, r: Region, input: &Value) -> Result<(), String>;
    /// A phone is looking: make the page fit it.
    fn fit_phone(&mut self) {}
    fn finish(&mut self) {}
}

/// The real Mac.
#[derive(Default)]
pub struct MacScreen {
    awake: Option<std::process::Child>,
    region: Option<(Region, Instant)>,
    /// Chrome's window before it was narrowed for a phone.
    was: Option<Region>,
    /// Whether it's safe to show and touch the screen, checked each second.
    safe: Option<(Result<(), String>, Instant)>,
    /// When a blank front window last made us look for the chat's page.
    followed: Option<Instant>,
}

/// A blank tab in front: the chat's page is likely in another window.
pub fn blank_page(url: Option<&str>) -> bool {
    let u = url.unwrap_or("").trim().to_ascii_lowercase();
    u.is_empty() || u == "about:blank" || u.starts_with("chrome://newtab")
}

/// Only a web page in Chrome, in front, is ever shown or touched: never the
/// desktop, another app, or a file on the Mac (Hayden, 2026-11-30).
pub fn page_ok(chrome_window: bool, front: Option<&str>, url: Option<&str>) -> Result<(), String> {
    if !chrome_window {
        return Err("Chrome isn't open on the Mac.".into());
    }
    if !front.is_some_and(|f| f.starts_with("Google Chrome") || f == "Chromium") {
        return Err("Chrome isn't in front on the Mac.".into());
    }
    let url = url.unwrap_or("").trim().to_ascii_lowercase();
    let page = url.starts_with("http://") || url.starts_with("https://") || url == "about:blank" || url.starts_with("chrome://newtab");
    if !page {
        return Err("That page can't be shown here.".into());
    }
    Ok(())
}

impl MacScreen {
    fn safe(&mut self) -> Result<(), String> {
        if let Some((ok, at)) = &self.safe {
            if at.elapsed() < Duration::from_secs(1) {
                return ok.clone();
            }
        }
        let ok = page_ok(computer::chrome_window().is_some(), computer::front_app().as_deref(), computer::chrome_url().as_deref());
        self.safe = Some((ok.clone(), Instant::now()));
        ok
    }
}

/// Chrome's width while a phone has it: sites show their phone layout.
const PHONE_WIDTH: f64 = 520.0;

impl Screen for MacScreen {
    fn prepare(&mut self) {
        self.awake = computer::hold_display_awake();
        computer::bring_chrome();
    }

    fn focus(&mut self, site: Option<&str>) {
        computer::show_chrome_tab(site);
        self.region = None;
    }

    fn region(&mut self) -> Region {
        // Looked up again every couple of seconds, in case the window moved.
        if let Some((r, at)) = self.region {
            if at.elapsed() < Duration::from_secs(2) {
                return r;
            }
        }
        // Claude in Chrome often works in its own window: when a blank tab
        // is in front, bring the last real page forward (now and then).
        if self.followed.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) && blank_page(computer::chrome_url().as_deref()) {
            self.followed = Some(Instant::now());
            computer::show_chrome_tab(None);
            self.safe = None;
        }
        // No Chrome window: nothing at all (never the whole screen).
        let r = computer::chrome_window().unwrap_or(Region { x: 0.0, y: 0.0, w: 0.0, h: 0.0 });
        self.region = Some((r, Instant::now()));
        r
    }

    fn capture(&mut self, r: Region) -> Result<Vec<u8>, String> {
        self.safe()?;
        if r.w < 100.0 || r.h < 100.0 {
            return Err("Chrome isn't open on the Mac.".into());
        }
        // ScreenCaptureKit, just Chrome's window, when this Mac has it.
        match crate::shot::capture(r, LONG_SIDE, QUALITY as u8) {
            Some(shot) => shot,
            None => computer::capture_region(r, LONG_SIDE, QUALITY),
        }
    }

    fn play(&mut self, r: Region, input: &Value) -> Result<(), String> {
        self.safe = None;
        self.safe()?;
        if r.w < 100.0 || r.h < 100.0 {
            return Err("Chrome isn't open on the Mac.".into());
        }
        play_on_mac(r, input)
    }

    fn fit_phone(&mut self) {
        if self.was.is_none() {
            self.was = computer::narrow_chrome(PHONE_WIDTH);
            if self.was.is_some() {
                self.region = None;
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }

    fn finish(&mut self) {
        if let Some(was) = self.was.take() {
            computer::restore_chrome(was);
        }
        if let Some(mut c) = self.awake.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn frac(input: &Value, k: &str) -> f64 {
    input.get(k).and_then(Value::as_f64).unwrap_or(0.5)
}

/// What an input from the phone does on the Mac.
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Tap { x: f64, y: f64, count: i64 },
    Scroll { x: f64, y: f64, dy: i32, dx: i32 },
    Down { x: f64, y: f64 },
    Move { x: f64, y: f64 },
    Up { x: f64, y: f64 },
    Type(String),
    Key { mods: Vec<&'static str>, key: String },
}

/// An input (fractions of the picture) → display points in `r`.
pub fn act(r: Region, input: &Value) -> Result<Act, String> {
    let point = || r.at(frac(input, "x"), frac(input, "y"));
    let lines = |k: &str| input.get(k).and_then(Value::as_f64).unwrap_or(0.0).round().clamp(-30.0, 30.0) as i32;
    Ok(match input.get("t").and_then(Value::as_str).unwrap_or("") {
        "tap" => {
            let (x, y) = point();
            Act::Tap { x, y, count: input.get("count").and_then(Value::as_i64).unwrap_or(1).clamp(1, 3) }
        }
        "scroll" => {
            let (x, y) = point();
            // dy > 0 moves down the page; the wheel's positive is up.
            Act::Scroll { x, y, dy: -lines("dy"), dx: -lines("dx") }
        }
        "down" => {
            let (x, y) = point();
            Act::Down { x, y }
        }
        "move" => {
            let (x, y) = point();
            Act::Move { x, y }
        }
        "up" => {
            let (x, y) = point();
            Act::Up { x, y }
        }
        "type" => {
            let text: String = input.get("text").and_then(Value::as_str).unwrap_or("").chars().take(500).collect();
            if text.is_empty() {
                return Err("Nothing to type.".into());
            }
            Act::Type(text)
        }
        "key" => {
            let keys = input.get("key").and_then(Value::as_str).unwrap_or("");
            let (mods, key) = computer::parse_keys(keys)?;
            // Editing keys only: nothing that leaves Chrome (cmd+tab, cmd+space, cmd+q).
            let plain = ["return", "enter", "tab", "backspace", "delete", "escape", "esc", "space", "left", "right", "up", "down", "home", "end", "pageup", "pagedown"];
            let editing = ["a", "c", "v", "x", "z"];
            let ok = match mods.as_slice() {
                [] => plain.contains(&key.as_str()),
                ["shift"] => key == "tab",
                ["cmd"] => editing.contains(&key.as_str()),
                ["cmd", "shift"] | ["shift", "cmd"] => key == "z",
                _ => false,
            };
            if !ok {
                return Err(format!("{keys} can't be pressed from a takeover."));
            }
            Act::Key { mods, key }
        }
        other => return Err(format!("Billable doesn't know the input {other}.")),
    })
}

fn play_on_mac(r: Region, input: &Value) -> Result<(), String> {
    match act(r, input)? {
        Act::Tap { x, y, count } => computer::tap_at(x, y, count),
        Act::Scroll { x, y, dy, dx } => computer::scroll_at(x, y, dy, dx),
        Act::Down { x, y } => computer::press_at(x, y),
        Act::Move { x, y } => computer::drag_to(x, y),
        Act::Up { x, y } => computer::release_at(x, y),
        Act::Type(text) => computer::type_text(&text),
        Act::Key { mods, key } => computer::press_key(&mods, &key),
    }
}

/// How the takeover ended, as the chat is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The person handed it back (with what they said, if anything).
    Done(Option<String>),
    /// Nobody took over in time.
    Expired,
    /// The chat was stopped, or FeedHQ ended it.
    Ended,
}

impl Outcome {
    pub fn answer(&self) -> String {
        match self {
            Outcome::Done(note) => {
                let said = note.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(|n| format!(" They said: \"{n}\".")).unwrap_or_default();
                format!("The person took over and handed the browser back.{said} Look at the page again before you carry on; it has probably changed.")
            }
            Outcome::Expired => "Nobody took over within 20 minutes. Stop at this step and say what's needed; don't try to get past it yourself.".into(),
            Outcome::Ended => "The takeover ended before the person handed the browser back. Stop at this step and say what's needed.".into(),
        }
    }
}

pub(crate) fn http() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(20)))
        .user_agent(format!("Billable/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

pub(crate) fn post(agent: &ureq::Agent, url: &str, token: &str, body: &Value) -> Result<(u16, Value), String> {
    let mut res = agent
        .post(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .send(body.to_string().as_bytes())
        .map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

pub(crate) fn hash(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// Ask for the person and wait until they hand the browser back. `stop`
/// ends it early (the chat was stopped).
pub fn run(thread: &str, args: &Value, stop: &AtomicBool) -> Result<String, String> {
    let (origin, token) = credentials().ok_or("Billable isn't connected to FeedHQ, so it can't send the person the link. Stop at this step and say what's needed.")?;
    let mut screen = MacScreen::default();
    run_with(&origin, &token, thread, args, stop, &mut screen).map(|o| o.answer())
}

pub fn run_with(origin: &str, token: &str, thread: &str, args: &Value, stop: &AtomicBool, screen: &mut dyn Screen) -> Result<Outcome, String> {
    let reason: String = args.get("reason").and_then(Value::as_str).map(str::trim).unwrap_or("").chars().take(280).collect();
    if reason.is_empty() {
        return Err("Say in a few words what the person needs to do.".into());
    }
    let site: Option<String> = args.get("site").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(|s| s.chars().take(190).collect());
    let agent = http();
    let (status, made) = post(&agent, &format!("{origin}/api/agents/takeover"), token, &json!({ "threadId": thread, "reason": reason, "site": site }))?;
    if status != 200 {
        let why = made.get("error").and_then(Value::as_str).unwrap_or("FeedHQ didn't make the link.");
        return Err(format!("{why} Stop at this step and say what's needed."));
    }
    let id = made.get("id").and_then(Value::as_str).filter(|i| i.len() <= 64 && i.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).ok_or("FeedHQ didn't make the link.")?.to_string();
    let url = format!("{origin}/api/agents/takeover/{id}/mac");
    screen.prepare();
    screen.focus(site.as_deref());
    let outcome = check_in(&agent, &url, token, stop, screen);
    screen.finish();
    if outcome == Outcome::Ended && stop.load(Ordering::SeqCst) {
        let _ = post(&agent, &url, token, &json!({ "ended": true }));
    }
    Ok(outcome)
}

/// The direct link to the phone (rtc.rs), once it offers one: pictures go
/// straight to it as they change and its taps come straight back, while the
/// check-in with FeedHQ slows to once a second for the takeover's state.
#[derive(Default)]
pub(crate) struct Direct {
    link: Option<crate::rtc::Link>,
    answered: Option<String>,
    reply: Option<Value>,
    last: Option<u64>,
    sent_at: Option<Instant>,
    /// Taps that came before Billable heard they'd taken control.
    held: Vec<Value>,
}

impl Direct {
    /// Into the check-in: that this Mac can link, and its answer to an offer.
    pub(crate) fn tell(&mut self, body: &mut Value) {
        body["rtc"] = json!(true);
        if let Some(r) = self.reply.take() {
            body["rtcAnswer"] = r;
        }
    }

    /// From the check-in's answer: a new offer from the phone.
    pub(crate) fn heard(&mut self, answer: &Value) {
        let Some(o) = answer.get("rtcOffer") else {
            return;
        };
        let (Some(id), Some(sdp)) = (
            o.get("id").and_then(Value::as_str),
            o.get("sdp").and_then(Value::as_str),
        ) else {
            return;
        };
        if self.answered.as_deref() == Some(id) {
            return;
        }
        self.answered = Some(id.to_string());
        match crate::rtc::Link::answer(sdp) {
            Ok((link, sdp)) => {
                self.link = Some(link);
                self.last = None;
                self.reply = Some(json!({ "id": id, "sdp": sdp }));
            }
            Err(e) => {
                eprintln!("takeover: no direct link: {e}");
                self.reply = Some(json!({ "id": id, "error": e }));
            }
        }
    }

    /// Connected to the phone now.
    pub(crate) fn up(&mut self) -> bool {
        if self.link.as_ref().is_some_and(|l| l.dead()) {
            self.link = None;
        }
        self.link.as_ref().is_some_and(|l| l.open())
    }

    /// Still answering an offer (don't nap long between check-ins).
    pub(crate) fn connecting(&self) -> bool {
        self.link.as_ref().is_some_and(|l| !l.open() && !l.dead())
    }

    /// For up to `d`: pictures to the phone as they change, and its inputs
    /// played as they come when `play` (else kept until it is, and this
    /// returns so the check-in can hear that they took control).
    pub(crate) fn run(
        &mut self,
        d: Duration,
        screen: &mut dyn Screen,
        region: &mut Region,
        play: bool,
        stop: &AtomicBool,
    ) {
        let until = Instant::now() + d;
        if !play {
            self.held.truncate(50);
        } else {
            for input in std::mem::take(&mut self.held) {
                if let Err(e) = screen.play(*region, &input) {
                    eprintln!("takeover: {e}");
                }
            }
        }
        while Instant::now() < until && !stop.load(Ordering::SeqCst) && self.up() {
            let Some(link) = self.link.as_ref() else {
                break;
            };
            let inputs = link.inputs();
            let acted = !inputs.is_empty();
            if !play && acted {
                self.held.extend(inputs);
                return;
            }
            for input in inputs {
                if let Err(e) = screen.play(*region, &input) {
                    eprintln!("takeover: {e}");
                }
            }
            *region = screen.region();
            if let Ok(jpeg) = screen.capture(*region) {
                let h = hash(&jpeg);
                // The same picture again only now and then, as a sign of life.
                if self.last != Some(h)
                    || self
                        .sent_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
                {
                    let (w, hgt) =
                        computer::jpeg_size(&jpeg).unwrap_or((region.w as u32, region.h as u32));
                    link.send(jpeg, w, hgt);
                    self.last = Some(h);
                    self.sent_at = Some(Instant::now());
                }
            }
            if !acted {
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }
}

fn check_in(agent: &ureq::Agent, url: &str, token: &str, stop: &AtomicBool, screen: &mut dyn Screen) -> Outcome {
    let mut ack: i64 = 0;
    let mut last_hash: Option<u64> = None;
    let mut last_sent = Instant::now() - Duration::from_secs(60);
    let mut live = false;
    let mut offline_since: Option<Instant> = None;
    let mut region = screen.region();
    let mut direct = Direct::default();
    loop {
        if stop.load(Ordering::SeqCst) {
            return Outcome::Ended;
        }
        // A new picture while they're looking; before that, every few
        // seconds, so the page opens on a fresh one.
        let mut body = json!({ "ack": ack });
        direct.tell(&mut body);
        // Over the direct link, pictures go to FeedHQ only every few seconds.
        let linked = direct.up();
        if (live && !linked) || last_sent.elapsed() >= Duration::from_secs(3) {
            region = screen.region();
            match screen.capture(region) {
                Ok(jpeg) => {
                    let h = hash(&jpeg);
                    // The same picture again only now and then, as a sign of life.
                    if last_hash != Some(h) || last_sent.elapsed() >= Duration::from_secs(10) {
                        let (w, hgt) = computer::jpeg_size(&jpeg).unwrap_or((region.w as u32, region.h as u32));
                        body["frame"] = json!(base64::engine::general_purpose::STANDARD.encode(&jpeg));
                        body["w"] = json!(w);
                        body["h"] = json!(hgt);
                        last_hash = Some(h);
                        last_sent = Instant::now();
                    }
                }
                Err(e) => body["problem"] = json!(e),
            }
        }
        let answer = match post(agent, url, token, &body) {
            Ok((200, v)) => v,
            Ok((404, _)) | Ok((401, _)) => return Outcome::Ended,
            other => {
                match &other {
                    Ok((status, _)) => eprintln!("takeover: FeedHQ answered {status}"),
                    Err(e) => eprintln!("takeover: couldn't reach FeedHQ: {}", e.chars().take(200).collect::<String>()),
                }
                let since = *offline_since.get_or_insert_with(Instant::now);
                if since.elapsed() > OFFLINE_LIMIT {
                    return Outcome::Ended;
                }
                nap(Duration::from_secs(2), stop);
                continue;
            }
        };
        offline_since = None;
        direct.heard(&answer);
        for input in answer.get("inputs").and_then(Value::as_array).into_iter().flatten() {
            let n = input.get("n").and_then(Value::as_i64).unwrap_or(0);
            if n <= ack {
                continue;
            }
            if let Err(e) = screen.play(region, input) {
                eprintln!("takeover: {e}");
            }
            ack = n;
            // Let the page react before the next one.
            std::thread::sleep(Duration::from_millis(25));
        }
        match answer.get("status").and_then(Value::as_str).unwrap_or("") {
            "done" => return Outcome::Done(answer.get("note").and_then(Value::as_str).map(str::to_string)),
            "expired" => return Outcome::Expired,
            "ended" => return Outcome::Ended,
            "live" => {
                if !live && answer.get("viewer").and_then(Value::as_str) == Some("phone") {
                    screen.fit_phone();
                }
                live = true;
            }
            _ => live = false,
        }
        if direct.up() {
            direct.run(Duration::from_secs(1), screen, &mut region, true, stop);
        } else {
            nap(if live || direct.connecting() { Duration::from_millis(120) } else { Duration::from_millis(1500) }, stop);
        }
    }
}

pub(crate) fn nap(d: Duration, stop: &AtomicBool) {
    let until = Instant::now() + d;
    while Instant::now() < until && !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(40).min(until.saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{read_request, write_response};
    use std::{
        io::BufReader,
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    const R: Region = Region { x: 100.0, y: 50.0, w: 1000.0, h: 800.0 };

    #[test]
    fn only_a_web_page_in_chrome_in_front_is_shown() {
        assert!(page_ok(true, Some("Google Chrome"), Some("https://www.google.com/recaptcha/api2/demo")).is_ok());
        assert!(page_ok(true, Some("Google Chrome"), Some("chrome://newtab/")).is_ok());
        assert!(page_ok(false, Some("Google Chrome"), Some("https://a.com")).is_err());
        assert!(page_ok(true, Some("Finder"), Some("https://a.com")).is_err());
        assert!(page_ok(true, None, Some("https://a.com")).is_err());
        assert!(page_ok(true, Some("Google Chrome"), Some("file:///Users/me/Desktop/shopify-credentials.md")).is_err());
        assert!(page_ok(true, Some("Google Chrome"), Some("chrome://settings/passwords")).is_err());
        assert!(page_ok(true, Some("Google Chrome"), Some("view-source:file:///etc/hosts")).is_err());
        assert!(page_ok(true, Some("Google Chrome"), None).is_err());
    }

    #[test]
    fn inputs_land_inside_chromes_window() {
        assert_eq!(act(R, &json!({"t": "tap", "x": 0.5, "y": 0.25})).unwrap(), Act::Tap { x: 600.0, y: 250.0, count: 1 });
        assert_eq!(act(R, &json!({"t": "tap", "x": 2.0, "y": -1.0, "count": 9})).unwrap(), Act::Tap { x: 1100.0, y: 50.0, count: 3 });
        assert_eq!(act(R, &json!({"t": "scroll", "x": 0.0, "y": 1.0, "dy": 4})).unwrap(), Act::Scroll { x: 100.0, y: 850.0, dy: -4, dx: 0 });
        assert_eq!(act(R, &json!({"t": "type", "text": "48213"})).unwrap(), Act::Type("48213".into()));
        assert_eq!(act(R, &json!({"t": "key", "key": "return"})).unwrap(), Act::Key { mods: vec![], key: "return".into() });
        assert_eq!(act(R, &json!({"t": "key", "key": "cmd+v"})).unwrap(), Act::Key { mods: vec!["cmd"], key: "v".into() });
        assert!(act(R, &json!({"t": "key", "key": "nope"})).is_err());
        assert!(act(R, &json!({"t": "key", "key": "cmd+tab"})).is_err());
        assert!(act(R, &json!({"t": "key", "key": "cmd+space"})).is_err());
        assert!(act(R, &json!({"t": "key", "key": "cmd+q"})).is_err());
        assert!(act(R, &json!({"t": "key", "key": "cmd+l"})).is_err());
        assert!(act(R, &json!({"t": "type", "text": ""})).is_err());
        assert!(act(R, &json!({"t": "explode"})).is_err());
    }

    #[test]
    fn answers_read_plainly() {
        assert!(Outcome::Done(Some("solved it".into())).answer().contains("\"solved it\""));
        assert!(!Outcome::Done(Some("  ".into())).answer().contains("said"));
        assert!(Outcome::Expired.answer().contains("20 minutes"));
    }

    #[test]
    fn reads_a_jpegs_size() {
        // SOI, an APP0 segment, then SOF0 for 640×480.
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
        j.extend([0xFF, 0xC0, 0x00, 0x11, 0x08, 0x01, 0xE0, 0x02, 0x80, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(computer::jpeg_size(&j), Some((640, 480)));
        assert_eq!(computer::jpeg_size(b"not a jpeg"), None);
    }

    struct Fake {
        played: Arc<Mutex<Vec<Value>>>,
        pictures: u32,
        fitted: u32,
    }

    impl Screen for Fake {
        fn region(&mut self) -> Region {
            R
        }
        fn capture(&mut self, _: Region) -> Result<Vec<u8>, String> {
            self.pictures += 1;
            // A new picture each time until the third, then the same one.
            Ok(vec![0xFF, 0xD8, self.pictures.min(3) as u8])
        }
        fn play(&mut self, _: Region, input: &Value) -> Result<(), String> {
            self.played.lock().unwrap().push(input.clone());
            Ok(())
        }
        fn fit_phone(&mut self) {
            self.fitted += 1;
        }
    }

    /// A fake FeedHQ: the takeover goes live, hands out two inputs, then
    /// (after they're acked) is done.
    fn fake_feedhq(finish: &'static str) -> (String, Arc<Mutex<Vec<Value>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let log: Arc<Mutex<Vec<Value>>> = Arc::default();
        let keep = log.clone();
        std::thread::spawn(move || {
            let mut calls = 0;
            for s in l.incoming() {
                let s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                while let Ok(Some(req)) = read_request(&mut r) {
                    assert_eq!(req.header("authorization"), Some("Bearer bhq_test"));
                    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                    keep.lock().unwrap().push(json!({"path": req.path, "body": body}));
                    let answer = if req.path == "/api/agents/takeover" {
                        json!({"ok": true, "id": "0b7d2c1e-0000-4000-8000-000000000001", "link": "https://x/take/t"})
                    } else {
                        calls += 1;
                        let ack = body["ack"].as_i64().unwrap_or(0);
                        match calls {
                            1 => json!({"status": "waiting", "inputs": []}),
                            2 => json!({"status": "live", "viewer": "phone", "inputs": [{"n": 1, "t": "tap", "x": 0.1, "y": 0.2}, {"n": 2, "t": "type", "text": "hi"}]}),
                            // Played ones come back until acked; they're skipped.
                            3 => json!({"status": "live", "inputs": [{"n": 2, "t": "type", "text": "hi"}, {"n": 3, "t": "key", "key": "return"}]}),
                            _ if ack >= 3 => json!({"status": finish, "note": "all set", "inputs": []}),
                            _ => json!({"status": "live", "inputs": []}),
                        }
                    };
                    write_response(&mut w, 200, &[("Content-Type", "application/json")], answer.to_string().as_bytes(), true).unwrap();
                }
            }
        });
        (origin, log)
    }

    #[test]
    fn plays_each_input_once_and_answers_when_handed_back() {
        let (origin, log) = fake_feedhq("done");
        let played: Arc<Mutex<Vec<Value>>> = Arc::default();
        let mut fake = Fake { played: played.clone(), pictures: 0, fitted: 0 };
        let stop = AtomicBool::new(false);
        let out = run_with(&origin, "bhq_test", "t_1", &json!({"reason": "Solve the CAPTCHA", "site": "bestbuy.ca"}), &stop, &mut fake).unwrap();
        assert_eq!(out, Outcome::Done(Some("all set".into())));
        // Narrowed for the phone once, when it went live.
        assert_eq!(fake.fitted, 1);
        let kinds: Vec<String> = played.lock().unwrap().iter().map(|i| i["t"].as_str().unwrap().to_string()).collect();
        assert_eq!(kinds, ["tap", "type", "key"]);
        let log = log.lock().unwrap();
        assert_eq!(log[0]["path"], "/api/agents/takeover");
        assert_eq!(log[0]["body"]["threadId"], "t_1");
        assert_eq!(log[0]["body"]["site"], "bestbuy.ca");
        // The first check-in carries a picture; acks count up.
        assert!(log[1]["body"]["frame"].is_string());
        assert!(log.last().unwrap()["body"]["ack"].as_i64().unwrap() >= 3);
    }

    #[test]
    fn expiry_and_a_missing_reason() {
        let (origin, _) = fake_feedhq("expired");
        let mut fake = Fake { played: Arc::default(), pictures: 0, fitted: 0 };
        let stop = AtomicBool::new(false);
        assert_eq!(run_with(&origin, "bhq_test", "t_1", &json!({"reason": "Code"}), &stop, &mut fake).unwrap(), Outcome::Expired);
        assert!(run_with(&origin, "bhq_test", "t_1", &json!({"reason": " "}), &stop, &mut fake).is_err());
    }

    #[test]
    fn a_stopped_chat_ends_it() {
        let (origin, log) = fake_feedhq("done");
        let mut fake = Fake { played: Arc::default(), pictures: 0, fitted: 0 };
        let stop = AtomicBool::new(true);
        assert_eq!(run_with(&origin, "bhq_test", "t_1", &json!({"reason": "Code"}), &stop, &mut fake).unwrap(), Outcome::Ended);
        assert_eq!(log.lock().unwrap().last().unwrap()["body"]["ended"], true);
    }
}
