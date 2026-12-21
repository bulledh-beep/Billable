//! Texting FeedHQ through this Mac (FeedHQ docs/bots.md, "Texting through
//! the Mac"). While phone sync is connected, Billable checks in with
//! `POST /api/bots/texts` (Bearer bhq_…) about every 15 seconds:
//!
//! - it sends what the person texted to this Mac's Messages account from
//!   their own handle since the last check (nothing from any other
//!   conversation, nothing this Mac sent), which texts it sent, and which
//!   START jobs it began;
//! - it gets back the texts to send and the jobs the person said START to.
//!
//! Between check-ins Messages is looked at about every second, and a new
//! text is passed on at once; FeedHQ holds that check-in open until its
//! answer is ready, so the reply comes back in the same request. FeedHQ can
//! also ask for a tapback on one of the person's texts, which Billable adds
//! through Messages itself (System Events, with Accessibility) or skips.
//!
//! Texting is switched on in FeedHQ. Until it is, nothing in Messages is
//! read and nothing is sent; Billable only asks again now and then. Reading
//! Messages needs Full Disk Access; sending asks once to control Messages.
//! START jobs run in the engine like any chat, with the unmodified `claude`
//! or `codex`, because the person asked for them by text.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Starts a job the person texted START to: its chat id, or why it couldn't.
pub trait TextEngine: Send + Sync + 'static {
    fn start_job(&self, title: &str, prompt: &str, how: &JobHow) -> Result<String, String>;
    /// Stop a job that ran too long (does nothing once it has finished).
    fn stop_job(&self, _thread: &str) {}
    /// Whether a job is still working (None: can't tell).
    fn job_running(&self, _thread: &str) -> Option<bool> {
        None
    }
}

/// How FeedHQ wants a texted job started (an errand: Chrome on, `auto`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobHow {
    /// Claude Code with Chrome.
    pub browser: bool,
    /// The chat's permission mode ("ask", "edits", "trusted", "auto").
    pub mode: Option<String>,
    /// "make": a job that makes something (images, documents) in its own
    /// fresh folder, ~/FeedHQ/Made/<folder>.
    pub kind: Option<String>,
    /// The model to use ("opus", "sonnet"); the agent's default otherwise.
    pub model: Option<String>,
    /// A short name for a make job's folder.
    pub folder: Option<String>,
    /// How it's paid. `None`: on the person's own signed-in Claude Code
    /// (FeedHQ's `billing: "subscription"`). `Some(key)`: on that Console API
    /// key (`billing: "api"`), never the subscription.
    pub api_key: Option<String>,
    /// A teammate's job: fenced into its folder (Claude Code's sandbox, no
    /// reads outside it, no Chrome), always on the API key.
    pub team: bool,
    /// A change to something a make chat already made: go on in that chat
    /// (its folder, its sources, its session) with `continue_prompt`. When
    /// the chat is gone, start fresh with the full prompt instead.
    pub thread: Option<String>,
    /// What to send into `thread`: only what's new.
    pub continue_prompt: Option<String>,
}

/// How a start from FeedHQ is paid, or why it can't run. A start that
/// doesn't say is refused: nothing goes on the subscription by default.
pub fn start_billing(job: &Value) -> Result<(Option<String>, bool), String> {
    let team = job.get("team").and_then(Value::as_bool).unwrap_or(false);
    match job.get("billing").and_then(Value::as_str) {
        Some("subscription") if !team => Ok((None, false)),
        Some("api") | Some("subscription") => {
            let key = job.get("apiKey").and_then(Value::as_str).map(str::trim).filter(|k| k.starts_with("sk-ant-") && k.len() > 20 && !k.contains(char::is_whitespace));
            key.map(|k| (Some(k.to_string()), team)).ok_or_else(|| "This job runs on the API and came without a key, so it didn't start.".to_string())
        }
        _ => Err("This job didn't say how it's paid, so it didn't start. Update FeedHQ and Billable.".to_string()),
    }
}

/// A folder under `base` named for `slug` that doesn't exist yet
/// ("carousel", then "carousel-2", …).
pub fn fresh_folder(base: &Path, slug: &str) -> PathBuf {
    let slug: String = slug.trim().to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).take(60).collect();
    let slug = slug.trim_matches('-').to_string();
    let slug = if slug.is_empty() { "made".to_string() } else { slug };
    let mut dir = base.join(&slug);
    let mut n = 2;
    while dir.exists() {
        dir = base.join(format!("{slug}-{n}"));
        n += 1;
    }
    dir
}

/// At most this many files go with one text.
const MAX_FILES: usize = 10;

/// A file name safe to save under: letters, digits, '.', '-' and '_'.
pub fn safe_name(name: &str) -> String {
    let s: String = name.trim().chars().map(|c| if c.is_ascii_alphanumeric() || ".-_".contains(c) { c } else { '_' }).take(80).collect();
    let s = s.trim_start_matches('.').to_string();
    if s.is_empty() { "file".into() } else { s }
}

/// Where texts come from and go: Messages on this Mac (or a fake in tests).
pub trait Messages: Send + 'static {
    /// Texts from any of `handles` (the person's number in every spelling
    /// and their Apple ID emails) after row `after`, and the newest row id
    /// now. `after` None: nothing is read, only the newest row id is found,
    /// so switching texting on never sends old texts.
    fn read(&mut self, handles: &[String], after: Option<i64>) -> Result<(Vec<Inbound>, i64), String>;
    /// Whether there's anything new after `after`, cheaply (no files made).
    fn peek(&mut self, handles: &[String], after: i64) -> bool {
        matches!(self.read(handles, Some(after)), Ok((got, _)) if !got.is_empty())
    }
    /// Send `body` to a person's handle, or to a group by its Messages
    /// chat id ("iMessage;+;chat123…", see `is_chat_id`).
    fn send(&mut self, handle: &str, body: &str) -> Result<(), String>;
    /// Read group chats too (FeedHQ's `groups`): texts in a group from the
    /// same handles, each with its `chat`.
    fn set_groups(&mut self, _on: bool) {}
    /// Send the file at `path` as an attachment.
    fn send_file(&mut self, _handle: &str, _path: &Path) -> Result<(), String> {
        Err("This Mac can't send files by text.".into())
    }
    /// Put a real tapback (`love`, `like`, `dislike`, `laugh`, `emphasize`
    /// or `question`) on the text at row `row`.
    fn tapback(&mut self, _row: i64, _kind: &str) -> Result<(), Tapback> {
        Err(Tapback::Unavailable)
    }
    /// Send `body` as a threaded reply under the person's text at row `row`
    /// (Messages' Reply). Ok once Messages has a text from this Mac in that
    /// conversation, threaded or not; Err only when nothing went, so the
    /// caller can send it the usual way without sending it twice.
    fn reply(&mut self, _row: i64, _body: &str) -> Result<(), Tapback> {
        Err(Tapback::Unavailable)
    }
    /// Texts from `handles`, already read (row `after` or before), that were
    /// edited or unsent in the last half hour.
    fn edits(&mut self, _handles: &[String], _after: i64) -> Vec<Edit> {
        Vec::new()
    }
    /// The Messages row of the text `send` just sent, when it's known.
    fn sent_row(&mut self) -> Option<i64> {
        None
    }
    /// Messages' error on a text this Mac sent earlier (the red "Not
    /// Delivered"), once there is one.
    fn row_error(&mut self, _row: i64) -> Option<i64> {
        None
    }
}

/// Why a tapback wasn't added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tapback {
    /// Billable isn't allowed to use Accessibility.
    NeedsAccessibility,
    /// Anything else: not their newest text any more, Messages didn't take it.
    Unavailable,
}

pub const ACCESSIBILITY: &str = "Billable can't add tapbacks. Turn on Accessibility for Billable in System Settings, Privacy & Security.";

/// The macOS permission a texting problem is about, for FeedHQ.
pub fn needs(problem: &str) -> Option<&'static str> {
    if problem == FULL_DISK {
        Some("full_disk_access")
    } else if problem == ACCESSIBILITY {
        Some("accessibility")
    } else if problem.contains("Automation") {
        Some("automation")
    } else {
        None
    }
}

/// The number key for a tapback in Messages' Cmd-T picker.
pub fn tapback_key(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "love" => "1",
        "like" => "2",
        "dislike" => "3",
        "laugh" => "4",
        "emphasize" => "5",
        "question" => "6",
        _ => return None,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inbound {
    pub row: i64,
    pub body: String,
    /// The sender's handle as Messages has it ("" when unknown).
    pub from: String,
    /// Pictures and PDFs that came with it, ready for FeedHQ.
    pub files: Vec<InboundFile>,
    /// The group chat it was said in; None for a text to this Mac alone.
    pub chat: Option<InChat>,
    /// When Messages says it was sent (RFC 3339), so a text that reaches
    /// FeedHQ late is read as sent then, not now.
    pub sent_at: Option<String>,
    /// What came with it that couldn't be passed on: (kind, why). Kinds:
    /// video, audio, pdf, image, sticker, location, contact, file. Whys:
    /// unsupported, too_big, over_limit; for a voice message this Mac
    /// couldn't put into words also unheard, needs_permission, no_model.
    pub skipped: Vec<(String, String)>,
    /// The words (or some of them) were spoken: a voice message this Mac
    /// put into words, so names and numbers may be misheard.
    pub voice: bool,
}

/// A text the person changed after sending it (Messages' Edit or Undo Send).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Edit {
    pub row: i64,
    /// The words now; empty for a text they unsent.
    pub body: String,
    pub from: String,
    /// Messages' time of the change, to tell one edit from the next.
    pub stamp: i64,
}

/// A group chat in Messages, for FeedHQ: its chat id (to send back to),
/// its name (empty when it has none) and everyone in it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InChat {
    pub id: String,
    pub name: String,
    pub people: Vec<String>,
}

/// Whether `to` is a group's Messages chat id ("iMessage;+;chat123",
/// "any;+;chat…") rather than a person's number or email.
pub fn is_chat_id(to: &str) -> bool {
    to.contains(";+;") && !to.contains('"') && !to.contains('\n')
}

/// A picture (as JPEG, shrunk) or a PDF that came with a text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundFile {
    pub media_type: String,
    /// Base64.
    pub data: String,
}

/// At most this many files per text, as FeedHQ takes them.
const FILES_PER_TEXT: usize = 4;
/// Base64 of one text's files together, so one text always fits a check-in.
const TEXT_BASE64: usize = 2_800_000;
/// FeedHQ's cap on one file's base64 (1.6 MB), as raw bytes.
const FILE_BYTES: usize = 1_200_000;
/// Base64 in one check-in, under FeedHQ's 4 MB request cap; the rest of
/// a big batch goes at the next one.
const BATCH_BASE64: usize = 3_000_000;
/// A file still arriving holds its text back this long, then the text goes
/// without it.
const FILE_WAIT_SECS: f64 = 60.0;

/// What the Settings line shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextStatus {
    /// FeedHQ has texting on.
    pub enabled: bool,
    pub handle: Option<String>,
    /// Why texts can't be read or sent right now, in words.
    pub problem: Option<String>,
    /// FeedHQ refused the token: the link stopped.
    pub refused: bool,
    /// Texting runs on this Mac. With more than one Mac only one does
    /// (FeedHQ's bot_relays.connection_id).
    pub here: bool,
    /// The Mac that texts instead, when it's another one.
    pub elsewhere: Option<String>,
    /// The person switched "This Mac handles texting" off here.
    pub off: bool,
}

/// Kept between launches so a text is read once.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct Saved {
    handle: Option<String>,
    /// Every way the person's texts can arrive (FeedHQ's `handles`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    handles: Vec<String>,
    /// Other people FeedHQ lets text in (`guests`: each handle and its
    /// spellings).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    guests: Vec<String>,
    after: Option<i64>,
    /// FeedHQ reads group chats (its `groups`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    groups: bool,
    /// "This Mac handles texting" is off: never take texting on this Mac.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    off: bool,
    /// The newest outbound ids this Mac sent, so a text FeedHQ hands out
    /// again after Billable restarts (it hadn't heard yet) isn't sent twice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sent: Vec<String>,
    /// Send reports FeedHQ hasn't had yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reports: Vec<Value>,
}

/// How many sent ids are kept between launches.
const SENT_KEPT: usize = 300;
/// A sent text is watched this long for Messages' "Not Delivered".
const DELIVERY_WATCH: Duration = Duration::from_secs(10 * 60);
/// After FeedHQ refuses the token, ask again this often (it used to stop
/// for good, until Billable was restarted).
const REFUSED_POLL: Duration = Duration::from_secs(5 * 60);

const DEFAULT_POLL: u64 = 15;
/// How often Messages is looked at between check-ins.
const WATCH: Duration = Duration::from_secs(1);
/// While texting is off in FeedHQ, ask now and then whether it's on.
const OFF_POLL: u64 = 60;
/// What a start that timed out says: the job may have begun after all, so
/// it isn't tried again.
pub const NO_ANSWER: &str = "Billable's agents didn't answer.";
/// A start that failed is tried this many times in all, this far apart.
const START_TRIES: u32 = 3;
/// A make job is stopped after this long (FeedHQ calls it off then too).
const MAKE_LIMIT: Duration = Duration::from_secs(25 * 60);
#[cfg(not(test))]
const START_RETRY: Duration = Duration::from_secs(60);
#[cfg(test)]
const START_RETRY: Duration = Duration::from_millis(300);
pub const FULL_DISK: &str = "Billable can't read Messages. Turn on Full Disk Access for Billable in System Settings, Privacy & Security.";

pub struct TextLink {
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<TextStatus>>,
    say: Arc<Mutex<Option<bool>>>,
    poke: Arc<AtomicBool>,
}

impl TextLink {
    pub fn start(engine: Arc<dyn TextEngine>, origin: &str, token: &str, state_file: PathBuf) -> TextLink {
        Self::start_with(engine, Box::new(MacMessages::new()), origin, token, state_file, device_name())
    }

    pub fn start_with(engine: Arc<dyn TextEngine>, messages: Box<dyn Messages>, origin: &str, token: &str, state_file: PathBuf, device: Option<String>) -> TextLink {
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(TextStatus { here: true, off: load(&state_file).off, ..Default::default() }));
        let say = Arc::new(Mutex::new(None));
        let poke = Arc::new(AtomicBool::new(false));
        let mut run = Run {
            engine,
            messages,
            origin: origin.trim_end_matches('/').to_string(),
            token: token.to_string(),
            state_file,
            device,
            stop: stop.clone(),
            status: status.clone(),
            say: say.clone(),
            poke: poke.clone(),
            files_dir: sent_dir(),
        };
        std::thread::Builder::new().name("billable-texting".into()).spawn(move || run.go()).ok();
        TextLink { stop, status, say, poke }
    }

    /// "This Mac handles texting": on takes texting to this Mac at the next
    /// check-in (FeedHQ moves it from any other Mac); off means this Mac
    /// never texts, and lets go if it was. Kept between launches.
    pub fn set_handles_texting(&self, on: bool) {
        if let Ok(mut say) = self.say.lock() {
            *say = Some(on);
        }
        if let Ok(mut s) = self.status.lock() {
            s.off = !on;
        }
        self.poke.store(true, Ordering::SeqCst);
    }

    pub fn status(&self) -> TextStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for TextLink {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Run {
    engine: Arc<dyn TextEngine>,
    messages: Box<dyn Messages>,
    origin: String,
    token: String,
    state_file: PathBuf,
    device: Option<String>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<TextStatus>>,
    say: Arc<Mutex<Option<bool>>>,
    poke: Arc<AtomicBool>,
    /// Where files are saved before Messages sends them (~/Pictures/FeedHQ).
    files_dir: PathBuf,
}

/// Where files to text are saved. Messages reads them from there, so a
/// folder in the person's home, not a temporary one.
fn sent_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("BILLABLE_TEXT_FILES") {
        return PathBuf::from(dir);
    }
    // Messages is sandboxed: a file sent from outside the folders it may
    // read (Pictures is one) goes as an empty bubble or not at all.
    crate::util::home_dir().unwrap_or_default().join("Pictures/FeedHQ")
}

