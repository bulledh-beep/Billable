//! Voice messages turned into words, on this Mac.
//!
//! Messages sometimes carries Apple's own transcript of a voice message
//! (`IMAudioTranscription` in the text's attributed body); that is used
//! when it's there. Otherwise Billable asks Apple's speech recogniser, on
//! the device only: the audio never leaves this Mac. The recogniser runs in
//! a second copy of Billable (`billable --transcribe-voice <file>`), so one
//! that hangs or crashes can't take texting down with it, and macOS still
//! sees Billable asking (one Speech Recognition switch, kept over updates).

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// What the second copy of Billable is started with.
pub const FLAG: &str = "--transcribe-voice";

/// A recording bigger than this isn't listened to (a voice message is a
/// few kilobytes a second).
const MAX_BYTES: u64 = 25_000_000;
/// The longest the recogniser is listened to for one recording.
#[cfg(target_os = "macos")]
const LISTEN: Duration = Duration::from_secs(100);
/// The longest the second copy of Billable may run before it's stopped.
const HELPER_LIMIT: Duration = Duration::from_secs(120);
/// How long a first "may Billable use Speech Recognition?" is given.
#[cfg(target_os = "macos")]
const ASK_WAIT: Duration = Duration::from_secs(25);

const EXIT_NOT_ALLOWED: i32 = 3;
const EXIT_NO_MODEL: i32 = 4;
const EXIT_NOTHING: i32 = 5;
const EXIT_FAILED: i32 = 6;

/// How listening to one voice message went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Heard {
    Words(String),
    /// Nothing in it that sounded like words.
    Nothing,
    /// Speech Recognition isn't switched on for Billable on this Mac.
    NotAllowed,
    /// This Mac doesn't have Apple's speech model for listening offline.
    NoModel,
    /// Too long a recording to listen to.
    TooBig,
    /// It couldn't be tried at all (not a Mac, or the file can't be read).
    Failed,
}

impl Heard {
    /// FeedHQ's `why` for a voice message that reaches it without words.
    pub fn why(&self) -> &'static str {
        match self {
            Heard::Words(_) => "",
            Heard::Nothing => "unheard",
            Heard::NotAllowed => "needs_permission",
            Heard::NoModel => "no_model",
            Heard::TooBig => "too_big",
            Heard::Failed => "unsupported",
        }
    }
}

/// Apple's own transcript of a voice message, when Messages keeps one in
/// the text's attributed body: the string that follows the
/// `IMAudioTranscription` key. None when there isn't one.
pub fn apple_transcript(blob: &[u8]) -> Option<String> {
    const KEY: &[u8] = b"IMAudioTranscription";
    let at = blob.windows(KEY.len()).position(|w| w == KEY)? + KEY.len();
    let rest = blob.get(at..)?;
    // Between the key and its value are only typedstream markers (end of
    // object, new object, class and type references), all 0x84 or above; a
    // string's length starts below that.
    let skip = rest.iter().take(10).position(|b| *b < 0x84)?;
    let rest = rest.get(skip..)?;
    let (len, start) = match *rest.first()? {
        0x81 => (u16::from_le_bytes([*rest.get(1)?, *rest.get(2)?]) as usize, 3),
        0x82 => (u32::from_le_bytes([*rest.get(1)?, *rest.get(2)?, *rest.get(3)?, *rest.get(4)?]) as usize, 5),
        n => (n as usize, 1),
    };
    let text = String::from_utf8_lossy(rest.get(start..start + len)?).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// The words gathered from the recogniser's running results.
///
/// Apple's on-device recogniser can start its text over after a pause in
/// the speech, and then its last result holds only what came after the
/// pause. Each stretch is kept when the text starts over, so a message
/// with a breath in the middle isn't cut down to its last sentence.
#[derive(Clone, Debug, Default)]
pub struct Transcript {
    done: Vec<String>,
    last: String,
}

fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

fn first_words(text: &str, n: usize) -> Vec<String> {
    text.split_whitespace().take(n).map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()).collect()
}

impl Transcript {
    /// One result from the recogniser: all it has heard so far, as it sees it.
    pub fn hear(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        // The text never shrinks by half while it's still the same stretch.
        if word_count(&self.last) >= 2 && word_count(text) * 2 <= word_count(&self.last) {
            self.done.push(std::mem::take(&mut self.last));
        }
        self.last = text.to_string();
    }

