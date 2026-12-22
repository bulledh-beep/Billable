//! Talking to the Books add-on (protocol 1).
//!
//! The add-on is a program (`tally-books`) that Billable starts with no
//! window. It says hello first, then answers one request per line:
//!
//! - hello: `{"hello":{"name":"tally-books","protocol":1,"version":"…","schema":N}}`
//! - request: `{"id":7,"method":"trial_balance","params":{"as_of":"2027-03-31"}}`
//! - answer: `{"id":7,"ok":{…}}` or `{"id":7,"error":{"code":"…","message":"…"}}`
//!
//! Money is whole cents (JSON integers) and dates are `YYYY-MM-DD`. The
//! program quits when its stdin closes, so it never outlives Billable. The
//! full protocol is in the add-on's own docs (ENGINE_PROTOCOL.md).
//!
//! An [`Engine`] is blocking: call it from a background thread.

use std::{
    fmt,
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use chrono::NaiveDate;
use serde::{de::DeserializeOwned, Deserialize, Deserializer};
use serde_json::{json, Value};

/// The program's name, as it gives it in its hello.
pub const ENGINE_NAME: &str = "tally-books";

/// The protocol version this Billable speaks. An add-on that says another
/// number is refused.
pub const PROTOCOL: u32 = 1;

/// How long the add-on has to say hello after it starts.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an answer may take. Opening a company file runs its integrity
/// and audit checks (and may back up and upgrade an older file first).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a stopping add-on gets to finish before it's ended.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// Windows: start the add-on without a console window.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Who the add-on says it is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Hello {
    pub name: String,
    pub protocol: u32,
    pub version: String,
    /// The company file schema version the add-on writes.
    pub schema: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct FiscalYear {
    #[serde(deserialize_with = "date")]
    pub start: NaiveDate,
    #[serde(deserialize_with = "date")]
    pub end: NaiveDate,
}

/// The `open` answer: the company file that's now open.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CompanySummary {
    pub name: String,
    pub path: String,
    pub fiscal_year: FiscalYear,
    #[serde(deserialize_with = "date")]
    pub session_date: NaiveDate,
    #[serde(default, deserialize_with = "optional_date")]
    pub lock_date: Option<NaiveDate>,
    /// How many accounts the chart has.
    pub accounts: u32,
    pub schema: u32,
    /// Made as a test company, for good.
    #[serde(default)]
    pub test_file: bool,
    /// Whether the add-on lets anyone work in it. `None`: an older add-on
    /// that can only show files.
    #[serde(default)]
    pub writable: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct TrialBalanceRow {
    pub number: u32,
    pub name: String,
    pub debit_cents: i64,
    pub credit_cents: i64,
}

/// The `trial_balance` answer. The add-on did the sums; Billable only shows them.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct TrialBalance {
    #[serde(deserialize_with = "date")]
    pub as_of: NaiveDate,
    pub rows: Vec<TrialBalanceRow>,
    pub total_debit_cents: i64,
    pub total_credit_cents: i64,
    pub balanced: bool,
}

pub(super) fn date<'de, D: Deserializer<'de>>(d: D) -> Result<NaiveDate, D::Error> {
    let s = String::deserialize(d)?;
    NaiveDate::parse_from_str(&s, "%Y-%m-%d").map_err(serde::de::Error::custom)
}

pub(super) fn optional_date<'de, D: Deserializer<'de>>(d: D) -> Result<Option<NaiveDate>, D::Error> {
    match Option::<String>::deserialize(d)? {
        None => Ok(None),
        Some(s) => NaiveDate::parse_from_str(&s, "%Y-%m-%d").map(Some).map_err(serde::de::Error::custom),
    }
}

/// What went wrong talking to the add-on. `Display` is for the person.
#[derive(Debug)]
pub enum EngineError {
    /// The program couldn't be started.
    Start(io::Error),
    /// The program didn't introduce itself as the Books add-on.
    NotBooks(String),
    /// The add-on speaks a protocol this Billable doesn't.
    Protocol { theirs: u32 },
    /// The add-on quit, or its output ended.
    Stopped,
    /// No answer in time.
    Timeout,
    /// An answer that couldn't be read.
    Garbled(String),
    /// The add-on answered with an error (its code and its words).
    Refused { code: String, message: String },
}