/// Drop sent files after a day (Messages keeps its own copy).
fn prune_sent(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(24 * 3600));
        if old && e.path().is_dir() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

impl Run {
    fn go(&mut self) {
        let http: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(60)))
            .user_agent(format!("Billable/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        let mut saved = load(&self.state_file);
        // The texting Mac stays awake (the display may sleep), so texts
        // never wait for someone to wake it.
        let mut keeper = crate::keeper::Keeper::default();
        let mut enabled = false;
        // Reports from before a restart go first.
        let mut sent_report: Vec<Value> = saved.reports.clone();
        let mut started_report: Vec<Value> = Vec::new();
        // Outbound ids already sent (or tried): FeedHQ may hand one out again before it hears.
        // The ones that went are kept between launches.
        let mut done_out: HashSet<String> = saved.sent.iter().cloned().collect();
        // Texts sent lately, watched for Messages' "Not Delivered": (id, row, when).
        let mut watched: Vec<(String, i64, Instant)> = Vec::new();
        // Rows passed on from beyond the mark while an earlier text waits for its picture.
        let mut passed: HashSet<i64> = HashSet::new();
        // Edits and unsends already told to FeedHQ: row and Messages' time of the change.
        let mut told_edits: HashMap<i64, i64> = HashMap::new();
        // How each tapback went, told to FeedHQ once.
        let mut tap_report: Vec<Value> = Vec::new();
        let mut done_starts: HashSet<String> = HashSet::new();
        // Starts that failed: tries so far, when to try again, and why.
        let mut start_retry: HashMap<String, (u32, Instant, String)> = HashMap::new();
        // Make jobs running, to stop one that runs too long.
        let mut makes: Vec<(String, String, Instant)> = Vec::new();
        // Starts given up on, told to FeedHQ once with the reason.
        let mut start_errors: Vec<Value> = Vec::new();
        let mut done_taps: HashSet<String> = HashSet::new();
        // How the last tapback went, told to FeedHQ ("ok", "needs_accessibility", "unavailable").
        let mut tapbacks: Option<&'static str> = None;
        let mut failures = 0u32;
        // Stops every send when far too many go out with nobody texting in.
        let mut breaker = crate::breaker::SendBreaker::default();
        let mut last_problem: Option<String> = None;
        // Claim texting once, at the first check-in after the switch went on.
        let mut claim = false;
        while !self.stop.load(Ordering::SeqCst) {
            if let Some(on) = self.say.lock().ok().and_then(|mut say| say.take()) {
                claim = on;
                if saved.off == on {
                    saved.off = !on;
                    save(&self.state_file, &saved);
                }
                if !on {
                    enabled = false;
                }
            }
            // Read only while texting is on and its handle is known.
            let mut inbound: Vec<Inbound> = Vec::new();
            let mut newest = saved.after;
            let mut problem = None;
            let mut edits: Vec<Edit> = Vec::new();
            if let (true, Some(_)) = (enabled, &saved.handle) {
                match self.messages.read(&saved.senders(), saved.after) {
                    Ok((got, top)) => {
                        // Already passed on from beyond the mark (see `passed`).
                        let got: Vec<Inbound> = got.into_iter().filter(|m| !passed.contains(&m.row)).collect();
                        if !got.is_empty() {
                            breaker.inbound(Instant::now());
                        }
                        inbound = got;
                        newest = Some(mark_after(saved.after, top));
                    }
                    Err(e) => problem = Some(e),
                }
                if let Some(after) = saved.after {
                    edits = self.messages.edits(&saved.senders(), after).into_iter().filter(|e| told_edits.get(&e.row) != Some(&e.stamp)).collect();
                }
            }
            // A text Messages took and then couldn't deliver: FeedHQ hears it failed after all.
            watched.retain(|(id, row, at)| {
                if let Some(code) = self.messages.row_error(*row) {
                    sent_report.push(json!({ "id": id, "ok": false, "error": format!("Messages couldn't deliver it (error {code}).") }));
                    return false;
                }
                at.elapsed() < DELIVERY_WATCH
            });
            let mut body = json!({
                "inbound": inbound.iter().map(|m| {
                    let mut item = json!({ "externalId": m.row.to_string(), "body": clip(&m.body, 4000) });
                    if !m.from.is_empty() {
                        item["from"] = json!(m.from);
                    }
                    if let Some(chat) = &m.chat {
                        item["chat"] = json!({ "id": chat.id, "name": chat.name, "people": chat.people });
                    }
                    if !m.files.is_empty() {
                        item["attachments"] = json!(m.files.iter().map(|f| json!({ "mediaType": f.media_type, "data": f.data })).collect::<Vec<_>>());
                    }
                    if let Some(at) = &m.sent_at {
                        item["sentAt"] = json!(at);
                    }
                    if !m.skipped.is_empty() {
                        item["skipped"] = json!(m.skipped.iter().map(|(kind, why)| json!({ "kind": kind, "why": why })).collect::<Vec<_>>());
                    }
                    if m.voice {
                        item["voice"] = json!(true);
                    }
                    item
                }).collect::<Vec<_>>(),
                "sent": sent_report,
                "started": started_report,
                // Why texts can't be read or sent here (FeedHQ may show it).
                "problem": problem.as_ref().or(last_problem.as_ref()),
            });
            // Unknown values are left out, not sent as null.
            if let Some(device) = &self.device {
                body["device"] = json!(device);
            }
            if let Some(handle) = &saved.handle {
                body["handle"] = json!(handle);
            }
            if let Some(t) = tapbacks {
                body["tapbacks"] = json!(t);
            }
            // A permission macOS took away (after an update, say), so FeedHQ
            // can tell the person on their phone.
            if let Some(need) = problem.as_deref().or(last_problem.as_deref()).and_then(needs) {
                body["needs"] = json!(need);
            }
            if !start_errors.is_empty() {
                body["startErrors"] = json!(start_errors);
            }
            if !tap_report.is_empty() {
                body["reactionResults"] = json!(tap_report);
            }
            if !edits.is_empty() {
                body["edits"] = json!(edits.iter().map(|e| json!({ "externalId": e.row.to_string(), "body": clip(&e.body, 4000), "from": e.from })).collect::<Vec<_>>());
            }
            body["texting"] = json!(if saved.off { "off" } else if claim { "claim" } else { "auto" });
            let res = http
                .post(format!("{}/api/bots/texts", self.origin))
                .header("Authorization", format!("Bearer {}", self.token))
                .header("X-Billable-App-Version", env!("CARGO_PKG_VERSION"))
                .header("Content-Type", "application/json")
                .header("Accept", "application/json")
                .send(body.to_string().as_bytes());
            let outcome = res.map_err(|e| e.to_string()).map(|mut r| (r.status().as_u16(), r.body_mut().read_to_string().unwrap_or_default()));
            let reply = match outcome {
                Ok((200, text)) => serde_json::from_str::<Value>(&text).unwrap_or(Value::Null),
                Ok((401, _)) => {
                    // Refused: said in Settings, and asked again now and then. A token FeedHQ
                    // takes again (it was a passing fault on its side) picks texting back up
                    // without Billable being restarted.
                    self.set(|s| s.refused = true);
                    self.nap(REFUSED_POLL);
                    continue;
                }
                other => {
                    failures += 1;
                    match &other {
                        Ok((status, text)) => eprintln!("texting: FeedHQ answered {status}: {}", clip(text, 300)),
                        Err(e) => eprintln!("texting: couldn't reach FeedHQ: {}", clip(e, 300)),
                    }
                    self.set(|s| s.problem = problem.clone());
                    self.nap(Duration::from_secs((5 * 2u64.pow(failures.min(6))).min(300)));
                    continue;
                }
            };
            failures = 0;
            claim = false;
            self.set(|s| s.refused = false);
            // FeedHQ has what was sent: start over.
            sent_report.clear();
            started_report.clear();
            start_errors.clear();
            tap_report.clear();
            for e in &edits {
                told_edits.insert(e.row, e.stamp);
            }
            // FeedHQ has these rows; the ones beyond the mark aren't sent again.
            passed.extend(inbound.iter().map(|m| m.row));
            if let Some(mark) = newest {
                passed.retain(|row| *row > mark);
            }
            if newest != saved.after || !saved.reports.is_empty() {
                saved.after = newest;
                saved.reports.clear();
                save(&self.state_file, &saved);
            }

            enabled = reply.get("enabled").and_then(Value::as_bool).unwrap_or(false);
            // Another Mac texts (FeedHQ before multi-Mac says nothing: this one).
            let here = reply.get("textingMac").and_then(Value::as_str) != Some("elsewhere") && !saved.off;
            let elsewhere = (!here).then(|| reply.get("handledBy").and_then(Value::as_str).map(str::to_string)).flatten();
            if !here {
                enabled = false;
            }
            keeper.set(enabled);
            let handle = reply.get("handle").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty()).map(str::to_string);
            if handle.is_some() && handle != saved.handle {
                saved.handle = handle;
                // A new handle starts from now.
                saved.after = None;
                save(&self.state_file, &saved);
            }
            // Older FeedHQ sends no `handles`: keep what we had.
            if let Some(list) = reply.get("handles").and_then(Value::as_array) {
                let mut handles: Vec<String> = list.iter().filter_map(Value::as_str).map(str::trim).filter(|h| !h.is_empty()).map(str::to_string).collect();
                handles.sort();
                handles.dedup();
                if handles != saved.handles {
                    saved.handles = handles;
                    save(&self.state_file, &saved);
                }
            }
            if let Some(list) = reply.get("guests").and_then(Value::as_array) {
                let mut guests: Vec<String> = list
                    .iter()
                    .flat_map(|g| {
                        let one = g.get("handle").and_then(Value::as_str).map(str::to_string);
                        let more = g.get("variants").and_then(Value::as_array).map(|v| v.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>()).unwrap_or_default();
                        one.into_iter().chain(more)
                    })
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty())
                    .collect();
                guests.sort();
                guests.dedup();
                if guests != saved.guests {
                    saved.guests = guests;
                    save(&self.state_file, &saved);
                }
            }
            // Older FeedHQ says nothing: no groups.
            let groups = reply.get("groups").and_then(Value::as_bool).unwrap_or(false);
            if groups != saved.groups {
                saved.groups = groups;
                save(&self.state_file, &saved);
            }
            self.messages.set_groups(saved.groups && enabled);
            if enabled && saved.after.is_none() {
                if saved.handle.is_some() {
                    match self.messages.read(&saved.senders(), None) {
                        Ok((_, top)) => {
                            saved.after = Some(top);
                            save(&self.state_file, &saved);
                        }
                        Err(e) => problem = Some(e),
                    }
                }
            }

            // A Mac that doesn't text sends nothing and starts nothing.
            let handed = |key: &str| if here { reply.get(key).and_then(Value::as_array).cloned().unwrap_or_default() } else { Vec::new() };
            // Tapbacks first: Messages puts one on the newest text, so it
            // goes on before any reply lands under it.
            for tap in handed("reactions") {
                let (Some(row), Some(kind)) = (tap.get("externalId").and_then(Value::as_str).and_then(|r| r.parse::<i64>().ok()), tap.get("tapback").and_then(Value::as_str)) else { continue };
                if !enabled || !done_taps.insert(format!("{row}:{kind}")) || tapback_key(kind).is_none() {
                    continue;
                }
                let went = self.messages.tapback(row, kind);
                // Each one by its text, so FeedHQ can say in words the one that didn't land.
                tap_report.push(json!({ "externalId": row.to_string(), "ok": went.is_ok() }));
                tapbacks = Some(match went {
                    Ok(()) => "ok",
                    Err(Tapback::NeedsAccessibility) => "needs_accessibility",
                    Err(Tapback::Unavailable) => "unavailable",
                });
            }
            for out in handed("outbound") {
                let (Some(id), Some(text)) = (out.get("id").and_then(Value::as_str), out.get("body").and_then(Value::as_str)) else { continue };
                if !done_out.insert(id.to_string()) {
                    // Sent before a restart and handed out again: FeedHQ never heard. Told again, not sent again.
                    if saved.sent.iter().any(|s| s == id) && !sent_report.iter().any(|r| r.get("id").and_then(Value::as_str) == Some(id)) {
                        sent_report.push(json!({ "id": id, "ok": true }));
                    }
                    continue;
                }
                // `chat`: an answer in a group goes to the group; `to`: a guest's reply goes to the guest.
                let chat = out.get("chat").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty()).map(str::to_string);
                if let Some(c) = &chat {
                    if !is_chat_id(c) || !saved.groups {
                        done_out.insert(id.to_string());
                        sent_report.push(json!({ "id": id, "ok": false, "error": "That group chat can't be texted from this Mac." }));
                        continue;
                    }
                }
                let to = chat.or_else(|| out.get("to").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_string).or_else(|| saved.handle.clone()));
                let files: Vec<(String, String)> = out
                    .get("attachments")
                    .and_then(Value::as_array)
                    .map(|list| list.iter().take(MAX_FILES).filter_map(|f| Some((f.get("url")?.as_str()?.to_string(), f.get("name").and_then(Value::as_str).unwrap_or("file").to_string()))).collect())
                    .unwrap_or_default();
                // `replyTo`: an answer to one of the person's earlier texts goes under that
                // text (Messages' Reply), to the person only, words only; if Messages won't,
                // it goes as a normal text.
                let reply_row = out
                    .get("replyTo")
                    .and_then(|r| r.get("externalId"))
                    .and_then(Value::as_str)
                    .and_then(|r| r.parse::<i64>().ok())
                    .filter(|_| files.is_empty() && !text.trim().is_empty() && to.is_some() && to == saved.handle);
                let result = match (&to, enabled) {
                    (Some(h), true) if !breaker.allow_to(Instant::now(), &handle_key(h)) => Err(crate::breaker::TRIPPED.to_string()),
                    (Some(h), true) => match reply_row {
                        Some(row) => match self.messages.reply(row, text) {
                            Ok(()) => Ok(()),
                            Err(why) => {
                                if why == Tapback::NeedsAccessibility {
                                    tapbacks = Some("needs_accessibility");
                                }
                                self.send_out(h, text, id, &files)
                            }
                        },
                        None => self.send_out(h, text, id, &files),
                    },
                    _ => Err("Texting is off.".to_string()),
                };
                if let Err(e) = &result {
                    problem = Some(e.clone());
                }
                if result.is_ok() {
                    if let Some(row) = self.messages.sent_row() {
                        watched.push((id.to_string(), row, Instant::now()));
                    }
                    saved.sent.push(id.to_string());
                    if saved.sent.len() > SENT_KEPT {
                        let extra = saved.sent.len() - SENT_KEPT;
                        saved.sent.drain(..extra);
                    }
                }
                sent_report.push(match result {
                    Ok(()) => json!({ "id": id, "ok": true }),
                    Err(e) => json!({ "id": id, "ok": false, "error": clip(&e, 500) }),
                });
                // Kept until FeedHQ has it: a restart right after a send still reports it.
                saved.reports = sent_report.clone();
                save(&self.state_file, &saved);
            }
            for job in handed("starts") {
                let Some(id) = job.get("messageId").and_then(Value::as_str) else { continue };
                if done_starts.contains(id) || start_retry.get(id).is_some_and(|(_, at, _)| Instant::now() < *at) {
                    continue;
                }
                let title = job.get("title").and_then(Value::as_str).unwrap_or("");
                let prompt = job.get("prompt").and_then(Value::as_str).unwrap_or(title);
                let (api_key, team) = match start_billing(&job) {
                    Ok(paid) => paid,
                    Err(e) => {
                        done_starts.insert(id.to_string());
                        start_errors.push(json!({ "messageId": id, "error": e }));
                        continue;
                    }
                };
                let how = JobHow {
                    api_key,
                    team,
                    // A teammate's job never drives Chrome.
                    browser: !team && job.get("browser").and_then(Value::as_bool).unwrap_or(false),
                    mode: job.get("mode").and_then(Value::as_str).map(str::to_string),
                    kind: job.get("kind").and_then(Value::as_str).map(str::to_string),
                    model: job.get("model").and_then(Value::as_str).map(str::to_string),
                    folder: job.get("folder").and_then(Value::as_str).map(str::to_string),
                    thread: job.get("thread").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_string),
                    continue_prompt: job.get("continuePrompt").and_then(Value::as_str).filter(|t| !t.trim().is_empty()).map(str::to_string),
                };
                match self.engine.start_job(title, prompt, &how) {
                    Ok(chat) => {
                        done_starts.insert(id.to_string());
                        start_retry.remove(id);
                        if how.kind.as_deref() == Some("make") {
                            makes.push((id.to_string(), chat.clone(), Instant::now()));
                        }
                        started_report.push(json!({ "messageId": id, "jobRef": chat }));
                    }
                    Err(e) => {
                        let tries = start_retry.get(id).map_or(0, |(n, _, _)| *n) + 1;
                        eprintln!("texting: couldn't start {id} (try {tries}): {}", clip(&e, 300));
                        if e == NO_ANSWER {
                            // It may have begun after all: say so, without a chat to point to.
                            done_starts.insert(id.to_string());
                            start_retry.remove(id);
                            started_report.push(json!({ "messageId": id }));
                        } else if tries >= START_TRIES {
                            done_starts.insert(id.to_string());
                            start_retry.remove(id);
                            start_errors.push(json!({ "messageId": id, "error": clip(&e, 500) }));
                        } else {
                            start_retry.insert(id.to_string(), (tries, Instant::now() + START_RETRY, e.clone()));
                        }
                        // The first reason this time round is the one shown.
                        problem = problem.or(Some(e));
                    }
                }
            }
            // A make that ended (finished, or stopped at 25 minutes) may be
            // offered again under the same id: FeedHQ puts a stalled one back
            // in line once.
            makes.retain(|(id, chat, at)| {
                let over = at.elapsed() >= MAKE_LIMIT;
                if over {
                    eprintln!("texting: stopping {chat} after 25 minutes");
                    self.engine.stop_job(chat);
                }
                // (Not in its first half-minute: FeedHQ hears it started first.)
                let ended = over || (at.elapsed() > Duration::from_secs(30) && self.engine.job_running(chat) == Some(false));
                if ended {
                    done_starts.remove(id);
                }
                !ended
            });
            // A job still waiting to start says why until it starts or is given up.
            if problem.is_none() {
                problem = start_retry.values().next().map(|(_, _, e)| e.clone());
            }
            if problem.is_none() && tapbacks == Some("needs_accessibility") {
                problem = Some(ACCESSIBILITY.to_string());
            }
            last_problem = if enabled { problem.clone() } else { None };
            let handle_now = saved.handle.clone();
            let off = saved.off;
            self.set(|s| {
                s.enabled = enabled;
                s.handle = handle_now.clone();
                s.problem = if enabled { problem.clone() } else { None };
                s.here = here;
                s.elsewhere = elsewhere.clone();
                s.off = off;
            });
            // Report what was just sent straight away; otherwise wait,
            // looking at Messages every second for a new text to pass on.
            let wait = if !sent_report.is_empty() || !started_report.is_empty() || !start_errors.is_empty() || !tap_report.is_empty() {
                1
            } else if enabled {
                reply.get("nextPollSeconds").and_then(Value::as_u64).unwrap_or(DEFAULT_POLL).clamp(1, 300)
            } else {
                OFF_POLL
            };
            let watch = match (enabled, saved.after, &saved.handle) {
                (true, Some(after), Some(_)) => Some((saved.senders(), after)),
                _ => None,
            };
            self.nap_watching(Duration::from_secs(wait), watch);
        }
    }

    /// One outbound text: its words (when there are any), then each file in
    /// order. Ok only once every part went.
    fn send_out(&mut self, to: &str, text: &str, id: &str, files: &[(String, String)]) -> Result<(), String> {
        if files.is_empty() || !text.trim().is_empty() {
            self.messages.send(to, text)?;
        }
        if files.is_empty() {
            return Ok(());
        }
        let dir = self.files_dir.join(safe_name(id));
        prune_sent(&self.files_dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't save the files to send ({e})."))?;
        for (n, (url, name)) in files.iter().enumerate() {
            if !(url.starts_with("https://") || url.starts_with("http://127.0.0.1")) {
                return Err(format!("{name} isn't a link Billable can fetch."));
            }
            let path = dir.join(format!("{:02}-{}", n + 1, safe_name(name)));
            crate::attachments::download(url, &path)?;
            self.messages.send_file(to, &path)?;
        }
        Ok(())
    }

    fn set(&self, f: impl FnOnce(&mut TextStatus)) {
        if let Ok(mut s) = self.status.lock() {
            f(&mut s);
        }
    }

    /// Wait up to `d`, ending early when a new text from `senders` after
    /// row `after` is in Messages.
    fn nap_watching(&mut self, d: Duration, watch: Option<(Vec<String>, i64)>) {
        let Some((senders, after)) = watch else {
            self.nap(d);
            return;
        };
        let mut left = d;
        while !left.is_zero() && !self.stop.load(Ordering::SeqCst) {
            let step = left.min(WATCH);
            if self.nap(step) || self.stop.load(Ordering::SeqCst) {
                return;
            }
            left = left.saturating_sub(step);
            if self.messages.peek(&senders, after) {
                return;
            }
        }
    }

    /// Wait up to `d`; true when the wait was cut short by a poke.
    fn nap(&self, d: Duration) -> bool {
        let step = Duration::from_millis(100);
        let mut left = d;
        while !self.stop.load(Ordering::SeqCst) && !left.is_zero() {
            if self.poke.swap(false, Ordering::SeqCst) {
                return true;
            }
            let s = left.min(step);
            std::thread::sleep(s);
            left -= s;
        }
        false
    }
}