    /// Everything heard, in order.
    pub fn words(&self) -> String {
        // A last result that holds the whole message again isn't said twice.
        if let Some(first) = self.done.first() {
            let start = first_words(first, 3);
            if word_count(&self.last) >= self.done.iter().map(|d| word_count(d)).sum::<usize>() && first_words(&self.last, 3) == start {
                return self.last.clone();
            }
        }
        let mut all: Vec<&str> = self.done.iter().map(String::as_str).collect();
        if !self.last.is_empty() {
            all.push(&self.last);
        }
        all.join(" ")
    }
}

/// Listens to voice messages for the text reader, each one once.
pub struct Ears {
    on: bool,
    known: HashMap<PathBuf, Heard>,
    order: VecDeque<PathBuf>,
    asked: bool,
}

impl Default for Ears {
    fn default() -> Ears {
        Ears::new()
    }
}

impl Ears {
    /// On for a Mac, unless `BILLABLE_VOICE=off`.
    pub fn new() -> Ears {
        let off = std::env::var("BILLABLE_VOICE").is_ok_and(|v| v.eq_ignore_ascii_case("off") || v == "0");
        Ears { on: cfg!(target_os = "macos") && !off, known: HashMap::new(), order: VecDeque::new(), asked: false }
    }

    pub fn on(&self) -> bool {
        self.on
    }

    /// Once per launch, on the texting Mac: ask macOS for Speech
    /// Recognition if it has never been asked, so the question is waiting on
    /// the screen before the first voice message comes.
    pub fn ask_once(&mut self) {
        if self.on && !self.asked {
            self.asked = true;
            ask_permission();
        }
    }

    /// The words in the recording at `path`. A text read twice (FeedHQ
    /// didn't answer the first time) isn't listened to twice.
    pub fn hear(&mut self, path: &Path) -> Heard {
        if let Some(heard) = self.known.get(path) {
            return heard.clone();
        }
        let heard = listen(path);
        self.known.insert(path.to_path_buf(), heard.clone());
        self.order.push_back(path.to_path_buf());
        while self.order.len() > 64 {
            if let Some(old) = self.order.pop_front() {
                self.known.remove(&old);
            }
        }
        heard
    }
}

/// Start the second copy of Billable on `path` and read what it heard.
fn listen(path: &Path) -> Heard {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_BYTES => return Heard::TooBig,
        Ok(meta) if meta.len() == 0 => return Heard::Nothing,
        Ok(_) => {}
        Err(_) => return Heard::Failed,
    }
    let Ok(exe) = std::env::current_exe() else { return Heard::Failed };
    let out = crate::texting::run_limited(Command::new(exe).arg(FLAG).arg(path), HELPER_LIMIT);
    match out {
        Ok(out) => read_helper(out.status.code(), &String::from_utf8_lossy(&out.stdout)),
        // Stopped for taking too long: a voice message this Mac couldn't make out.
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Heard::Nothing,
        Err(_) => Heard::Failed,
    }
}

/// What the second copy's exit code and output mean.
fn read_helper(code: Option<i32>, stdout: &str) -> Heard {
    let words = stdout.split_whitespace().collect::<Vec<_>>().join(" ");
    match code {
        Some(0) if !words.is_empty() => Heard::Words(words),
        Some(0) | Some(EXIT_NOTHING) => Heard::Nothing,
        Some(EXIT_NOT_ALLOWED) => Heard::NotAllowed,
        Some(EXIT_NO_MODEL) => Heard::NoModel,
        // Stopped or crashed part-way: it was a voice message this Mac couldn't make out.
        None => Heard::Nothing,
        Some(_) => Heard::Failed,
    }
}

/// For `main`: when Billable was started only to listen to one voice
/// message, do that, print the words and give the exit code. None for a
/// normal launch.
pub fn helper_exit(args: impl IntoIterator<Item = OsString>) -> Option<i32> {
    let mut args = args.into_iter().skip(1);
    if args.next()?.to_str()? != FLAG {
        return None;
    }
    let Some(path) = args.next().map(PathBuf::from) else { return Some(EXIT_FAILED) };
    Some(match transcribe(&path) {
        Heard::Words(words) => {
            println!("{words}");
            0
        }
        Heard::Nothing => EXIT_NOTHING,
        Heard::NotAllowed => EXIT_NOT_ALLOWED,
        Heard::NoModel => EXIT_NO_MODEL,
        Heard::TooBig | Heard::Failed => EXIT_FAILED,
    })
}