impl EngineError {
    /// The add-on's error code, when it answered with one.
    pub fn code(&self) -> Option<&str> {
        match self {
            EngineError::Refused { code, .. } => Some(code),
            _ => None,
        }
    }

    /// After this, the add-on can't be trusted to answer in step: start it again.
    fn breaks_engine(&self) -> bool {
        matches!(self, EngineError::Stopped | EngineError::Timeout | EngineError::Garbled(_))
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::Start(e) => write!(f, "Couldn't start the Books add-on: {e}"),
            EngineError::NotBooks(_) => write!(f, "That program isn't the Books add-on"),
            EngineError::Protocol { theirs } => write!(
                f,
                "This Books add-on needs a different Billable (it speaks version {theirs} of the add-on protocol; this Billable speaks version {PROTOCOL})"
            ),
            EngineError::Stopped => write!(f, "The Books add-on stopped"),
            EngineError::Timeout => write!(f, "The Books add-on didn't answer in time"),
            EngineError::Garbled(detail) => write!(f, "The Books add-on sent something Billable couldn't read ({detail})"),
            EngineError::Refused { message, .. } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for EngineError {}

#[derive(Deserialize)]
struct HelloLine {
    hello: Hello,
}

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    id: Value,
    ok: Option<Value>,
    error: Option<ErrorBody>,
}

#[derive(Deserialize)]
struct ErrorBody {
    code: String,
    message: String,
}

/// A running Books add-on.
pub struct Engine {
    hello: Hello,
    input: Option<Box<dyn Write + Send>>,
    lines: Receiver<io::Result<String>>,
    child: Option<Child>,
    next_id: u64,
    broken: bool,
    timeout: Duration,
    /// Sent with every request, so entries can be dated up to today here.
    today: Option<NaiveDate>,
}

impl Engine {
    /// Starts the add-on program and waits for its hello.
    pub fn spawn(program: &Path) -> Result<Engine, EngineError> {
        let mut command = Command::new(program);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = spawn(&mut command).map_err(EngineError::Start)?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(EngineError::Start(io::Error::other("no pipes to the add-on")));
        };
        Engine::start(Box::new(input), output, Some(child), HELLO_TIMEOUT)
    }

    /// Talks to an add-on over any pair of streams (tests use pipes).
    pub fn over(input: impl Write + Send + 'static, output: impl Read + Send + 'static) -> Result<Engine, EngineError> {
        Engine::start(Box::new(input), output, None, HELLO_TIMEOUT)
    }

    fn start(input: Box<dyn Write + Send>, output: impl Read + Send + 'static, child: Option<Child>, hello_timeout: Duration) -> Result<Engine, EngineError> {
        let (tx, lines) = mpsc::channel();
        let reader = thread::Builder::new().name("books-addon-output".into()).spawn(move || {
            for line in BufReader::new(output).lines() {
                let failed = line.is_err();
                if tx.send(line).is_err() || failed {
                    break;
                }
            }
        });
        // Dropping the engine on any error below also stops the program.
        let mut engine = Engine { hello: Hello::default(), input: Some(input), lines, child, next_id: 1, broken: false, timeout: ANSWER_TIMEOUT, today: None };
        reader.map_err(EngineError::Start)?;
        let first = match engine.next_line(hello_timeout) {
            Ok(line) => line,
            // A program that ends or says nothing isn't the add-on.
            Err(EngineError::Stopped) => return Err(EngineError::NotBooks("it ended without a word".into())),
            Err(EngineError::Timeout) => return Err(EngineError::NotBooks("it didn't say hello".into())),
            Err(e) => return Err(e),
        };
        let hello = match serde_json::from_str::<HelloLine>(&first) {
            Ok(h) => h.hello,
            Err(_) => return Err(EngineError::NotBooks(format!("it said {:?}", first.chars().take(80).collect::<String>()))),
        };
        if hello.name != ENGINE_NAME {
            return Err(EngineError::NotBooks(format!("it's called {:?}", hello.name)));
        }
        if hello.protocol != PROTOCOL {
            return Err(EngineError::Protocol { theirs: hello.protocol });
        }
        engine.hello = hello;
        Ok(engine)
    }