impl Saved {
    /// The handles to read texts from: FeedHQ's `handles` and `handle`.
    fn senders(&self) -> Vec<String> {
        let mut all = self.handles.clone();
        all.extend(self.handle.clone());
        all.extend(self.guests.iter().cloned());
        all
    }
}

/// The row to read after next. `top` is what the read says to carry on
/// from; it is never behind the mark, unless Messages' database started over
/// (a restore, a new user): then its rows are numbered from the start again,
/// and the mark moves back to its newest row. It used to stay where it was,
/// and nothing was read until the new numbers passed the old ones.
pub fn mark_after(after: Option<i64>, top: i64) -> i64 {
    match after {
        Some(mark) if top < mark => {
            eprintln!("texting: Messages' rows start over ({top} is below {mark}); reading from there");
            top
        }
        Some(mark) => top.max(mark),
        None => top,
    }
}

/// Run a command, but not for ever: Messages showing a sheet or an alert
/// can leave a script waiting, and nothing is read or sent while it does.
pub(crate) fn run_limited(cmd: &mut Command, limit: Duration) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let began = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output();
        }
        if began.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "Messages didn't answer in time"));
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// The longest a script that sends or reacts may take.
const SCRIPT_LIMIT: Duration = Duration::from_secs(20);

fn load(path: &Path) -> Saved {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save(path: &Path, saved: &Saved) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Written beside it, then moved into place: a crash mid-write can't leave half a file.
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::to_string(saved).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn device_name() -> Option<String> {
    let out = Command::new("/usr/sbin/scutil").args(["--get", "ComputerName"]).output().ok()?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !name.is_empty()).then(|| clip(&name, 120))
}

/// A handle as Messages stores it, made comparable: an email in lower case,
/// a phone number as its last ten digits.
pub fn handle_key(handle: &str) -> String {
    let h = handle.trim();
    if h.contains('@') {
        return h.to_lowercase();
    }
    let digits: String = h.chars().filter(char::is_ascii_digit).collect();
    digits[digits.len().saturating_sub(10)..].to_string()
}