#[cfg(not(target_os = "macos"))]
fn transcribe(_path: &Path) -> Heard {
    Heard::Failed
}

#[cfg(not(target_os = "macos"))]
fn ask_permission() {}

#[cfg(target_os = "macos")]
fn transcribe(path: &Path) -> Heard {
    mac::transcribe(path)
}

#[cfg(target_os = "macos")]
fn ask_permission() {
    mac::ask_permission();
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{Heard, Transcript, ASK_WAIT, LISTEN};
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::NSObjectProtocol;
    use objc2::{sel, AllocAnyThread};
    use objc2_foundation::{NSBundle, NSDate, NSError, NSLocale, NSOperationQueue, NSRunLoop, NSString, NSURL};
    use objc2_speech::{SFSpeechRecognitionResult, SFSpeechRecognizer, SFSpeechRecognizerAuthorizationStatus, SFSpeechURLRecognitionRequest};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// Whether this copy of Billable says why it wants Speech Recognition
    /// (the line in the app's Info.plist). Without it macOS ends the program
    /// the moment it asks, so a copy run outside the app never asks.
    fn may_ask() -> bool {
        NSBundle::mainBundle().objectForInfoDictionaryKey(&NSString::from_str("NSSpeechRecognitionUsageDescription")).is_some()
    }

    /// Ask for Speech Recognition when macOS has never been asked, and
    /// don't wait for the answer.
    pub fn ask_permission() {
        if !may_ask() || unsafe { SFSpeechRecognizer::authorizationStatus() } != SFSpeechRecognizerAuthorizationStatus::NotDetermined {
            return;
        }
        let done = RcBlock::new(|_status: SFSpeechRecognizerAuthorizationStatus| {});
        unsafe { SFSpeechRecognizer::requestAuthorization(&done) };
    }

    fn allowed() -> bool {
        let status = unsafe { SFSpeechRecognizer::authorizationStatus() };
        if status == SFSpeechRecognizerAuthorizationStatus::Authorized {
            return true;
        }
        if status != SFSpeechRecognizerAuthorizationStatus::NotDetermined {
            return false;
        }
        let (tx, rx) = mpsc::channel();
        let done = RcBlock::new(move |status: SFSpeechRecognizerAuthorizationStatus| {
            let _ = tx.send(status);
        });
        unsafe { SFSpeechRecognizer::requestAuthorization(&done) };
        rx.recv_timeout(ASK_WAIT).is_ok_and(|status| status == SFSpeechRecognizerAuthorizationStatus::Authorized)
    }

    /// A recogniser that can listen on this Mac alone: in the Mac's own
    /// language when it has that model, otherwise in US English.
    fn recogniser() -> Option<Retained<SFSpeechRecognizer>> {
        let own = unsafe { SFSpeechRecognizer::init(SFSpeechRecognizer::alloc()) };
        let english = || unsafe { SFSpeechRecognizer::initWithLocale(SFSpeechRecognizer::alloc(), &NSLocale::initWithLocaleIdentifier(NSLocale::alloc(), &NSString::from_str("en-US"))) };
        let ready = |r: &Retained<SFSpeechRecognizer>| unsafe { r.supportsOnDeviceRecognition() && r.isAvailable() };
        own.filter(ready).or_else(|| english().filter(ready))
    }

    /// The recording as plain 16 kHz sound, which the recogniser always
    /// reads (a voice message is Opus in a .caf, which it may not). None
    /// when macOS's own converter can't read it; the recording itself is
    /// tried then.
    fn plain_sound(path: &Path) -> Option<PathBuf> {
        let out = std::env::temp_dir().join(format!("billable-voice-{}.wav", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let ok = Command::new("/usr/bin/afconvert").args(["-f", "WAVE", "-d", "LEI16@16000", "-c", "1"]).arg(path).arg(&out).output().is_ok_and(|o| o.status.success());
        (ok && out.is_file()).then_some(out)
    }

    enum Event {
        Text(String, bool),
        Failed(String),
    }

    pub fn transcribe(path: &Path) -> Heard {
        if !path.is_file() || !may_ask() {
            return Heard::Failed;
        }
        if !allowed() {
            return Heard::NotAllowed;
        }
        let Some(recogniser) = recogniser() else { return Heard::NoModel };
        let made = plain_sound(path);
        let heard = recognise(&recogniser, made.as_deref().unwrap_or(path));
        if let Some(made) = made {
            let _ = std::fs::remove_file(made);
        }
        heard
    }

    fn recognise(recogniser: &SFSpeechRecognizer, file: &Path) -> Heard {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&file.to_string_lossy()));
        let request = unsafe { SFSpeechURLRecognitionRequest::initWithURL(SFSpeechURLRecognitionRequest::alloc(), &url) };
        unsafe {
            // On this Mac only: the recording is never sent to Apple.
            request.setRequiresOnDeviceRecognition(true);
            request.setShouldReportPartialResults(true);
            // Commas and full stops, where this macOS can (13 and later).
            if request.respondsToSelector(sel!(setAddsPunctuation:)) {
                request.setAddsPunctuation(true);
            }
        }
        // Results come on a queue of their own, so they arrive whether or
        // not this program's main loop is turning.
        let queue = NSOperationQueue::new();
        // One at a time, so the results stay in order.
        queue.setMaxConcurrentOperationCount(1);
        unsafe { recogniser.setQueue(&queue) };
        let (tx, rx) = mpsc::channel::<Event>();
        let handler = RcBlock::new(move |result: *mut SFSpeechRecognitionResult, error: *mut NSError| {
            if let Some(result) = unsafe { result.as_ref() } {
                let text = unsafe { result.bestTranscription().formattedString() }.to_string();
                let _ = tx.send(Event::Text(text, unsafe { result.isFinal() }));
            }
            if let Some(error) = unsafe { error.as_ref() } {
                let _ = tx.send(Event::Failed(format!("{} {}: {}", error.domain(), error.code(), error.localizedDescription())));
            }
        });
        let task = unsafe { recogniser.recognitionTaskWithRequest_resultHandler(&request, &handler) };
        let began = Instant::now();
        let mut words = Transcript::default();
        let mut cut_short = false;
        loop {
            match rx.recv_timeout(Duration::from_millis(30)) {
                Ok(Event::Text(text, last)) => {
                    words.hear(&text);
                    if last {
                        break;
                    }
                }
                Ok(Event::Failed(why)) => {
                    eprintln!("Billable voice: {why}");
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if began.elapsed() >= LISTEN {
                cut_short = true;
                unsafe { task.cancel() };
                break;
            }
            // Anything the recogniser leaves for the main loop gets its turn.
            NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.01));
        }
        let mut all = words.words();
        if all.is_empty() {
            return Heard::Nothing;
        }
        if cut_short {
            all.push_str(" (the recording goes on; the rest wasn't made into words)");
        }
        Heard::Words(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An attributed body as Messages writes one for a voice message, with
    /// `text` as Apple's transcript.
    fn body_with(text: &str) -> Vec<u8> {
        let mut blob = b"\x04\x0bstreamtyped\x81\xe8\x03\x84\x01@\x84\x84\x84\x12NSAttributedString\x00\x84\x84\x08NSObject\x00\x85\x92\x84\x84\x84\x08NSString\x01\x94\x84\x01+\x03\xef\xbf\xbc\x86\x84\x02iI\x01\x01\x92\x84\x84\x84\x0cNSDictionary\x00\x94\x84\x01i\x04\x92\x84\x96\x96\x14IMAudioTranscription\x86\x92\x84\x96\x96".to_vec();
        if text.len() < 0x81 {
            blob.push(text.len() as u8);
        } else {
            blob.push(0x81);
            blob.extend_from_slice(&(text.len() as u16).to_le_bytes());
        }
        blob.extend_from_slice(text.as_bytes());
        blob.extend_from_slice(b"\x86\x92\x84\x96\x96\x1d__kIMMessagePartAttributeName\x86\x86");
        blob
    }

    #[test]
    fn apples_own_transcript_is_read_from_the_text() {
        assert_eq!(apple_transcript(&body_with("This is a test")), Some("This is a test".to_string()));
        // A long one: its length takes two more bytes.
        let long = "Can you move the shoot to Thursday at ten and tell the crew? ".repeat(4);
        assert_eq!(apple_transcript(&body_with(&long)), Some(long.trim().to_string()));
        // A voice message with no transcript, a plain text, and a cut-off body.
        assert_eq!(apple_transcript(b"\x04\x0bstreamtyped\x84\x84\x08NSString\x01\x94\x84\x01+\x03\xef\xbf\xbc\x86"), None);
        assert_eq!(apple_transcript(b""), None);
        let whole = body_with("This is a test");
        assert_eq!(apple_transcript(&whole[..whole.len() - 40]), None);
        assert_eq!(apple_transcript(&body_with("")), None);
    }

    #[test]
    fn a_pause_does_not_cut_the_message_down_to_its_last_sentence() {
        // The usual case: each result holds everything so far.
        let mut t = Transcript::default();
        for text in ["Hey", "Hey can you", "Hey can you move the shoot", "Hey, can you move the shoot to Thursday?"] {
            t.hear(text);
        }
        assert_eq!(t.words(), "Hey, can you move the shoot to Thursday?");

        // The recogniser starts over after a pause: both stretches are kept.
        let mut t = Transcript::default();
        for text in ["Hey can you", "Hey can you move the shoot to Thursday", "And", "And tell the crew", "And tell the crew please."] {
            t.hear(text);
        }
        assert_eq!(t.words(), "Hey can you move the shoot to Thursday And tell the crew please.");

        // It started over, but the last result held the whole message after all.
        let mut t = Transcript::default();
        for text in ["Hey can you move the shoot to Thursday", "And tell", "Hey, can you move the shoot to Thursday? And tell the crew."] {
            t.hear(text);
        }
        assert_eq!(t.words(), "Hey, can you move the shoot to Thursday? And tell the crew.");

        // Nothing heard, and blank results in between.
        let mut t = Transcript::default();
        t.hear("  ");
        assert_eq!(t.words(), "");
        t.hear("Okay");
        t.hear("");
        assert_eq!(t.words(), "Okay");
    }

    #[test]
    fn the_second_copy_of_billable_is_read_by_its_exit_code() {
        assert_eq!(read_helper(Some(0), "Move the shoot\nto Thursday.\n"), Heard::Words("Move the shoot to Thursday.".into()));
        assert_eq!(read_helper(Some(0), "  \n"), Heard::Nothing);
        assert_eq!(read_helper(Some(EXIT_NOTHING), ""), Heard::Nothing);
        assert_eq!(read_helper(Some(EXIT_NOT_ALLOWED), ""), Heard::NotAllowed);
        assert_eq!(read_helper(Some(EXIT_NO_MODEL), ""), Heard::NoModel);
        assert_eq!(read_helper(Some(EXIT_FAILED), ""), Heard::Failed);
        // Crashed or stopped for taking too long.
        assert_eq!(read_helper(None, ""), Heard::Nothing);
        assert_eq!(read_helper(Some(101), "half a sen"), Heard::Failed);
    }

    #[test]
    fn whys_are_the_ones_feedhq_knows() {
        assert_eq!(Heard::Nothing.why(), "unheard");
        assert_eq!(Heard::NotAllowed.why(), "needs_permission");
        assert_eq!(Heard::NoModel.why(), "no_model");
        assert_eq!(Heard::TooBig.why(), "too_big");
        assert_eq!(Heard::Failed.why(), "unsupported");
    }

    #[test]
    fn a_normal_launch_is_not_taken_for_a_listening_one() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(helper_exit(args(&["billable"])), None);
        assert_eq!(helper_exit(args(&["billable", "billable://open"])), None);
        // Asked to listen, with no file named or one that isn't there.
        assert_eq!(helper_exit(args(&["billable", FLAG])), Some(EXIT_FAILED));
        assert_eq!(helper_exit(args(&["billable", FLAG, "/nowhere/Audio Message.caf"])), Some(EXIT_FAILED));
    }

    #[test]
    fn one_recording_is_listened_to_once() {
        let mut ears = Ears { on: true, known: HashMap::new(), order: VecDeque::new(), asked: false };
        let path = Path::new("/nowhere/Audio Message.caf");
        // The file isn't there: it can't be tried, and that answer is kept.
        assert_eq!(ears.hear(path), Heard::Failed);
        ears.known.insert(path.to_path_buf(), Heard::Words("Kept from the first time.".into()));
        assert_eq!(ears.hear(path), Heard::Words("Kept from the first time.".into()));
    }
}