    /// Who the add-on said it is.
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// The add-on stopped answering in step and should be started again.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// How long to wait for each answer.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    pub(super) fn timeout(&self) -> Duration {
        self.timeout
    }

    /// The day it is where the person is.
    pub fn set_today(&mut self, today: NaiveDate) {
        self.today = Some(today);
    }

    /// Opens a company file (closing any that was open). `user` is the name
    /// the add-on records in the company file's audit log.
    pub fn open(&mut self, path: &Path, user: &str) -> Result<CompanySummary, EngineError> {
        self.call("open", json!({"path": path.to_string_lossy(), "user": user}))
    }

    /// The trial balance on a date (the session date if `None`).
    pub fn trial_balance(&mut self, as_of: Option<NaiveDate>) -> Result<TrialBalance, EngineError> {
        let params = match as_of {
            Some(d) => json!({"as_of": d.format("%Y-%m-%d").to_string()}),
            None => json!({}),
        };
        self.call("trial_balance", params)
    }

    /// Closes the open company file.
    pub fn close(&mut self) -> Result<(), EngineError> {
        self.call::<Value>("close", json!({})).map(|_| ())
    }

    /// Sends one request and reads its answer.
    pub fn call<T: DeserializeOwned>(&mut self, method: &str, mut params: Value) -> Result<T, EngineError> {
        if let (Some(today), Some(params)) = (self.today, params.as_object_mut()) {
            params.insert("today".into(), json!(today.format("%Y-%m-%d").to_string()));
        }
        if self.broken {
            return Err(EngineError::Stopped);
        }
        let id = self.next_id;
        self.next_id += 1;
        let result = self.exchange(id, &json!({"id": id, "method": method, "params": params}).to_string());
        if let Err(e) = &result {
            if e.breaks_engine() {
                self.broken = true;
            }
        }
        serde_json::from_value(result?).map_err(|e| EngineError::Garbled(format!("{method}: {e}")))
    }

    fn exchange(&mut self, id: u64, request: &str) -> Result<Value, EngineError> {
        let input = self.input.as_mut().ok_or(EngineError::Stopped)?;
        input.write_all(request.as_bytes()).and_then(|()| input.write_all(b"\n")).and_then(|()| input.flush()).map_err(|_| EngineError::Stopped)?;
        let line = self.next_line(self.timeout)?;
        let answer: Answer = serde_json::from_str(&line).map_err(|e| EngineError::Garbled(e.to_string()))?;
        if answer.id != json!(id) {
            return Err(EngineError::Garbled(format!("answer {} to request {id}", answer.id)));
        }
        match (answer.ok, answer.error) {
            (_, Some(e)) => Err(EngineError::Refused { code: e.code, message: e.message }),
            (Some(ok), None) => Ok(ok),
            (None, None) => Err(EngineError::Garbled("an answer with neither ok nor error".into())),
        }
    }

    /// The next non-empty line from the add-on.
    fn next_line(&mut self, timeout: Duration) -> Result<String, EngineError> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(Ok(line)) if line.trim().is_empty() => continue,
                Ok(Ok(line)) => return Ok(line),
                Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => return Err(EngineError::Stopped),
                Err(RecvTimeoutError::Timeout) => return Err(EngineError::Timeout),
            }
        }
    }

    /// Stops the add-on and waits for it to end (up to a few seconds, then
    /// ends it). Needed before its program file is replaced or removed:
    /// Windows won't touch a running program's file.
    pub fn shut_down(mut self) {
        self.input = None;
        if let Some(child) = self.child.take() {
            wait_or_end(child);
        }
    }
}

impl Drop for Engine {
    /// Closing stdin tells the add-on to quit. It gets a few seconds to
    /// finish what it's doing, on a thread of its own so nothing waits.
    fn drop(&mut self) {
        self.input = None;
        if let Some(child) = self.child.take() {
            let _ = thread::Builder::new().name("books-addon-exit".into()).spawn(move || wait_or_end(child));
        }
    }
}