/// The text of a message whose `text` column is empty: newer macOS keeps it
/// only in `attributedBody`, an archived NSAttributedString. The string
/// follows "NSString", a few marker bytes, and its length.
pub fn attributed_text(blob: &[u8]) -> Option<String> {
    let at = blob.windows(8).position(|w| w == b"NSString")? + 8;
    let rest = blob.get(at..)?;
    // Skip the class markers up to the '+' that starts the string.
    let plus = rest.iter().take(12).position(|b| *b == b'+')?;
    let rest = rest.get(plus + 1..)?;
    let (len, start) = match *rest.first()? {
        0x81 => (u16::from_le_bytes([*rest.get(1)?, *rest.get(2)?]) as usize, 3),
        0x82 => (u32::from_le_bytes([*rest.get(1)?, *rest.get(2)?, *rest.get(3)?, *rest.get(4)?]) as usize, 5),
        n => (n as usize, 1),
    };
    let bytes = rest.get(start..start + len)?;
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// Messages' own database on this Mac, read only, and AppleScript to send.
pub struct MacMessages {
    db: PathBuf,
    groups: bool,
    /// Rows whose picture is still arriving, and when each was first seen so.
    waiting: HashMap<i64, Instant>,
    /// The row of the text `send` just sent.
    last_sent: Option<i64>,
    /// Puts voice messages into words, on this Mac.
    ears: crate::voice::Ears,
}

impl MacMessages {
    pub fn new() -> MacMessages {
        let home = crate::util::home_dir().unwrap_or_default();
        MacMessages::at(home.join("Library/Messages/chat.db"))
    }

    pub fn at(db: PathBuf) -> MacMessages {
        MacMessages { db, groups: false, waiting: HashMap::new(), last_sent: None, ears: crate::voice::Ears::new() }
    }
}

impl Default for MacMessages {
    fn default() -> Self {
        Self::new()
    }
}

impl Messages for MacMessages {
    fn send_file(&mut self, handle: &str, path: &Path) -> Result<(), String> {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // Sent counts only once Messages has the file in a message of its
        // own: `send` returns fine even when it drops it.
        let mut why = format!("Messages didn't send {name}.");
        for _ in 0..2 {
            let top = top_row(&self.db).ok_or_else(|| FULL_DISK.to_string())?;
            osa_send_file(handle, path)?;
            let began = std::time::Instant::now();
            while began.elapsed() < FILE_LANDS {
                match file_landed(&self.db, top, &name) {
                    Some(Ok(())) => return Ok(()),
                    Some(Err(code)) => {
                        why = format!("Messages couldn't send {name} (error {code}).");
                        break;
                    }
                    None => std::thread::sleep(Duration::from_millis(500)),
                }
            }
        }
        Err(why)
    }

    fn tapback(&mut self, row: i64, kind: &str) -> Result<(), Tapback> {
        let key = tapback_key(kind).ok_or(Tapback::Unavailable)?;
        // A second try waits longer: the first one after a quiet spell can
        // beat Messages to the conversation (2026-12-19: "Thanks" got none,
        // the next "Thanks" got its heart).
        for (attempt, wait) in [(0u8, 900u64), (1, 2_000)] {
            let (guid, handle, top) = tapback_target(&self.db, row).ok_or(Tapback::Unavailable)?;
            if tapback_landed(&self.db, &guid, kind, 0) {
                return Ok(());
            }
            // Open that conversation, then Cmd-T and the tapback's number key.
            run_limited(Command::new("/usr/bin/open").arg(format!("imessage://{handle}")), SCRIPT_LIMIT).map_err(|_| Tapback::Unavailable)?;
            std::thread::sleep(Duration::from_millis(wait));
            // Looked at again just before the keys go: a text that arrived while the
            // conversation opened would take the reaction meant for this one.
            if tapback_target(&self.db, row).is_none() {
                return Err(Tapback::Unavailable);
            }
            // Escape first: an open menu or a selected bubble (left by a threaded
            // reply) would take Cmd-T, which otherwise goes on the newest text they sent.
            let script = [
                "on run argv",
                "tell application \"Messages\" to activate",
                "delay (item 2 of argv as number)",
                "tell application \"System Events\" to tell process \"Messages\"",
                "set frontmost to true",
                "key code 53",
                "delay 0.15",
                "keystroke \"t\" using command down",
                "delay (item 2 of argv as number)",
                "keystroke (item 1 of argv)",
                "end tell",
                "end run",
            ];
            let mut cmd = Command::new("/usr/bin/osascript");
            for line in script {
                cmd.arg("-e").arg(line);
            }
            let pause = if attempt == 0 { "0.5" } else { "0.9" };
            let out = run_limited(cmd.arg(key).arg(pause), SCRIPT_LIMIT).map_err(|_| Tapback::Unavailable)?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                if ["assistive access", "-1719", "-25211", "-1743", "Not authorized"].iter().any(|m| err.contains(m)) {
                    return Err(Tapback::NeedsAccessibility);
                }
                continue;
            }
            // Only "ok" once Messages has it.
            for _ in 0..20 {
                if tapback_landed(&self.db, &guid, kind, top) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            // A picker left open would swallow the next keystrokes.
            let _ = run_limited(Command::new("/usr/bin/osascript").arg("-e").arg("tell application \"System Events\" to tell process \"Messages\" to key code 53"), Duration::from_secs(5));
        }
        Err(Tapback::Unavailable)
    }

    fn reply(&mut self, row: i64, body: &str) -> Result<(), Tapback> {
        let target = reply_target(&self.db, row).ok_or(Tapback::Unavailable)?;
        run_limited(Command::new("/usr/bin/open").arg(format!("imessage://{}", target.handle)), SCRIPT_LIMIT).map_err(|_| Tapback::Unavailable)?;
        std::thread::sleep(Duration::from_millis(900));
        // Find their text in the conversation by its first words, open its menu
        // (what a right-click does), pick Reply, paste the words and send. The
        // words go in through the clipboard (kept and put back), never into the script.
        let script = [
            "on run argv",
            "set quote to item 1 of argv",
            "set body to item 2 of argv",
            "set saved to missing value",
            "try",
            "set saved to the clipboard",
            "end try",
            "tell application \"Messages\" to activate",
            "delay 0.4",
            "set found to false",
            "tell application \"System Events\" to tell process \"Messages\"",
            "set frontmost to true",
            "set bubbles to (every UI element of (entire contents of window 1) whose (description contains quote or value contains quote))",
            "if (count of bubbles) > 0 then",
            "set bubble to last item of bubbles",
            "perform action \"AXShowMenu\" of bubble",
            "delay 0.4",
            "try",
            "click (first menu item of menu 1 of bubble whose name starts with \"Reply\")",
            "set found to true",
            "on error",
            "key code 53",
            "end try",
            "end if",
            "if found then",
            "delay 0.4",
            "set the clipboard to body",
            "keystroke \"v\" using command down",
            "delay 0.2",
            "key code 36",
            "end if",
            "end tell",
            "if saved is not missing value then",
            "delay 0.3",
            "set the clipboard to saved",
            "end if",
            "if found then return \"sent\"",
            "return \"no bubble\"",
            "end run",
        ];
        let mut cmd = Command::new("/usr/bin/osascript");
        for line in script {
            cmd.arg("-e").arg(line);
        }
        // Cut off (a sheet or alert in Messages): the words may still have gone, so the
        // conversation is checked below either way.
        if let Ok(out) = run_limited(cmd.arg(&target.quote).arg(body), SCRIPT_LIMIT) {
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                if ["assistive access", "-1719", "-25211", "-1743", "Not authorized"].iter().any(|m| err.contains(m)) {
                    return Err(Tapback::NeedsAccessibility);
                }
            }
        }
        // Ok once anything from this Mac landed in that conversation since: a
        // reply that went unthreaded still went, and mustn't go twice. Given
        // twelve seconds: one that landed late was sent again as a plain text.
        for _ in 0..60 {
            if reply_landed(&self.db, target.chat, target.top) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(Tapback::Unavailable)
    }

    fn read(&mut self, handles: &[String], after: Option<i64>) -> Result<(Vec<Inbound>, i64), String> {
        if let Some(mark) = after {
            self.waiting.retain(|row, _| *row > mark);
        }
        let MacMessages { db, groups, waiting, ears, .. } = self;
        if !ears.on() {
            return read_chat_db_full(db, handles, after, true, *groups, Some(waiting));
        }
        if after.is_some() {
            ears.ask_once();
        }
        let mut hear = |path: &Path| ears.hear(path);
        read_chat_db_heard(db, handles, after, true, *groups, Some(waiting), Some(&mut hear))
    }

    fn edits(&mut self, handles: &[String], after: i64) -> Vec<Edit> {
        read_edits(&self.db, handles, after)
    }

    fn sent_row(&mut self) -> Option<i64> {
        self.last_sent.take()
    }

    fn row_error(&mut self, row: i64) -> Option<i64> {
        sent_error(&self.db, row)
    }

    fn peek(&mut self, handles: &[String], after: i64) -> bool {
        matches!(read_chat_db_opts(&self.db, handles, Some(after), false, self.groups), Ok((got, _)) if !got.is_empty())
    }

    fn set_groups(&mut self, on: bool) {
        self.groups = on;
    }

    fn send(&mut self, handle: &str, body: &str) -> Result<(), String> {
        // The text and handle go in as arguments, never into the script.
        // A group goes by its chat id; a person by their handle.
        let target = if is_chat_id(handle) { "send (item 1 of argv) to chat id (item 2 of argv)" } else { "send (item 1 of argv) to participant (item 2 of argv) of svc" };
        let script = [
            "on run argv",
            "tell application \"Messages\"",
            "set svc to 1st account whose service type = iMessage",
            target,
            "end tell",
            "end run",
        ];
        let mut cmd = Command::new("/usr/bin/osascript");
        for line in script {
            cmd.arg("-e").arg(line);
        }
        self.last_sent = None;
        let top = top_row(&self.db);
        let out = run_limited(cmd.arg(body).arg(handle), SCRIPT_LIMIT).map_err(|e| format!("Couldn't run Messages: {e}"))?;
        if out.status.success() {
            // "Sent" used to mean the script ran. Messages' own row is looked at too: an
            // error on it right away (iMessage signed out, no such address) is a failed
            // send, and the row is kept to catch a "Not Delivered" that shows up later.
            if let Some(top) = top {
                for _ in 0..12 {
                    if let Some((row, error)) = sent_after(&self.db, top) {
                        if error != 0 {
                            return Err(format!("Messages couldn't deliver it (error {error})."));
                        }
                        self.last_sent = Some(row);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr);
        Err(if err.contains("-1743") || err.contains("Not authorized") {
            "Billable isn't allowed to control Messages. Allow it in System Settings, Privacy & Security, Automation.".into()
        } else {
            format!("Messages couldn't send it: {}", clip(err.trim(), 300))
        })
    }
}

/// The newest text this Mac sent after row `after`: its row and Messages'
/// error on it (0 for none). None while there's no such row.
pub fn sent_after(db: &Path, after: i64) -> Option<(i64, i64)> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    conn.query_row(
        "SELECT ROWID, COALESCE(error, 0) FROM message WHERE ROWID > ?1 AND is_from_me = 1 AND COALESCE(associated_message_type, 0) = 0 ORDER BY ROWID DESC LIMIT 1",
        [after],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .ok()?
}

/// Messages' error on a text this Mac sent (row `row`), when it has one.
pub fn sent_error(db: &Path, row: i64) -> Option<i64> {
    use rusqlite::{Connection, OpenFlags};
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let error: i64 = conn.query_row("SELECT COALESCE(error, 0) FROM message WHERE ROWID = ?1 AND is_from_me = 1", [row], |r| r.get(0)).ok()?;
    (error != 0).then_some(error)
}

/// Seconds since 2001 (how chat.db counts) for a `date` value, which newer
/// macOS keeps in nanoseconds.
fn db_secs(date: i64) -> f64 {
    if date > 100_000_000_000 {
        date as f64 / 1e9
    } else {
        date as f64
    }
}

/// When Messages says row `row` was sent, as RFC 3339.
fn row_sent_at(conn: &rusqlite::Connection, row: i64) -> Option<String> {
    let date: i64 = conn.query_row("SELECT date FROM message WHERE ROWID = ?1", [row], |r| r.get(0)).ok()?;
    if date <= 0 {
        return None;
    }
    let at = chrono::DateTime::from_timestamp((db_secs(date) + 978_307_200.0) as i64, 0)?;
    Some(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// Texts from `handles` at or before row `after` that the person edited or
/// unsent in the last half hour (one-to-one only). Messages changes the row
/// in place, so these never show up as new rows. Empty on a macOS whose
/// Messages has no edits (before 13).
pub fn read_edits(db: &Path, handles: &[String], after: i64) -> Vec<Edit> {
    use rusqlite::{Connection, OpenFlags};
    let Ok(conn) = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else { return Vec::new() };
    let want: HashSet<String> = handles.iter().map(|h| handle_key(h)).filter(|k| !k.is_empty()).collect();
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0) - 978_307_200.0 - 30.0 * 60.0;
    let Ok(mut stmt) = conn.prepare(
        "SELECT m.ROWID, m.text, m.attributedBody, h.id, COALESCE(m.date_edited, 0), COALESCE(m.date_retracted, 0) FROM message m JOIN handle h ON h.ROWID = m.handle_id \
         WHERE m.ROWID <= ?1 AND m.ROWID > ?1 - 500 AND m.is_from_me = 0 AND (m.cache_roomnames IS NULL OR m.cache_roomnames = '') \
         AND COALESCE(m.associated_message_type, 0) = 0 AND (COALESCE(m.date_edited, 0) > 0 OR COALESCE(m.date_retracted, 0) > 0) \
         AND (CASE WHEN m.date > 100000000000 THEN m.date / 1000000000.0 ELSE m.date END) > ?2 ORDER BY m.ROWID LIMIT 20",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map(rusqlite::params![after, since], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<Vec<u8>>>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?))
    });
    let Ok(rows) = rows else { return Vec::new() };
    rows.flatten()
        .filter(|(_, _, _, from, _, _)| want.contains(&handle_key(from)))
        .filter_map(|(row, text, blob, from, edited, retracted)| {
            if retracted > 0 {
                return Some(Edit { row, body: String::new(), from, stamp: retracted });
            }
            let body = text.filter(|t| !t.trim().is_empty()).or_else(|| blob.as_deref().and_then(attributed_text)).unwrap_or_default();
            let body = body.replace('\u{fffc}', "").trim().to_string();
            // An edit with no words to show for it isn't told (nothing to act on).
            (!body.is_empty()).then_some(Edit { row, body, from, stamp: edited })
        })
        .collect()
}

/// What a tapback on row `row` needs from Messages' database: the text's
/// guid and sender, provided it is a text the person sent and still the
/// newest text they sent in that conversation (Messages' Cmd-T picker acts on
/// "the most recent incoming message", so this Mac's own answers after it
/// don't get in the way). Also the newest row id, to look for the tapback after.
pub fn tapback_target(db: &Path, row: i64) -> Option<(String, String, i64)> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let (guid, from_me, handle, chat): (String, i64, Option<String>, i64) = conn
        .query_row(
            "SELECT m.guid, m.is_from_me, h.id, j.chat_id FROM message m LEFT JOIN handle h ON h.ROWID = m.handle_id \
             JOIN chat_message_join j ON j.message_id = m.ROWID WHERE m.ROWID = ?1",
            [row],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .ok()??;
    let newest: Option<i64> = conn
        .query_row(
            "SELECT MAX(j.message_id) FROM chat_message_join j JOIN message m ON m.ROWID = j.message_id \
             WHERE j.chat_id = ?1 AND m.is_from_me = 0 AND COALESCE(m.associated_message_type, 0) = 0",
            [chat],
            |r| r.get(0),
        )
        .ok()?;
    let top: i64 = conn.query_row("SELECT COALESCE(MAX(ROWID), 0) FROM message", [], |r| r.get(0)).ok()?;
    let handle = handle.filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || "+@._-".contains(c)))?;
    // Never in a group: the picker would open the person's own conversation.
    let in_group: bool = conn
        .query_row("SELECT COALESCE(cache_roomnames, '') <> '' FROM message WHERE ROWID = ?1", [row], |r| r.get(0))
        .unwrap_or(false);
    (from_me == 0 && !in_group && newest == Some(row)).then_some((guid, handle, top))
}

/// What a threaded reply under row `row` needs: the person's handle, its
/// conversation, the first words of their text to find it on screen, and the
/// newest row id now. Only a text the person sent, in their own conversation
/// (never a group), with words to find it by.
pub struct ReplyTarget {
    pub handle: String,
    pub chat: i64,
    pub quote: String,
    pub top: i64,
}

#[allow(clippy::type_complexity)]
pub fn reply_target(db: &Path, row: i64) -> Option<ReplyTarget> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let (text, blob, from_me, handle, chat, rooms): (Option<String>, Option<Vec<u8>>, i64, Option<String>, i64, Option<String>) = conn
        .query_row(
            "SELECT m.text, m.attributedBody, m.is_from_me, h.id, j.chat_id, m.cache_roomnames FROM message m LEFT JOIN handle h ON h.ROWID = m.handle_id \
             JOIN chat_message_join j ON j.message_id = m.ROWID WHERE m.ROWID = ?1",
            [row],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()
        .ok()??;
    let top: i64 = conn.query_row("SELECT COALESCE(MAX(ROWID), 0) FROM message", [], |r| r.get(0)).ok()?;
    let handle = handle.filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || "+@._-".contains(c)))?;
    let words = text.filter(|t| !t.trim().is_empty()).or_else(|| blob.as_deref().and_then(attributed_text))?;
    let quote = reply_quote(&words)?;
    (from_me == 0 && rooms.unwrap_or_default().is_empty()).then_some(ReplyTarget { handle, chat, quote, top })
}