/// Starts the program. A program file that was only just written can be
/// briefly "busy" on Linux while another thread starts a process, so that
/// is tried again a few times.
fn spawn(command: &mut Command) -> io::Result<Child> {
    let mut tries = 0;
    loop {
        match command.spawn() {
            Err(e) if cfg!(unix) && e.raw_os_error() == Some(26) && tries < 10 => {
                tries += 1;
                thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

fn wait_or_end(mut child: Child) {
    let deadline = Instant::now() + EXIT_GRACE;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in add-on on a thread: says `hello`, then answers each
    /// request line with `respond`.
    fn fake(hello: &str, respond: impl Fn(Value) -> Option<String> + Send + 'static) -> Result<Engine, EngineError> {
        let (engine_in, to_engine) = io::pipe().unwrap();
        let (from_engine, engine_out) = io::pipe().unwrap();
        let hello = hello.to_string();
        thread::spawn(move || {
            let mut out = engine_out;
            if writeln!(out, "{hello}").is_err() {
                return;
            }
            for line in BufReader::new(engine_in).lines() {
                let Ok(line) = line else { return };
                let request: Value = serde_json::from_str(&line).unwrap();
                match respond(request) {
                    Some(answer) => {
                        if writeln!(out, "{answer}").is_err() {
                            return;
                        }
                    }
                    None => return,
                }
            }
        });
        Engine::over(to_engine, from_engine)
    }

    const HELLO: &str = r#"{"hello":{"name":"tally-books","protocol":1,"version":"0.1.1","schema":8}}"#;

    fn ok(request: &Value, body: Value) -> Option<String> {
        Some(json!({"id": request["id"], "ok": body}).to_string())
    }

    #[test]
    fn reads_the_hello() {
        let engine = fake(HELLO, |_| None).unwrap();
        assert_eq!(engine.hello(), &Hello { name: "tally-books".into(), protocol: 1, version: "0.1.1".into(), schema: 8 });
    }

    #[test]
    fn refuses_other_programs_and_protocols() {
        let other = fake(r#"{"hello":{"name":"something-else","protocol":1,"version":"1","schema":1}}"#, |_| None);
        assert!(matches!(other, Err(EngineError::NotBooks(_))));
        let chatty = fake("total 48", |_| None);
        assert!(matches!(chatty, Err(EngineError::NotBooks(_))));
        let newer = fake(r#"{"hello":{"name":"tally-books","protocol":2,"version":"0.9.0","schema":12}}"#, |_| None);
        match newer {
            Err(e @ EngineError::Protocol { theirs: 2 }) => assert!(e.to_string().contains("version 2")),
            other => panic!("expected a protocol error, got {:?}", other.err()),
        }
    }

    #[test]
    fn a_program_that_ends_at_once_is_not_the_addon() {
        let (_, to_engine) = io::pipe().unwrap();
        let (from_engine, engine_out) = io::pipe().unwrap();
        drop(engine_out);
        assert!(matches!(Engine::over(to_engine, from_engine), Err(EngineError::NotBooks(_))));
    }

    #[test]
    fn opens_a_company_and_reads_its_trial_balance() {
        let mut engine = fake(HELLO, |r| match r["method"].as_str().unwrap() {
            "open" => {
                assert_eq!(r["params"]["path"], "/books/Test Co.tally");
                assert_eq!(r["params"]["user"], "Sam");
                ok(&r, json!({
                    "name": "Test Co", "path": "/books/Test Co.tally",
                    "fiscal_year": {"start": "2027-02-01", "end": "2028-01-31"},
                    "session_date": "2027-02-01", "lock_date": null, "accounts": 75, "schema": 8
                }))
            }
            "trial_balance" => {
                assert_eq!(r["params"]["as_of"], "2027-03-31");
                ok(&r, json!({
                    "as_of": "2027-03-31",
                    "rows": [
                        {"number": 1060, "name": "Chequing - operating", "debit_cents": 105000, "credit_cents": 0},
                        {"number": 4100, "name": "Brand partnerships", "debit_cents": 0, "credit_cents": 105000}
                    ],
                    "total_debit_cents": 105000, "total_credit_cents": 105000, "balanced": true
                }))
            }
            _ => None,
        })
        .unwrap();
        let company = engine.open(Path::new("/books/Test Co.tally"), "Sam").unwrap();
        assert_eq!(company.name, "Test Co");
        assert_eq!(company.fiscal_year.end, NaiveDate::from_ymd_opt(2028, 1, 31).unwrap());
        assert_eq!(company.lock_date, None);
        assert_eq!(company.accounts, 75);
        // An add-on from before Books could be worked in.
        assert_eq!((company.test_file, company.writable), (false, None));
        let tb = engine.trial_balance(NaiveDate::from_ymd_opt(2027, 3, 31)).unwrap();
        assert_eq!(tb.rows.len(), 2);
        assert_eq!(tb.rows[0].debit_cents, 105_000);
        assert_eq!(tb.total_credit_cents, 105_000);
        assert!(tb.balanced);
    }

    #[test]
    fn says_what_day_it_is() {
        let mut engine = fake(HELLO, |r| {
            assert_eq!(r["params"]["today"], "2026-12-22");
            ok(&r, json!({}))
        })
        .unwrap();
        engine.set_today(NaiveDate::from_ymd_opt(2026, 12, 22).unwrap());
        engine.close().unwrap();
    }

    #[test]
    fn an_error_answer_keeps_the_engine_going() {
        let mut engine = fake(HELLO, |r| match r["method"].as_str().unwrap() {
            "trial_balance" => Some(json!({"id": r["id"], "error": {"code": "no_company", "message": "no company file is open"}}).to_string()),
            "close" => ok(&r, json!({})),
            _ => None,
        })
        .unwrap();
        let e = engine.trial_balance(None).unwrap_err();
        assert_eq!(e.code(), Some("no_company"));
        assert_eq!(e.to_string(), "no company file is open");
        assert!(!engine.is_broken());
        engine.close().unwrap();
    }

    #[test]
    fn an_answer_out_of_step_breaks_the_engine() {
        let mut engine = fake(HELLO, |r| Some(json!({"id": r["id"].as_u64().unwrap() + 100, "ok": {}}).to_string())).unwrap();
        assert!(matches!(engine.close(), Err(EngineError::Garbled(_))));
        assert!(engine.is_broken());
        assert!(matches!(engine.close(), Err(EngineError::Stopped)));
    }

    #[test]
    fn floats_for_money_are_refused() {
        let mut engine = fake(HELLO, |r| {
            ok(&r, json!({"as_of": "2027-03-31", "rows": [], "total_debit_cents": 1050.5, "total_credit_cents": 0, "balanced": false}))
        })
        .unwrap();
        assert!(matches!(engine.trial_balance(None), Err(EngineError::Garbled(_))));
    }

    #[test]
    fn a_silent_engine_times_out() {
        let (engine_in, to_engine) = io::pipe().unwrap();
        let (from_engine, engine_out) = io::pipe().unwrap();
        let hold = thread::spawn(move || {
            let mut out = engine_out;
            writeln!(out, "{HELLO}").unwrap();
            // Read the request, never answer, and keep the pipe open until the test ends.
            let mut line = String::new();
            let mut input = BufReader::new(engine_in);
            let _ = input.read_line(&mut line);
            let _ = input.read_line(&mut line);
            drop(out);
        });
        let mut engine = Engine::over(to_engine, from_engine).unwrap();
        engine.set_timeout(Duration::from_millis(100));
        assert!(matches!(engine.close(), Err(EngineError::Timeout)));
        assert!(engine.is_broken());
        drop(engine);
        hold.join().unwrap();
    }

    #[test]
    fn a_stopped_engine_says_so() {
        let mut engine = fake(HELLO, |_| None).unwrap();
        assert!(matches!(engine.close(), Err(EngineError::Stopped)));
        assert!(engine.is_broken());
    }
}