/// The first words of a text, to find its bubble by: up to 40 characters,
/// cut at a word, on one line. None when there's too little to go on.
pub fn reply_quote(text: &str) -> Option<String> {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let one = one.replace('"', "");
    if one.chars().count() < 4 {
        return None;
    }
    let mut out = String::new();
    for word in one.split(' ') {
        if !out.is_empty() && out.chars().count() + 1 + word.chars().count() > 40 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    Some(out.chars().take(40).collect())
}

/// Whether a text from this Mac reached conversation `chat` after row `after`.
pub fn reply_landed(db: &Path, chat: i64, after: i64) -> bool {
    use rusqlite::{Connection, OpenFlags};
    let Ok(conn) = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else { return false };
    conn.query_row(
        "SELECT COUNT(*) FROM message m JOIN chat_message_join j ON j.message_id = m.ROWID \
         WHERE m.ROWID > ?1 AND j.chat_id = ?2 AND m.is_from_me = 1 AND COALESCE(m.associated_message_type, 0) = 0",
        rusqlite::params![after, chat],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

/// Whether this Mac's tapback `kind` on the text `guid` is in Messages'
/// database after row `after`.
pub fn tapback_landed(db: &Path, guid: &str, kind: &str, after: i64) -> bool {
    use rusqlite::{Connection, OpenFlags};
    let Some(code) = tapback_key(kind).and_then(|k| k.parse::<i64>().ok()).map(|n| 1999 + n) else { return false };
    let Ok(conn) = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else { return false };
    conn.query_row(
        "SELECT COUNT(*) FROM message WHERE ROWID > ?1 AND is_from_me = 1 AND associated_message_type = ?2 \
         AND (associated_message_guid = ?3 OR associated_message_guid LIKE '%/' || ?3)",
        rusqlite::params![after, code, guid],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

/// How long a sent file has to show up in Messages' database.
const FILE_LANDS: Duration = Duration::from_secs(20);

fn osa_send_file(handle: &str, path: &Path) -> Result<(), String> {
    // The path and handle go in as arguments, never into the script.
    let script = [
        "on run argv",
        "set f to POSIX file (item 1 of argv)",
        "tell application \"Messages\"",
        "set svc to 1st account whose service type = iMessage",
        if is_chat_id(handle) { "send f to chat id (item 2 of argv)" } else { "send f to participant (item 2 of argv) of svc" },
        "end tell",
        "end run",
    ];
    let mut cmd = Command::new("/usr/bin/osascript");
    for line in script {
        cmd.arg("-e").arg(line);
    }
    let out = cmd.arg(path).arg(handle).output().map_err(|e| format!("Couldn't run Messages: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    Err(if err.contains("-1743") || err.contains("Not authorized") {
        "Billable isn't allowed to control Messages. Allow it in System Settings, Privacy & Security, Automation.".into()
    } else {
        format!("Messages couldn't send the file: {}", clip(err.trim(), 300))
    })
}

/// The newest message row in Messages' database.
pub fn top_row(db: &Path) -> Option<i64> {
    use rusqlite::{Connection, OpenFlags};
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    conn.query_row("SELECT COALESCE(MAX(ROWID), 0) FROM message", [], |r| r.get(0)).ok()
}

/// Whether a file called `name` went out from this Mac after row `after`
/// (or, since Messages may rename a file such as a contact card, any file
/// this Mac sent after it: files go one at a time, `after` taken just before):
/// None while there's no such message yet, Err with Messages' error code
/// when it failed (the message's error, or a failed transfer).
pub fn file_landed(db: &Path, after: i64, name: &str) -> Option<Result<(), i64>> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let (error, state): (i64, i64) = conn
        .query_row(
            "SELECT COALESCE(m.error, 0), COALESCE(a.transfer_state, 0) FROM message m \
             JOIN message_attachment_join j ON j.message_id = m.ROWID JOIN attachment a ON a.ROWID = j.attachment_id \
             WHERE m.ROWID > ?1 AND m.is_from_me = 1 ORDER BY (a.transfer_name = ?2) DESC, m.ROWID DESC LIMIT 1",
            rusqlite::params![after, name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()??;
    Some(if error != 0 {
        Err(error)
    } else if state == 6 {
        Err(-6)
    } else {
        Ok(())
    })
}

pub fn read_chat_db(db: &Path, handles: &[String], after: Option<i64>) -> Result<(Vec<Inbound>, i64), String> {
    read_chat_db_with(db, handles, after, true)
}

/// A file attached to a message row, as chat.db has it.
struct RowFile {
    path: Option<PathBuf>,
    mime: String,
    name: String,
    /// The transfer is finished (transfer_state 5) and the file is there.
    ready: bool,
}

fn row_files(conn: &rusqlite::Connection, row: i64) -> Vec<RowFile> {
    let home = crate::util::home_dir().unwrap_or_default();
    let Ok(mut stmt) = conn.prepare(
        "SELECT a.filename, a.mime_type, a.transfer_name, a.transfer_state FROM message_attachment_join j \
         JOIN attachment a ON a.ROWID = j.attachment_id WHERE j.message_id = ?1 ORDER BY a.ROWID",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map([row], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<i64>>(3)?)));
    let Ok(rows) = rows else { return Vec::new() };
    rows.flatten()
        .map(|(file, mime, name, state)| {
            let path = file.filter(|f| !f.is_empty()).map(|f| match f.strip_prefix("~/") {
                Some(rest) => home.join(rest),
                None => PathBuf::from(f),
            });
            let name = name.or_else(|| path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
            let mime = mime.filter(|m| !m.is_empty()).unwrap_or_else(|| mime_of(&name).to_string());
            let ready = state.is_none_or(|s| s == 5) && path.as_ref().is_some_and(|p| p.is_file());
            RowFile { path, mime, name, ready }
        })
        // A link's preview isn't something they sent.
        .filter(|f| !f.name.ends_with(".pluginPayloadAttachment"))
        .collect()
}

/// What to call a file that can't be passed on, for FeedHQ's `skipped`.
fn skipped_kind(f: &RowFile) -> &'static str {
    let name = f.name.to_ascii_lowercase();
    if f.mime == "application/pdf" {
        "pdf"
    } else if f.mime.starts_with("image/") {
        "image"
    } else if f.mime.starts_with("video/") || name.ends_with(".mov") || name.ends_with(".mp4") {
        "video"
    } else if f.mime.starts_with("audio/") || name.ends_with(".caf") || name.ends_with(".m4a") || name.ends_with(".amr") {
        "audio"
    } else if name.ends_with(".vcf") || f.mime.contains("vcard") {
        "contact"
    } else if name.ends_with(".loc.vcf") || f.mime.contains("vlocation") {
        "location"
    } else {
        "file"
    }
}

/// Pictures and PDFs only (no video, audio or contact cards).
fn wanted(mime: &str) -> bool {
    mime.starts_with("image/") || mime == "application/pdf"
}

fn mime_of(name: &str) -> &'static str {
    match name.rsplit('.').next().map(str::to_ascii_lowercase).as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("heic") => "image/heic",
        Some("heif") => "image/heif",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// How long ago row `row` arrived, in seconds (chat.db counts from 2001,
/// in nanoseconds on newer macOS). None when unknown.
fn row_age(conn: &rusqlite::Connection, row: i64) -> Option<f64> {
    let date: i64 = conn.query_row("SELECT date FROM message WHERE ROWID = ?1", [row], |r| r.get(0)).ok()?;
    let secs = if date > 100_000_000_000 { date as f64 / 1e9 } else { date as f64 };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64() - 978_307_200.0;
    Some(now - secs)
}

/// A file ready for FeedHQ: a picture as a JPEG at most 1600 px on its long
/// side (quality 80, smaller if it's still too big), a PDF as it is. None
/// when it can't be made small enough or isn't a kind FeedHQ takes.
fn prepare_file(f: &RowFile) -> Option<InboundFile> {
    use base64::Engine as _;
    let path = f.path.as_ref()?;
    let (media_type, bytes) = if f.mime == "application/pdf" {
        ("application/pdf".to_string(), std::fs::read(path).ok()?)
    } else {
        ("image/jpeg".to_string(), shrink_image(path)?)
    };
    (bytes.len() <= FILE_BYTES).then(|| InboundFile { media_type, data: base64::engine::general_purpose::STANDARD.encode(bytes) })
}

/// The picture at `path` as a JPEG small enough for FeedHQ, through macOS's
/// own `sips` (which also reads HEIC).
fn shrink_image(path: &Path) -> Option<Vec<u8>> {
    let dir = std::env::temp_dir().join(format!("billable-texts-in-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let out = dir.join("picture.jpg");
    for (size, quality) in [(1600, 80), (1200, 65), (900, 55)] {
        let _ = std::fs::remove_file(&out);
        let ok = Command::new("/usr/bin/sips")
            .args(["-s", "format", "jpeg", "-s", "formatOptions", &quality.to_string(), "--resampleHeightWidthMax", &size.to_string()])
            .arg(path)
            .arg("--out")
            .arg(&out)
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            return None;
        }
        let bytes = std::fs::read(&out).ok()?;
        if bytes.len() <= 1_000_000 || size == 900 {
            let _ = std::fs::remove_file(&out);
            return (bytes.len() <= FILE_BYTES).then_some(bytes);
        }
    }
    None
}

/// `read_chat_db`, and with `files` the pictures and PDFs made ready too
/// (without, a text that has any counts as new, for a quick look).
pub fn read_chat_db_with(db: &Path, handles: &[String], after: Option<i64>, files: bool) -> Result<(Vec<Inbound>, i64), String> {
    read_chat_db_opts(db, handles, after, files, false)
}

/// The group chat a row was said in, from Messages' chat tables: its chat
/// id, name and the handles in it. None when it can't be found.
fn row_chat(conn: &rusqlite::Connection, row: i64) -> Option<InChat> {
    use rusqlite::OptionalExtension;
    let (rowid, id, name): (i64, String, Option<String>) = conn
        .query_row(
            "SELECT c.ROWID, c.guid, c.display_name FROM chat_message_join j JOIN chat c ON c.ROWID = j.chat_id WHERE j.message_id = ?1 LIMIT 1",
            [row],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()??;
    if !is_chat_id(&id) {
        return None;
    }
    let mut people = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT h.id FROM chat_handle_join ch JOIN handle h ON h.ROWID = ch.handle_id WHERE ch.chat_id = ?1 LIMIT 30") {
        if let Ok(rows) = stmt.query_map([rowid], |r| r.get::<_, String>(0)) {
            people = rows.flatten().collect();
        }
    }
    Some(InChat { id, name: name.unwrap_or_default().trim().to_string(), people })
}

/// `read_chat_db_with`, and with `groups` texts the same people sent in
/// group chats too, each with its chat (words only: a group's pictures stay
/// in Messages).
pub fn read_chat_db_opts(db: &Path, handles: &[String], after: Option<i64>, files: bool, groups: bool) -> Result<(Vec<Inbound>, i64), String> {
    read_chat_db_full(db, handles, after, files, groups, None)
}

/// `read_chat_db_opts`, and with `waiting` a file still arriving is given
/// `FILE_WAIT_SECS` from when this Mac first saw it (not from when the text
/// was sent: after the Mac was offline every row looks old, and the text
/// went without its picture).
///
/// A text whose file is still arriving holds back that person's later texts
/// only. Other people's texts (words only) after it are passed on now, from
/// beyond the mark; the caller keeps their rows so they aren't sent twice.
pub fn read_chat_db_full(db: &Path, handles: &[String], after: Option<i64>, files: bool, groups: bool, waiting: Option<&mut HashMap<i64, Instant>>) -> Result<(Vec<Inbound>, i64), String> {
    read_chat_db_heard(db, handles, after, files, groups, waiting, None)
}

/// What puts a voice message's recording into words (see `voice`).
pub type Hear<'a> = &'a mut dyn FnMut(&Path) -> crate::voice::Heard;

/// `read_chat_db_full`, and with `hear` a voice message comes as its words:
/// Apple's own transcript when Messages has one, otherwise what `hear`
/// makes of the recording. The words go in the text's body, marked `voice`.
/// One that can't be put into words is still `skipped` as audio, with why.
/// Without `hear` every voice message is skipped as unsupported.
pub fn read_chat_db_heard(db: &Path, handles: &[String], after: Option<i64>, files: bool, groups: bool, mut waiting: Option<&mut HashMap<i64, Instant>>, mut hear: Option<Hear<'_>>) -> Result<(Vec<Inbound>, i64), String> {
    use rusqlite::{Connection, OpenFlags};
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(|_| FULL_DISK.to_string())?;
    let top: i64 = conn.query_row("SELECT COALESCE(MAX(ROWID), 0) FROM message", [], |r| r.get(0)).map_err(|e| {
        let e = e.to_string();
        if e.contains("authorization") || e.contains("unable to open") || e.contains("not authorized") {
            FULL_DISK.to_string()
        } else {
            format!("Billable couldn't read Messages: {e}")
        }
    })?;
    let Some(after) = after else { return Ok((Vec::new(), top)) };
    let want: std::collections::HashSet<String> = handles.iter().map(|h| handle_key(h)).filter(|k| !k.is_empty()).collect();
    // Texts the people sent (not this Mac's own): one-to-one, and in
    // groups only when FeedHQ reads them. Reactions and edits aren't texts.
    let mut stmt = conn
        .prepare(
            "SELECT m.ROWID, m.text, m.attributedBody, h.id, COALESCE(m.cache_roomnames, '') FROM message m JOIN handle h ON h.ROWID = m.handle_id \
             WHERE m.ROWID > ?1 AND m.is_from_me = 0 AND (?2 = 1 OR m.cache_roomnames IS NULL OR m.cache_roomnames = '') \
             ORDER BY m.ROWID LIMIT 200",
        )
        .map_err(|e| format!("Billable couldn't read Messages: {e}"))?;
    let rows = stmt
        .query_map(rusqlite::params![after, groups as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<Vec<u8>>>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)))
        .map_err(|e| format!("Billable couldn't read Messages: {e}"))?;
    let mut out = Vec::new();
    let mut last = after;
    let mut read = 0;
    let mut batch = 0usize;
    // A row whose file is still arriving, or that would make this check-in
    // too big: stop before it, and carry on from there next time.
    let mut stop_before: Option<i64> = None;
    // People whose text is waiting for its file: their later texts wait too, in order.
    let mut held: HashSet<String> = HashSet::new();
    for row in rows.flatten() {
        let (id, text, blob, from, room) = row;
        read += 1;
        if !want.contains(&handle_key(&from)) {
            last = last.max(id);
            continue;
        }
        let body = text.filter(|t| !t.trim().is_empty()).or_else(|| blob.as_deref().and_then(attributed_text)).unwrap_or_default();
        let mut body = body.replace('\u{fffc}', "").trim().to_string();
        if stop_before.is_some() {
            // Beyond a text that's waiting for its file: someone else's plain words go
            // now; anything with a file, in a group, or from the same person waits.
            if room.is_empty() && !body.is_empty() && !held.contains(&handle_key(&from)) && row_files(&conn, id).is_empty() {
                let sent_at = row_sent_at(&conn, id);
                out.push(Inbound { row: id, body, from, sent_at, ..Default::default() });
            } else {
                held.insert(handle_key(&from));
            }
            continue;
        }
        if !room.is_empty() {
            // A group text: its words and its chat, or nothing. A tapback
            // ("Loved “FeedHQ …”") isn't a text, so it never wakes FeedHQ.
            last = last.max(id);
            let reaction: i64 = conn.query_row("SELECT COALESCE(associated_message_type, 0) FROM message WHERE ROWID = ?1", [id], |r| r.get(0)).unwrap_or(0);
            if reaction != 0 {
                continue;
            }
            if let (false, Some(chat)) = (body.is_empty(), row_chat(&conn, id)) {
                let sent_at = row_sent_at(&conn, id);
                out.push(Inbound { row: id, body, from, chat: Some(chat), sent_at, ..Default::default() });
            }
            continue;
        }
        let all = row_files(&conn, id);
        if !files {
            last = last.max(id);
            if !body.is_empty() || !all.is_empty() {
                out.push(Inbound { row: id, body, from, ..Default::default() });
            }
            continue;
        }
        // A voice message that can be put into words is waited for like a picture.
        let listening = hear.is_some();
        let arriving = all.iter().any(|f| (wanted(&f.mime) || (listening && skipped_kind(f) == "audio")) && !f.ready);
        let still_time = match waiting.as_deref_mut() {
            Some(seen) => seen.entry(id).or_insert_with(Instant::now).elapsed().as_secs_f64() < FILE_WAIT_SECS,
            None => row_age(&conn, id).is_none_or(|age| age < FILE_WAIT_SECS),
        };
        if arriving && still_time {
            stop_before = Some(id);
            held.insert(handle_key(&from));
            continue;
        }
        // What can't go to FeedHQ is named, so it can say so: a video or voice memo,
        // a PDF or picture too big, the files past what one text carries.
        let mut skipped: Vec<(String, String)> = Vec::new();
        let mut made: Vec<InboundFile> = Vec::new();
        let mut size = 0usize;
        // Apple's own transcript, when Messages has put one on the text.
        let mut apples = blob.as_deref().and_then(crate::voice::apple_transcript);
        let mut spoken: Vec<String> = Vec::new();
        for f in &all {
            if let (true, "audio", Some(hear), Some(path)) = (f.ready, skipped_kind(f), hear.as_deref_mut(), f.path.as_deref()) {
                let heard = match apples.take() {
                    Some(words) => crate::voice::Heard::Words(words),
                    None => hear(path),
                };
                match heard {
                    crate::voice::Heard::Words(words) => spoken.push(words),
                    other => skipped.push(("audio".to_string(), other.why().to_string())),
                }
                continue;
            }
            if !wanted(&f.mime) || !f.ready {
                skipped.push((skipped_kind(f).to_string(), "unsupported".to_string()));
                continue;
            }
            match prepare_file(f) {
                Some(file) if made.len() < FILES_PER_TEXT && size + file.data.len() <= TEXT_BASE64 => {
                    size += file.data.len();
                    made.push(file);
                }
                Some(_) => skipped.push((skipped_kind(f).to_string(), "over_limit".to_string())),
                None => skipped.push((skipped_kind(f).to_string(), "too_big".to_string())),
            }
        }
        if batch > 0 && batch + size > BATCH_BASE64 {
            stop_before = Some(id);
            break;
        }
        batch += size;
        last = last.max(id);
        // What was said goes after anything typed with it, as the text's words.
        let voice = !spoken.is_empty();
        for words in spoken {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&words);
        }
        if !body.is_empty() || !made.is_empty() || !skipped.is_empty() {
            let sent_at = row_sent_at(&conn, id);
            out.push(Inbound { row: id, body, from, files: made, chat: None, sent_at, skipped, voice });
        }
    }
    let newest = match stop_before {
        Some(id) => id - 1,
        // With 200 rows read, the next check carries on from the last one.
        None if read == 200 => last,
        None => top,
    };
    Ok((out, newest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_says_how_its_paid_or_doesnt_run() {
        let key = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz";
        // The owner's own: his signed-in Claude Code.
        assert_eq!(start_billing(&json!({"billing":"subscription"})), Ok((None, false)));
        // On the API: the key, never the subscription.
        assert_eq!(start_billing(&json!({"billing":"api","apiKey":key})), Ok((Some(key.to_string()), false)));
        assert_eq!(start_billing(&json!({"billing":"api","apiKey":key,"team":true})), Ok((Some(key.to_string()), true)));
        // A teammate's job can never be on the subscription, whatever it says.
        assert_eq!(start_billing(&json!({"billing":"subscription","apiKey":key,"team":true})), Ok((Some(key.to_string()), true)));
        assert!(start_billing(&json!({"billing":"subscription","team":true})).is_err());
        // No key, a bad key, or no billing at all: refused.
        assert!(start_billing(&json!({"billing":"api"})).is_err());
        assert!(start_billing(&json!({"billing":"api","apiKey":"sk-ant-x"})).is_err());
        assert!(start_billing(&json!({"billing":"api","apiKey":"not a key at all, nope"})).is_err());
        assert!(start_billing(&json!({})).is_err());
        assert!(start_billing(&json!({"billing":"free"})).is_err());
    }
    use crate::http::{read_request, write_response};
    use std::{io::BufReader, net::TcpListener, time::Instant};

    #[test]
    fn handles_compare_by_number_or_email() {
        assert_eq!(handle_key("+1 (555) 123-4567"), "5551234567");
        assert_eq!(handle_key("+15551234567"), handle_key("555.123.4567"));
        assert_eq!(handle_key(" Todd@Example.com "), "todd@example.com");
    }

    #[test]
    fn reads_attributed_bodies() {
        let mut blob = b"\x04\x0bstreamtyped\x81\xe8\x03\x84\x01@\x84\x84\x84\x12NSAttributedString\x00\x84\x84\x08NSObject\x00\x85\x92\x84\x84\x84\x08NSString\x01\x94\x84\x01+".to_vec();
        blob.push(3);
        blob.extend_from_slice(b"YES\x86\x84");
        assert_eq!(attributed_text(&blob).as_deref(), Some("YES"));
        let long = "a".repeat(300);
        let mut blob = b"xxNSString\x01\x94\x84\x01+\x81".to_vec();
        blob.extend_from_slice(&(300u16).to_le_bytes());
        blob.extend_from_slice(long.as_bytes());
        assert_eq!(attributed_text(&blob), Some(long));
        assert_eq!(attributed_text(b"nothing here"), None);
    }

    fn hs(list: &[&str]) -> Vec<String> {
        list.iter().map(|h| h.to_string()).collect()
    }

    fn chat_db(dir: &Path) -> PathBuf {
        let path = dir.join("chat.db");
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT);
             CREATE TABLE message (ROWID INTEGER PRIMARY KEY, text TEXT, attributedBody BLOB, handle_id INTEGER, is_from_me INTEGER, cache_roomnames TEXT);
             INSERT INTO handle VALUES (1, '+15551234567'), (2, '+15559999999');
             INSERT INTO message VALUES (1, 'old one', NULL, 1, 0, NULL);",
        )
        .unwrap();
        path
    }

    fn add(db: &Path, sql: &str) {
        rusqlite::Connection::open(db).unwrap().execute_batch(sql).unwrap();
    }

    #[test]
    fn a_sent_file_counts_once_messages_has_it() {
        let dir = std::env::temp_dir().join(format!("billable-texting-landed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("chat.db");
        add(&db, "CREATE TABLE message (ROWID INTEGER PRIMARY KEY, is_from_me INTEGER, error INTEGER);
                  CREATE TABLE attachment (ROWID INTEGER PRIMARY KEY, transfer_name TEXT, transfer_state INTEGER);
                  CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
                  INSERT INTO message VALUES (1, 1, 0); INSERT INTO attachment VALUES (1, '01-01.png', 5);
                  INSERT INTO message_attachment_join VALUES (1, 1);");
        let top = top_row(&db).unwrap();
        assert_eq!(top, 1);
        // An older send of the same name doesn't count.
        assert_eq!(file_landed(&db, top, "01-01.png"), None);
        // Messages took it (still uploading is fine).
        add(&db, "INSERT INTO message VALUES (2, 1, 0); INSERT INTO attachment VALUES (2, '01-01.png', 1);
                  INSERT INTO message_attachment_join VALUES (2, 2);");
        assert_eq!(file_landed(&db, top, "01-01.png"), Some(Ok(())));
        // A file from the person isn't ours.
        let top = top_row(&db).unwrap();
        add(&db, "INSERT INTO message VALUES (3, 0, 0); INSERT INTO attachment VALUES (3, '02-x.png', 5);
                  INSERT INTO message_attachment_join VALUES (3, 3);");
        assert_eq!(file_landed(&db, top, "02-x.png"), None);
        // Messages renamed it (a contact card): still ours.
        let top = top_row(&db).unwrap();
        add(&db, "INSERT INTO message VALUES (6, 1, 0); INSERT INTO attachment VALUES (6, 'FeedHQ.vcf', 5);
                  INSERT INTO message_attachment_join VALUES (6, 6);");
        assert_eq!(file_landed(&db, top, "01-FeedHQ.vcf"), Some(Ok(())));
        // Failed: the message's error, or a failed transfer.
        let top = top_row(&db).unwrap();
        add(&db, "INSERT INTO message VALUES (7, 1, 22); INSERT INTO attachment VALUES (7, '03-y.png', 0);
                  INSERT INTO message_attachment_join VALUES (7, 7);");
        assert_eq!(file_landed(&db, top, "03-y.png"), Some(Err(22)));
        let top = top_row(&db).unwrap();
        add(&db, "INSERT INTO message VALUES (8, 1, 0); INSERT INTO attachment VALUES (8, '04-z.pdf', 6);
                  INSERT INTO message_attachment_join VALUES (8, 8);");
        assert_eq!(file_landed(&db, top, "04-z.pdf"), Some(Err(-6)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_only_the_persons_new_texts() {
        let dir = std::env::temp_dir().join(format!("billable-texting-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = chat_db(&dir);
        // First look: nothing read, only where Messages is now.
        assert_eq!(read_chat_db(&db, &hs(&["555-123-4567"]), None).unwrap(), (vec![], 1));
        add(
            &db,
            "INSERT INTO message VALUES (2, 'YES', NULL, 1, 0, NULL);
             INSERT INTO message VALUES (3, 'from someone else', NULL, 2, 0, NULL);
             INSERT INTO message VALUES (4, 'sent by this Mac', NULL, 1, 1, NULL);
             INSERT INTO message VALUES (5, 'in a group', NULL, 1, 0, 'chat123');
             INSERT INTO message VALUES (6, '  START  ', NULL, 1, 0, '');",
        );
        let (got, top) = read_chat_db(&db, &hs(&["+1 555 123 4567"]), Some(1)).unwrap();
        assert_eq!(got, vec![Inbound { row: 2, body: "YES".into(), from: "+15551234567".into(), files: vec![], chat: None, ..Default::default() }, Inbound { row: 6, body: "START".into(), from: "+15551234567".into(), files: vec![], chat: None, ..Default::default() }]);
        assert_eq!(top, 6);
        assert!(read_chat_db(&db, &hs(&["+15551234567"]), Some(6)).unwrap().0.is_empty());
        // Texts from the person's Apple ID email count too, once FeedHQ
        // lists it in `handles`.
        add(
            &db,
            "INSERT INTO handle VALUES (3, 'Todd@iCloud.com');
             INSERT INTO message VALUES (7, 'from my email', NULL, 3, 0, NULL);",
        );
        assert!(read_chat_db(&db, &hs(&["+15551234567"]), Some(6)).unwrap().0.is_empty());
        let (got, _) = read_chat_db(&db, &hs(&["5551234567", "todd@icloud.com"]), Some(6)).unwrap();
        assert_eq!(got, vec![Inbound { row: 7, body: "from my email".into(), from: "Todd@iCloud.com".into(), files: vec![], chat: None, ..Default::default() }]);
        assert!(read_chat_db(&db, &[], Some(0)).unwrap().0.is_empty());
        assert_eq!(read_chat_db(&dir.join("missing/chat.db"), &hs(&["x"]), None).unwrap_err(), FULL_DISK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_pictures_and_pdfs_with_texts() {
        use base64::Engine as _;
        let dir = std::env::temp_dir().join(format!("billable-texting-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("chat.db");
        let pdf = dir.join("menu.pdf");
        std::fs::write(&pdf, b"%PDF-1.4 tiny").unwrap();
        std::fs::write(dir.join("big.pdf"), vec![b'x'; FILE_BYTES + 1]).unwrap();
        let now = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 978_307_200) as i64 * 1_000_000_000;
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(&format!(
            "CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT);
             CREATE TABLE message (ROWID INTEGER PRIMARY KEY, text TEXT, attributedBody BLOB, handle_id INTEGER, is_from_me INTEGER, cache_roomnames TEXT, date INTEGER);
             CREATE TABLE attachment (ROWID INTEGER PRIMARY KEY, filename TEXT, mime_type TEXT, transfer_name TEXT, transfer_state INTEGER);
             CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
             INSERT INTO handle VALUES (1, '+15551234567');
             INSERT INTO message VALUES (1, char(65532), NULL, 1, 0, NULL, {now});
             INSERT INTO attachment VALUES (1, '{pdf}', 'application/pdf', 'menu.pdf', 5);
             INSERT INTO attachment VALUES (2, '{dir}/clip.mov', 'video/quicktime', 'clip.mov', 5);
             INSERT INTO attachment VALUES (3, '{dir}/big.pdf', 'application/pdf', 'big.pdf', 5);
             INSERT INTO message_attachment_join VALUES (1, 1), (1, 2), (1, 3);
             INSERT INTO message VALUES (2, 'and this', NULL, 1, 0, NULL, {now});
             INSERT INTO attachment VALUES (4, '{dir}/later.pdf', 'application/pdf', 'later.pdf', 1);
             INSERT INTO message_attachment_join VALUES (2, 4);",
            pdf = pdf.display(),
            dir = dir.display(),
        ))
        .unwrap();
        let hs = vec!["+15551234567".to_string()];
        // A picture-only text keeps an empty body; video and the too-big PDF
        // are left out; the text whose file is still arriving waits.
        let (got, newest) = read_chat_db(&db, &hs, Some(0)).unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 tiny");
        // The video and the too-big PDF are named, so the person can be told.
        let skipped = vec![("video".to_string(), "unsupported".to_string()), ("pdf".to_string(), "too_big".to_string())];
        let sent_at = got[0].sent_at.clone();
        assert!(sent_at.as_deref().is_some_and(|s| s.ends_with('Z') && s.len() == 20), "{sent_at:?}");
        assert_eq!(got, vec![Inbound { row: 1, body: String::new(), from: "+15551234567".into(), files: vec![InboundFile { media_type: "application/pdf".into(), data }], chat: None, sent_at, skipped, voice: false }]);
        assert_eq!(newest, 1);
        // A quick look still sees it, without making files.
        assert!(read_chat_db_with(&db, &hs, Some(1), false).unwrap().0.len() == 1);
        // Once it has arrived, it goes.
        std::fs::write(dir.join("later.pdf"), b"%PDF later").unwrap();
        c.execute_batch("UPDATE attachment SET transfer_state = 5 WHERE ROWID = 4;").unwrap();
        let (got, _) = read_chat_db(&db, &hs, Some(1)).unwrap();
        assert_eq!((got[0].row, got[0].body.as_str(), got[0].files.len()), (2, "and this", 1));
        // A file that never arrives holds its text only a minute.
        c.execute_batch(&format!(
            "INSERT INTO message VALUES (3, 'stuck', NULL, 1, 0, NULL, {old});
             INSERT INTO attachment VALUES (5, '{dir}/gone.pdf', 'application/pdf', 'gone.pdf', 1);
             INSERT INTO message_attachment_join VALUES (3, 5);",
            old = now - 120_000_000_000,
            dir = dir.display(),
        ))
        .unwrap();
        let (got, _) = read_chat_db(&db, &hs, Some(2)).unwrap();
        assert_eq!((got[0].body.as_str(), got[0].files.len()), ("stuck", 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_voice_message_comes_as_its_words() {
        use crate::voice::Heard;
        let dir = std::env::temp_dir().join(format!("billable-texting-voice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("chat.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        let now = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 - 978_307_200) * 1_000_000_000;
        for name in ["one.caf", "two.caf", "three.caf", "four.caf", "memo.m4a"] {
            std::fs::write(dir.join(name), b"sound").unwrap();
        }
        c.execute_batch(&format!(
            "CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT);
             CREATE TABLE message (ROWID INTEGER PRIMARY KEY, text TEXT, attributedBody BLOB, handle_id INTEGER, is_from_me INTEGER, cache_roomnames TEXT, date INTEGER);
             CREATE TABLE attachment (ROWID INTEGER PRIMARY KEY, filename TEXT, mime_type TEXT, transfer_name TEXT, transfer_state INTEGER);
             CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
             INSERT INTO handle VALUES (1, '+15551234567');
             INSERT INTO message VALUES (1, char(65532), NULL, 1, 0, NULL, {now});
             INSERT INTO attachment VALUES (1, '{dir}/one.caf', NULL, 'Audio Message.caf', 5);
             INSERT INTO message_attachment_join VALUES (1, 1);
             INSERT INTO message VALUES (2, char(65532), NULL, 1, 0, NULL, {now});
             INSERT INTO attachment VALUES (2, '{dir}/two.caf', 'audio/x-caf', 'Audio Message.caf', 5);
             INSERT INTO message_attachment_join VALUES (2, 2);
             INSERT INTO message VALUES (3, 'Notes from the call', NULL, 1, 0, NULL, {now});
             INSERT INTO attachment VALUES (3, '{dir}/memo.m4a', 'audio/x-m4a', 'memo.m4a', 5);
             INSERT INTO message_attachment_join VALUES (3, 3);
             INSERT INTO message VALUES (4, NULL, ?1, 1, 0, NULL, {now});
             INSERT INTO attachment VALUES (4, '{dir}/three.caf', NULL, 'Audio Message.caf', 5);
             INSERT INTO message_attachment_join VALUES (4, 4);
             INSERT INTO message VALUES (5, char(65532), NULL, 1, 0, NULL, {now});
             INSERT INTO attachment VALUES (5, '{dir}/four.caf', NULL, 'Audio Message.caf', 1);
             INSERT INTO message_attachment_join VALUES (5, 5);",
            dir = dir.display(),
        ).replace("?1", "x'040b73747265616d7479706564848408 4e53537472696e67 0194840 12b03efbfbc86 9284969614 494d417564696f5472616e736372697074696f6e 8692849696 0e 5468697320697320612074657374 86'".replace(' ', "").as_str()))
        .unwrap();
        let hs = vec!["+15551234567".to_string()];
        let mut asked: Vec<String> = Vec::new();
        let mut hear = |path: &Path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            asked.push(name.clone());
            match name.as_str() {
                "one.caf" => Heard::Words("Move the shoot to Thursday at ten.".into()),
                "two.caf" => Heard::NotAllowed,
                "memo.m4a" => Heard::Words("They want two reels and a story.".into()),
                _ => Heard::Nothing,
            }
        };
        let (got, newest) = read_chat_db_heard(&db, &hs, Some(0), true, false, None, Some(&mut hear)).unwrap();
        let brief: Vec<(i64, &str, bool, Vec<(&str, &str)>)> = got.iter().map(|m| (m.row, m.body.as_str(), m.voice, m.skipped.iter().map(|(k, w)| (k.as_str(), w.as_str())).collect())).collect();
        assert_eq!(
            brief,
            vec![
                // What was said is the text.
                (1, "Move the shoot to Thursday at ten.", true, vec![]),
                // Not allowed to listen yet: still a voice message without words, and why.
                (2, "", false, vec![("audio", "needs_permission")]),
                // A recording sent with words: the words, then what was said.
                (3, "Notes from the call\nThey want two reels and a story.", true, vec![]),
                // Messages already had Apple's transcript, so nothing was listened to.
                (4, "This is a test", true, vec![]),
            ]
        );
        // The last one is still arriving, so it waits like a picture does.
        assert_eq!(newest, 4);
        assert_eq!(asked, vec!["one.caf", "two.caf", "memo.m4a"]);
        // With nothing to listen with, a voice message is passed on as before.
        let (got, newest) = read_chat_db(&db, &hs, Some(0)).unwrap();
        assert_eq!(got.len(), 5);
        assert!(got.iter().all(|m| !m.voice));
        assert_eq!(got[0].skipped, vec![("audio".to_string(), "unsupported".to_string())]);
        assert_eq!(newest, 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_mark_moves_back_when_messages_rows_start_over() {
        assert_eq!(mark_after(None, 40), 40);
        assert_eq!(mark_after(Some(40), 44), 44);
        assert_eq!(mark_after(Some(40), 40), 40);
        // A restored or new Messages database numbers its rows from the start.
        assert_eq!(mark_after(Some(973), 12), 12);
    }

    #[test]
    fn sees_edited_and_unsent_texts() {
        let dir = std::env::temp_dir().join(format!("billable-texting-edits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("chat.db");
        let now = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 978_307_200) as i64 * 1_000_000_000;
        let old = now - 3_600_000_000_000;
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(&format!(
            "CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT);
             CREATE TABLE message (ROWID INTEGER PRIMARY KEY, text TEXT, attributedBody BLOB, handle_id INTEGER, is_from_me INTEGER, cache_roomnames TEXT, date INTEGER, associated_message_type INTEGER, date_edited INTEGER, date_retracted INTEGER);
             INSERT INTO handle VALUES (1, '+15551234567'), (2, '+15559990000');
             INSERT INTO message VALUES (1, 'move it to 9', NULL, 1, 0, NULL, {now}, 0, {now}, 0);
             INSERT INTO message VALUES (2, NULL, NULL, 1, 0, NULL, {now}, 0, 0, {now});
             INSERT INTO message VALUES (3, 'untouched', NULL, 1, 0, NULL, {now}, 0, 0, 0);
             INSERT INTO message VALUES (4, 'a stranger', NULL, 2, 0, NULL, {now}, 0, {now}, 0);
             INSERT INTO message VALUES (5, 'in a group', NULL, 1, 0, 'chat123', {now}, 0, {now}, 0);
             INSERT INTO message VALUES (6, 'ours', NULL, 1, 1, NULL, {now}, 0, {now}, 0);
             INSERT INTO message VALUES (7, 'an hour ago', NULL, 1, 0, NULL, {old}, 0, {old}, 0);
             INSERT INTO message VALUES (8, 'not read yet', NULL, 1, 0, NULL, {now}, 0, {now}, 0);"
        ))
        .unwrap();
        let got = read_edits(&db, &["+15551234567".to_string()], 7);
        let got: Vec<(i64, &str)> = got.iter().map(|e| (e.row, e.body.as_str())).collect();
        // An edit carries the new words; an unsend carries none.
        assert_eq!(got, vec![(1, "move it to 9"), (2, "")]);
        // An older Messages with no edit columns just has none.
        c.execute_batch("ALTER TABLE message DROP COLUMN date_edited;").unwrap();
        assert!(read_edits(&db, &["+15551234567".to_string()], 7).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct FakeMessages {
        inbox: Arc<Mutex<Vec<Inbound>>>,
        sent: Arc<Mutex<Vec<(String, String)>>>,
        taps: Arc<Mutex<Vec<(i64, String)>>>,
        files: Arc<Mutex<Vec<(String, String, Vec<u8>)>>>,
        replies: Arc<Mutex<Vec<(i64, String)>>>,
    }
    impl Messages for FakeMessages {
        fn reply(&mut self, row: i64, body: &str) -> Result<(), Tapback> {
            // Row 404 stands for a text Messages can't find: the answer goes as a normal text.
            if row == 404 {
                return Err(Tapback::Unavailable);
            }
            self.replies.lock().unwrap().push((row, body.into()));
            Ok(())
        }
        fn send_file(&mut self, handle: &str, path: &Path) -> Result<(), String> {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            self.files.lock().unwrap().push((handle.into(), name, std::fs::read(path).unwrap()));
            Ok(())
        }
        fn tapback(&mut self, row: i64, kind: &str) -> Result<(), Tapback> {
            self.taps.lock().unwrap().push((row, kind.into()));
            Ok(())
        }
        fn read(&mut self, _handles: &[String], after: Option<i64>) -> Result<(Vec<Inbound>, i64), String> {
            let inbox = self.inbox.lock().unwrap();
            let top = inbox.iter().map(|m| m.row).max().unwrap_or(0);
            Ok(match after {
                None => (vec![], top),
                Some(a) => (inbox.iter().filter(|m| m.row > a).cloned().collect(), top),
            })
        }
        fn send(&mut self, handle: &str, body: &str) -> Result<(), String> {
            self.sent.lock().unwrap().push((handle.into(), body.into()));
            Ok(())
        }
    }

    struct FakeEngine(Mutex<Vec<(String, String)>>, Mutex<Vec<JobHow>>);
    impl TextEngine for FakeEngine {
        fn start_job(&self, title: &str, prompt: &str, how: &JobHow) -> Result<String, String> {
            self.0.lock().unwrap().push((title.into(), prompt.into()));
            self.1.lock().unwrap().push(how.clone());
            Ok("t_job".into())
        }
    }

    #[test]
    fn checks_in_sends_starts_and_stops_on_401() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
        let inbox: Arc<Mutex<Vec<Inbound>>> = Arc::new(Mutex::new(vec![Inbound { row: 10, body: "old".into(), from: String::new(), files: vec![], chat: None, ..Default::default() }]));
        let (b, ib) = (bodies.clone(), inbox.clone());
        std::thread::spawn(move || {
            for (n, s) in l.incoming().enumerate() {
                let s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                let Ok(Some(req)) = read_request(&mut r) else { continue };
                assert_eq!(req.path, "/api/bots/texts");
                assert_eq!(req.header("authorization"), Some("Bearer bhq_test"));
                b.lock().unwrap().push(serde_json::from_slice(&req.body).unwrap());
                let reply = match n {
                    0 => json!({"ok":true,"enabled":true,"handle":"+15551234567","outbound":[],"starts":[],"nextPollSeconds":5}),
                    1 => {
                        // The person texts after texting was switched on.
                        ib.lock().unwrap().push(Inbound { row: 11, body: "YES".into(), from: String::new(), files: vec![], chat: None, ..Default::default() });
                        json!({"ok":true,"enabled":true,"handle":"+15551234567","outbound":[{"id":"00000000-0000-0000-0000-000000000001","body":"Reply Desk: Posted 2 replies."}],"starts":[{"messageId":"00000000-0000-0000-0000-0000000000aa","title":"Fix the build","prompt":"Fix the failing build.","browser":true,"mode":"auto","kind":"make","model":"sonnet","folder":"beach-carousel","thread":"t_v1","continuePrompt":"Make it as v2.","billing":"subscription"}],"nextPollSeconds":5})
                    }
                    2 => json!({"ok":true,"enabled":true,"handle":"+15551234567","outbound":[{"id":"00000000-0000-0000-0000-000000000001","body":"Reply Desk: Posted 2 replies."}],"starts":[],"nextPollSeconds":5}),
                    _ => {
                        write_response(&mut w, 401, &[], b"{}", false).unwrap();
                        continue;
                    }
                };
                write_response(&mut w, 200, &[("Content-Type", "application/json")], reply.to_string().as_bytes(), false).unwrap();
            }
        });
        let dir = std::env::temp_dir().join(format!("billable-texting-run-{}", std::process::id()));
        let sent: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let engine = Arc::new(FakeEngine(Mutex::default(), Mutex::default()));
        let link = TextLink::start_with(engine.clone(), Box::new(FakeMessages { inbox, sent: sent.clone(), taps: Arc::default(), files: Arc::default(), replies: Arc::default() }), &origin, "bhq_test", dir.join("texting.json"), Some("Mac".into()));
        let began = Instant::now();
        while !link.status().refused && began.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(link.status().refused);
        let bodies = bodies.lock().unwrap();
        // First check-in knows nothing yet; the old text is never sent.
        assert_eq!(bodies[0]["inbound"], json!([]));
        // Nothing unknown goes as null.
        assert!(bodies[0].get("handle").is_none());
        assert_eq!(bodies[0]["device"], "Mac");
        // The second carries nothing (texting just came on); the third has the new text and the reports.
        assert_eq!(bodies[1]["inbound"], json!([]));
        assert_eq!(bodies[2]["inbound"], json!([{"externalId":"11","body":"YES"}]));
        assert_eq!(bodies[2]["sent"], json!([{"id":"00000000-0000-0000-0000-000000000001","ok":true}]));
        assert_eq!(bodies[2]["started"], json!([{"messageId":"00000000-0000-0000-0000-0000000000aa","jobRef":"t_job"}]));
        assert_eq!(bodies[2]["handle"], "+15551234567");
        // Handed out again before FeedHQ heard: not sent twice.
        assert_eq!(*sent.lock().unwrap(), vec![("+15551234567".to_string(), "Reply Desk: Posted 2 replies.".to_string())]);
        assert_eq!(bodies[3]["inbound"], json!([]));
        assert_eq!(*engine.0.lock().unwrap(), vec![("Fix the build".to_string(), "Fix the failing build.".to_string())]);
        // An errand: Chrome on, in the mode FeedHQ asked for.
        assert_eq!(*engine.1.lock().unwrap(), vec![JobHow { browser: true, mode: Some("auto".into()), kind: Some("make".into()), model: Some("sonnet".into()), folder: Some("beach-carousel".into()), api_key: None, team: false, thread: Some("t_v1".into()), continue_prompt: Some("Make it as v2.".into()) }]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fails each start the given number of times, then starts it.
    struct FlakyEngine(Mutex<Vec<String>>, Mutex<HashMap<String, Vec<Result<String, String>>>>);

    impl TextEngine for FlakyEngine {
        fn start_job(&self, title: &str, _prompt: &str, _how: &JobHow) -> Result<String, String> {
            self.0.lock().unwrap().push(title.into());
            self.1.lock().unwrap().get_mut(title).and_then(|l| (!l.is_empty()).then(|| l.remove(0))).unwrap_or_else(|| Ok(format!("t_{title}")))
        }
    }

    #[test]
    fn tries_a_failed_start_again_but_not_one_that_timed_out() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
        let b = bodies.clone();
        std::thread::spawn(move || {
            for (n, s) in l.incoming().enumerate() {
                let s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                let Ok(Some(req)) = read_request(&mut r) else { continue };
                b.lock().unwrap().push(serde_json::from_slice(&req.body).unwrap());
                if n >= 14 {
                    write_response(&mut w, 401, &[], b"{}", false).unwrap();
                    continue;
                }
                // FeedHQ hands both out on every check-in until it hears.
                let reply = json!({"ok":true,"enabled":true,"handle":"+15551234567","outbound":[],"nextPollSeconds":1,"starts":[
                    {"messageId":"00000000-0000-0000-0000-0000000000a1","title":"dog","prompt":"A picture of a dog","kind":"make","billing":"subscription"},
                    {"messageId":"00000000-0000-0000-0000-0000000000a2","title":"slow","prompt":"Slow","billing":"subscription"},
                    {"messageId":"00000000-0000-0000-0000-0000000000a3","title":"never","prompt":"Never","billing":"subscription"}]});
                write_response(&mut w, 200, &[("Content-Type", "application/json")], reply.to_string().as_bytes(), false).unwrap();
            }
        });
        let dir = std::env::temp_dir().join(format!("billable-texting-retry-{}", std::process::id()));
        let no = |e: &str| Err::<String, String>(e.to_string());
        let plan = HashMap::from([
            ("dog".to_string(), vec![no("Claude Code isn't signed in on this Mac."), no("Claude Code isn't signed in on this Mac.")]),
            ("slow".to_string(), vec![no(NO_ANSWER)]),
            ("never".to_string(), vec![no("x"), no("x"), no("x"), no("x")]),
        ]);
        let engine = Arc::new(FlakyEngine(Mutex::default(), Mutex::new(plan)));
        let inbox: Arc<Mutex<Vec<Inbound>>> = Arc::default();
        let link = TextLink::start_with(engine.clone(), Box::new(FakeMessages { inbox, sent: Arc::default(), taps: Arc::default(), files: Arc::default(), replies: Arc::default() }), &origin, "bhq_test", dir.join("texting.json"), None);
        let began = Instant::now();
        while !link.status().refused && began.elapsed() < Duration::from_secs(40) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(link.status().refused);
        let calls = engine.0.lock().unwrap().clone();
        let count = |t: &str| calls.iter().filter(|c| *c == t).count();
        // Failed twice, started on the third try, then left alone.
        assert_eq!(count("dog"), 3);
        // Timed out: it may have begun, so it isn't tried again.
        assert_eq!(count("slow"), 1);
        // Three tries in all, then it gives up.
        assert_eq!(count("never"), 3);
        let bodies = bodies.lock().unwrap();
        let started: Vec<&Value> = bodies.iter().flat_map(|b| b["started"].as_array().unwrap().iter()).collect();
        // The timed-out one is reported without a chat, so FeedHQ stops handing it out.
        assert_eq!(started, vec![&json!({"messageId":"00000000-0000-0000-0000-0000000000a2"}), &json!({"messageId":"00000000-0000-0000-0000-0000000000a1","jobRef":"t_dog"})]);
        // The one given up on goes up once, with its reason.
        let errors: Vec<&Value> = bodies.iter().filter_map(|b| b.get("startErrors")).flat_map(|e| e.as_array().unwrap().iter()).collect();
        assert_eq!(errors, vec![&json!({"messageId":"00000000-0000-0000-0000-0000000000a3","error":"x"})]);
        // While a start waits for another try, the check-in says why.
        assert!(bodies[1]["problem"].is_string());
        assert!(bodies.iter().any(|b| b["problem"] == "Claude Code isn't signed in on this Mac."));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn passes_texts_on_at_once_with_tapbacks_and_guests() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let bodies: Arc<Mutex<Vec<(Instant, Value)>>> = Arc::default();
        let b = bodies.clone();
        let files_at = origin.clone();
        std::thread::spawn(move || {
            let mut n = 0;
            for s in l.incoming() {
                let s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                let Ok(Some(req)) = read_request(&mut r) else { continue };
                // The pictures to text back.
                if let Some(name) = req.path.strip_prefix("/files/") {
                    write_response(&mut w, 200, &[("Content-Type", "image/png")], format!("png:{name}").as_bytes(), false).unwrap();
                    continue;
                }
                n += 1;
                let n = n - 1;
                b.lock().unwrap().push((Instant::now(), serde_json::from_slice(&req.body).unwrap()));
                let reply = match n {
                    // A long wait: a new text must not wait for it.
                    0 => json!({"ok":true,"enabled":true,"handle":"+15551234567","guests":[{"handle":"+15550001111","variants":["555-000-1111"]}],"outbound":[],"starts":[],"nextPollSeconds":120}),
                    1 => json!({"ok":true,"enabled":true,"handle":"+15551234567",
                        "reactions":[{"externalId":"11","tapback":"love"},{"externalId":"11","tapback":"love"},{"externalId":"11","tapback":"wave"}],
                        "outbound":[
                            {"id":"00000000-0000-0000-0000-000000000002","body":"Hi Sam","to":"+15550001111"},
                            {"id":"00000000-0000-0000-0000-000000000003","body":"","attachments":[
                                {"url":format!("{files_at}/files/1"),"name":"Slide 1.png","mime":"image/png"},
                                {"url":format!("{files_at}/files/2"),"name":"../slide 2.png","mime":"image/png"},
                                {"url":"ftp://nope/3","name":"bad","mime":"image/png"}]},
                            {"id":"00000000-0000-0000-0000-000000000004","body":"Yes, Friday works","replyTo":{"externalId":"9","quote":"can we do Friday"}},
                            {"id":"00000000-0000-0000-0000-000000000005","body":"Done","replyTo":{"externalId":"404","quote":"gone"}},
                            {"id":"00000000-0000-0000-0000-000000000006","body":"Hi again","to":"+15550001111","replyTo":{"externalId":"11","quote":"hey"}}],
                        "starts":[],"nextPollSeconds":120}),
                    _ => {
                        write_response(&mut w, 401, &[], b"{}", false).unwrap();
                        continue;
                    }
                };
                write_response(&mut w, 200, &[("Content-Type", "application/json")], reply.to_string().as_bytes(), false).unwrap();
            }
        });
        let dir = std::env::temp_dir().join(format!("billable-texting-fast-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join("texting.json");
        let inbox: Arc<Mutex<Vec<Inbound>>> = Arc::new(Mutex::new(vec![Inbound { row: 10, body: "old".into(), from: String::new(), files: vec![], chat: None, ..Default::default() }]));
        let (sent, taps): (Arc<Mutex<Vec<(String, String)>>>, Arc<Mutex<Vec<(i64, String)>>>) = Default::default();
        let files: Arc<Mutex<Vec<(String, String, Vec<u8>)>>> = Arc::default();
        let replies: Arc<Mutex<Vec<(i64, String)>>> = Arc::default();
        let messages = FakeMessages { inbox: inbox.clone(), sent: sent.clone(), taps: taps.clone(), files: files.clone(), replies: replies.clone() };
        std::env::set_var("BILLABLE_TEXT_FILES", dir.join("sent"));
        let link = TextLink::start_with(Arc::new(FakeEngine(Mutex::default(), Mutex::default())), Box::new(messages), &origin, "bhq_test", state.clone(), None);
        let began = Instant::now();
        while bodies.lock().unwrap().is_empty() && began.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        let texted = Instant::now();
        inbox.lock().unwrap().push(Inbound { row: 11, body: "hey".into(), from: "+15550001111".into(), files: vec![], chat: None, ..Default::default() });
        while !link.status().refused && began.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(link.status().refused);
        let bodies = bodies.lock().unwrap();
        // Passed on within a couple of seconds, not after the 120-second wait.
        assert!(bodies[1].0.duration_since(texted) < Duration::from_secs(3), "took {:?}", bodies[1].0.duration_since(texted));
        assert_eq!(bodies[1].1["inbound"], json!([{"externalId":"11","body":"hey","from":"+15550001111"}]));
        assert!(bodies[1].1.get("tapbacks").is_none());
        // One real tapback (asked twice, and an unknown kind skipped), and the reply goes to the guest.
        assert_eq!(*taps.lock().unwrap(), vec![(11, "love".to_string())]);
        // Threaded replies go under the person's own text; one Messages can't find goes as
        // a normal text, and a guest never gets one.
        assert_eq!(*replies.lock().unwrap(), vec![(9, "Yes, Friday works".to_string())]);
        assert_eq!(
            *sent.lock().unwrap(),
            vec![
                ("+15550001111".to_string(), "Hi Sam".to_string()),
                ("+15551234567".to_string(), "Done".to_string()),
                ("+15550001111".to_string(), "Hi again".to_string())
            ]
        );
        assert_eq!(bodies[2].1["tapbacks"], "ok");
        // Pictures go as files, in order, with no empty text before them;
        // the bad link fails the item.
        assert_eq!(
            files.lock().unwrap().iter().map(|(h, n, b)| (h.as_str(), n.as_str(), String::from_utf8_lossy(b).to_string())).collect::<Vec<_>>(),
            vec![("+15551234567", "01-Slide_1.png", "png:1".to_string()), ("+15551234567", "02-_slide_2.png", "png:2".to_string())]
        );
        let reported = bodies[2].1["sent"].as_array().unwrap();
        assert_eq!(reported[0], json!({"id":"00000000-0000-0000-0000-000000000002","ok":true}));
        assert_eq!(reported[1]["ok"], false);
        // Guests are kept, so their texts are read after a restart too.
        assert_eq!(load(&state).senders(), vec!["+15551234567", "+15550001111", "555-000-1111"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_group_texts_only_when_asked() {
        let dir = std::env::temp_dir().join(format!("billable-texting-groups-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = chat_db(&dir);
        add(
            &db,
            "CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, display_name TEXT);
             CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
             CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
             INSERT INTO chat VALUES (7, 'iMessage;+;chat42', 'Shoot crew');
             INSERT INTO chat_handle_join VALUES (7, 1), (7, 2);
             INSERT INTO message VALUES (2, 'FeedHQ when is the shoot?', NULL, 1, 0, 'chat42');
             INSERT INTO chat_message_join VALUES (7, 2);
             INSERT INTO message VALUES (3, 'from a stranger in the group', NULL, 2, 0, 'chat42');
             INSERT INTO chat_message_join VALUES (7, 3);
             INSERT INTO message VALUES (4, 'just to me', NULL, 1, 0, NULL);",
        );
        let me = hs(&["+15551234567"]);
        // Groups off (FeedHQ hasn't asked): only the one-to-one text.
        let (got, top) = read_chat_db_opts(&db, &me, Some(1), true, false).unwrap();
        assert_eq!(got.iter().map(|m| m.row).collect::<Vec<_>>(), vec![4]);
        assert_eq!(top, 4);
        // Groups on: the person's group text with its chat, never the stranger's.
        let (got, _) = read_chat_db_opts(&db, &me, Some(1), true, true).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].chat, Some(InChat { id: "iMessage;+;chat42".into(), name: "Shoot crew".into(), people: vec!["+15551234567".into(), "+15559999999".into()] }));
        assert_eq!(got[0].body, "FeedHQ when is the shoot?");
        assert_eq!(got[1].chat, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tells_a_chat_id_from_a_handle() {
        assert!(is_chat_id("iMessage;+;chat123456"));
        assert!(is_chat_id("any;+;chat1"));
        assert!(!is_chat_id("+15551234567"));
        assert!(!is_chat_id("iMessage;-;+15551234567"));
        assert!(!is_chat_id("todd@icloud.com"));
    }

    struct GroupFake {
        sent: Arc<Mutex<Vec<(String, String)>>>,
        groups: Arc<Mutex<Vec<bool>>>,
    }
    impl Messages for GroupFake {
        fn read(&mut self, _handles: &[String], _after: Option<i64>) -> Result<(Vec<Inbound>, i64), String> {
            Ok((vec![], 1))
        }
        fn send(&mut self, handle: &str, body: &str) -> Result<(), String> {
            self.sent.lock().unwrap().push((handle.into(), body.into()));
            Ok(())
        }
        fn set_groups(&mut self, on: bool) {
            self.groups.lock().unwrap().push(on);
        }
    }

    #[test]
    fn answers_a_group_in_the_group() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
        let b = bodies.clone();
        std::thread::spawn(move || {
            let mut n = 0;
            for s in l.incoming() {
                let s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                let Ok(Some(req)) = read_request(&mut r) else { continue };
                n += 1;
                b.lock().unwrap().push(serde_json::from_slice(&req.body).unwrap());
                let reply = match n {
                    1 => json!({"ok":true,"enabled":true,"handle":"+15551234567","groups":true,"outbound":[
                        {"id":"00000000-0000-0000-0000-00000000000a","body":"Thursday at 10.","chat":"iMessage;+;chat42"},
                        {"id":"00000000-0000-0000-0000-00000000000b","body":"nope","chat":"+15550001111"}],"starts":[],"nextPollSeconds":1}),
                    _ => {
                        write_response(&mut w, 401, &[], b"{}", false).unwrap();
                        continue;
                    }
                };
                write_response(&mut w, 200, &[("Content-Type", "application/json")], reply.to_string().as_bytes(), false).unwrap();
            }
        });
        let dir = std::env::temp_dir().join(format!("billable-texting-group-send-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (sent, groups): (Arc<Mutex<Vec<(String, String)>>>, Arc<Mutex<Vec<bool>>>) = Default::default();
        let link = TextLink::start_with(Arc::new(FakeEngine(Mutex::default(), Mutex::default())), Box::new(GroupFake { sent: sent.clone(), groups: groups.clone() }), &origin, "bhq_test", dir.join("texting.json"), None);
        let began = Instant::now();
        while !link.status().refused && began.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(link.status().refused);
        assert_eq!(*groups.lock().unwrap(), vec![true]);
        assert_eq!(*sent.lock().unwrap(), vec![("iMessage;+;chat42".to_string(), "Thursday at 10.".to_string())]);
        let bodies = bodies.lock().unwrap();
        let reported = bodies[1]["sent"].as_array().unwrap();
        assert_eq!(reported[0], json!({"id":"00000000-0000-0000-0000-00000000000a","ok":true}));
        assert_eq!(reported[1]["ok"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_the_text_a_reply_goes_under() {
        let dir = std::env::temp_dir().join(format!("billable-texting-reply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = chat_db(&dir);
        add(
            &db,
            "ALTER TABLE message ADD COLUMN associated_message_type INTEGER;
             CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
             INSERT INTO chat_message_join VALUES (1, 1);
             INSERT INTO message VALUES (2, 'Can we   do \"Friday\" instead of Thursday for the Kidde shoot please', NULL, 1, 0, NULL, 0);
             INSERT INTO message VALUES (3, 'from the Mac', NULL, 1, 1, NULL, 0);
             INSERT INTO message VALUES (4, 'in the group chat', NULL, 1, 0, 'chat42', 0);
             INSERT INTO message VALUES (5, 'ok', NULL, 1, 0, NULL, 0);
             INSERT INTO chat_message_join VALUES (1, 2), (1, 3), (7, 4), (1, 5);",
        );
        let t = reply_target(&db, 2).unwrap();
        assert_eq!((t.handle.as_str(), t.chat, t.quote.as_str(), t.top), ("+15551234567", 1, "Can we do Friday instead of Thursday for", 5));
        // Never under this Mac's own text, a group text, one too short to find, or one that's gone.
        assert!(reply_target(&db, 3).is_none());
        assert!(reply_target(&db, 4).is_none());
        assert!(reply_target(&db, 5).is_none());
        assert!(reply_target(&db, 99).is_none());
        assert_eq!(reply_quote("  hey\nthere  "), Some("hey there".into()));
        assert_eq!(reply_quote("yo"), None);
        assert_eq!(reply_quote(&"a".repeat(60)).unwrap().chars().count(), 40);
        // Landed once this Mac's text is in that conversation after the top row.
        assert!(!reply_landed(&db, 1, 5));
        add(&db, "INSERT INTO message VALUES (6, 'Yes, Friday works', NULL, 1, 1, NULL, 0); INSERT INTO chat_message_join VALUES (1, 6);");
        assert!(reply_landed(&db, 1, 5));
        assert!(!reply_landed(&db, 7, 5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_the_newest_text_for_a_tapback() {
        let dir = std::env::temp_dir().join(format!("billable-texting-tap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("chat.db");
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT);
             CREATE TABLE message (ROWID INTEGER PRIMARY KEY, guid TEXT, handle_id INTEGER, is_from_me INTEGER, associated_message_type INTEGER, associated_message_guid TEXT);
             CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
             INSERT INTO handle VALUES (1, '+15551234567');
             INSERT INTO message VALUES (1, 'G1', 1, 0, 0, NULL), (2, 'G2', 1, 0, 0, NULL), (3, 'G3', 1, 1, 0, NULL);
             INSERT INTO chat_message_join VALUES (1, 1), (1, 2), (2, 3);",
        )
        .unwrap();
        // Row 2 is the newest in its chat; row 1 isn't; row 3 is this Mac's own.
        assert_eq!(tapback_target(&db, 2), Some(("G2".into(), "+15551234567".into(), 3)));
        assert_eq!(tapback_target(&db, 1), None);
        assert_eq!(tapback_target(&db, 3), None);
        assert_eq!(tapback_target(&db, 99), None);
        // This Mac's answer after their text: Cmd-T still goes on their text.
        c.execute_batch("INSERT INTO message VALUES (5, 'G5', 1, 1, 0, NULL); INSERT INTO chat_message_join VALUES (1, 5);").unwrap();
        assert_eq!(tapback_target(&db, 2), Some(("G2".into(), "+15551234567".into(), 5)));
        // A tapback on the newest text doesn't count as a newer message.
        c.execute_batch("INSERT INTO message VALUES (4, 'G4', 1, 1, 2000, 'p:0/G2'); INSERT INTO chat_message_join VALUES (1, 4);").unwrap();
        assert!(tapback_target(&db, 2).is_some());
        assert!(tapback_landed(&db, "G2", "love", 3));
        assert!(!tapback_landed(&db, "G2", "like", 3));
        assert!(!tapback_landed(&db, "G2", "love", 4));
        assert!(!tapback_landed(&db, "G1", "love", 3));
        assert_eq!(tapback_key("question"), Some("6"));
        assert_eq!(tapback_key("wave"), None);
        assert_eq!(safe_name("../My Slide.png"), "_My_Slide.png");
        assert_eq!(safe_name(""), "file");
        let base = dir.join("made");
        assert_eq!(fresh_folder(&base, "Beach Carousel!"), base.join("beach-carousel"));
        std::fs::create_dir_all(base.join("beach-carousel")).unwrap();
        assert_eq!(fresh_folder(&base, "beach-carousel"), base.join("beach-carousel-2"));
        assert_eq!(fresh_folder(&base, "../.."), base.join("made"));
        assert_eq!(needs(FULL_DISK), Some("full_disk_access"));
        assert_eq!(needs(ACCESSIBILITY), Some("accessibility"));
        assert_eq!(needs("Messages couldn't send it: timeout"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn texts_from_one_mac_only() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
        let b = bodies.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                let Ok(Some(req)) = read_request(&mut r) else { continue };
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let say = body["texting"].as_str().unwrap_or("").to_string();
                b.lock().unwrap().push(body);
                // The other Mac has texting until this one claims it; even
                // if FeedHQ handed work to a Mac that doesn't text, it must
                // not be sent or started.
                let reply = if say == "claim" {
                    json!({"ok":true,"enabled":true,"textingMac":"here","handle":"+15551234567","outbound":[],"starts":[],"nextPollSeconds":5})
                } else {
                    json!({"ok":true,"enabled":true,"textingMac":"elsewhere","handledBy":"Mac mini","handle":"+15551234567",
                        "outbound":[{"id":"00000000-0000-0000-0000-000000000009","body":"Should not go"}],
                        "starts":[{"messageId":"00000000-0000-0000-0000-0000000000bb","title":"No","prompt":"No","billing":"subscription"}]})
                };
                write_response(&mut w, 200, &[("Content-Type", "application/json")], reply.to_string().as_bytes(), false).unwrap();
            }
        });
        let dir = std::env::temp_dir().join(format!("billable-texting-one-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = dir.join("texting.json");
        let sent: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let engine = Arc::new(FakeEngine(Mutex::default(), Mutex::default()));
        let wait = |link: &TextLink, f: &dyn Fn(&TextStatus) -> bool| {
            let began = Instant::now();
            while !f(&link.status()) && began.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(f(&link.status()), "{:?}", link.status());
        };
        let link = TextLink::start_with(engine.clone(), Box::new(FakeMessages { inbox: Arc::default(), sent: sent.clone(), taps: Arc::default(), files: Arc::default(), replies: Arc::default() }), &origin, "bhq_test", state.clone(), None);
        wait(&link, &|s| !s.here);
        assert_eq!(link.status().elsewhere.as_deref(), Some("Mac mini"));
        assert!(!link.status().enabled);
        assert_eq!(bodies.lock().unwrap()[0]["texting"], "auto");

        // This Mac handles texting: one claim, then back to asking normally.
        link.set_handles_texting(true);
        wait(&link, &|s| s.here && s.enabled);
        // Off: this Mac lets go and stays out, after a restart too.
        link.set_handles_texting(false);
        wait(&link, &|s| s.off && !s.here);
        let n = bodies.lock().unwrap().len();
        {
            let all = bodies.lock().unwrap();
            assert_eq!(all.iter().filter(|b| b["texting"] == "claim").count(), 1);
            assert_eq!(all[n - 1]["texting"], "off");
        }
        drop(link);
        let link = TextLink::start_with(engine.clone(), Box::new(FakeMessages { inbox: Arc::default(), sent: sent.clone(), taps: Arc::default(), files: Arc::default(), replies: Arc::default() }), &origin, "bhq_test", state, None);
        assert!(link.status().off);
        let began = Instant::now();
        while bodies.lock().unwrap().len() <= n && began.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(bodies.lock().unwrap().last().unwrap()["texting"], "off");
        drop(link);
        assert!(sent.lock().unwrap().is_empty(), "a Mac that doesn't text sent {:?}", sent.lock().unwrap());
        assert!(engine.0.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
