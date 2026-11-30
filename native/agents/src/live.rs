//! Watching a chat's browser live (FeedHQ docs/bots.md, "Watch the browser
//! live").
//!
//! While any chat with Chrome on is working, the engine tells FeedHQ which
//! ones every few seconds (`POST /api/agents/browser`, Bearer bhq_…). FeedHQ
//! keeps a "watch" row for each and says which ones someone has open. Only
//! for those does Billable send pictures of Chrome, through the same
//! check-in as a takeover (`/api/agents/takeover/<id>/mac`, takeover.rs).
//!
//! When the person taps Take control, the row goes live: the engine stops
//! the chat's turn (so it doesn't fight them for the mouse), their taps and
//! typing are played, and Done starts the chat again with a message saying
//! the browser was handed back.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use base64::Engine as _;
use serde_json::{json, Value};

use crate::computer;
use crate::takeover::{self, Screen};

/// How often the engine reports its browser chats.
pub const REPORT_EVERY: Duration = Duration::from_secs(3);
/// With nobody looking for this long, pictures stop.
const QUIET_AFTER: Duration = Duration::from_secs(10);
const OFFLINE_LIMIT: Duration = Duration::from_secs(30);

/// One chat as FeedHQ answered the report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub thread: String,
    pub id: String,
    /// "watch", or "ask" (the chat asked for the person: takeover.rs has it).
    pub kind: String,
    pub status: String,
    pub watched: bool,
}

impl Listed {
    /// Someone is looking, or has taken control: pictures should flow.
    pub fn wants_pictures(&self) -> bool {
        self.kind == "watch" && (self.watched || self.status == "live")
    }
}

fn clean_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// Tell FeedHQ which chats are working in Chrome now (an empty list ends them all).
pub fn report(threads: &[String]) -> Result<Vec<Listed>, String> {
    let (origin, token) = takeover::credentials().ok_or("not connected")?;
    report_to(&origin, &token, threads)
}

pub fn report_to(origin: &str, token: &str, threads: &[String]) -> Result<Vec<Listed>, String> {
    let agent = takeover::http();
    let list: Vec<&String> = threads.iter().take(20).collect();
    let (status, answer) = takeover::post(&agent, &format!("{origin}/api/agents/browser"), token, &json!({ "threads": list }))?;
    if status != 200 {
        return Err(format!("FeedHQ answered {status}"));
    }
    Ok(answer
        .get("threads")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let s = |k: &str| t.get(k).and_then(Value::as_str).map(str::to_string);
            let id = s("id").filter(|i| clean_id(i))?;
            Some(Listed { thread: s("threadId")?, id, kind: s("kind").unwrap_or_default(), status: s("status").unwrap_or_default(), watched: t.get("watched").and_then(Value::as_bool).unwrap_or(false) })
        })
        .collect())
}

/// How a watch ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchEnd {
    /// Nobody is looking any more.
    Quiet,
    /// The chat stopped using Chrome, the row ended or ran out, or FeedHQ
    /// can't be reached.
    Over,
    /// They took control and handed it back (with what they said).
    Back(Option<String>),
}

pub fn watch(id: &str, stop: &AtomicBool, on_take: &mut dyn FnMut()) -> WatchEnd {
    let Some((origin, token)) = takeover::credentials() else {
        return WatchEnd::Over;
    };
    let mut screen = takeover::MacScreen::default();
    watch_with(&origin, &token, id, stop, &mut screen, on_take)
}

/// Send pictures while someone looks; play their inputs once they take control.
pub fn watch_with(origin: &str, token: &str, id: &str, stop: &AtomicBool, screen: &mut dyn Screen, on_take: &mut dyn FnMut()) -> WatchEnd {
    let agent = takeover::http();
    let url = format!("{origin}/api/agents/takeover/{id}/mac");
    let mut ack: i64 = 0;
    let mut last_hash: Option<u64> = None;
    let mut last_sent = Instant::now() - Duration::from_secs(60);
    let mut live = false;
    let mut quiet_since: Option<Instant> = None;
    let mut offline_since: Option<Instant> = None;
    // The display on (a headless Mac's sleeps) and Chrome in front.
    screen.prepare();
    let mut region = screen.region();
    let mut direct = takeover::Direct::default();
    let end = loop {
        // Stopped from outside only counts while just watching: once they
        // have it, it ends when they hand it back.
        if stop.load(Ordering::SeqCst) && !live {
            break WatchEnd::Over;
        }
        let mut body = json!({ "ack": ack });
        direct.tell(&mut body);
        region = screen.region();
        // Over the direct link, pictures go to FeedHQ only every few seconds.
        let linked = direct.up();
        let capture = if linked && last_sent.elapsed() < Duration::from_secs(3) { Err(String::new()) } else { screen.capture(region) };
        match capture {
            Ok(jpeg) => {
                let h = takeover::hash(&jpeg);
                if last_hash != Some(h) || last_sent.elapsed() >= Duration::from_secs(10) {
                    let (w, hgt) = computer::jpeg_size(&jpeg).unwrap_or((region.w as u32, region.h as u32));
                    body["frame"] = json!(base64::engine::general_purpose::STANDARD.encode(&jpeg));
                    body["w"] = json!(w);
                    body["h"] = json!(hgt);
                    last_hash = Some(h);
                    last_sent = Instant::now();
                }
            }
            Err(e) if !e.is_empty() => body["problem"] = json!(e),
            Err(_) => {}
        }
        let answer = match takeover::post(&agent, &url, token, &body) {
            Ok((200, v)) => v,
            Ok((404, _)) | Ok((401, _)) => break WatchEnd::Over,
            other => {
                if let Ok((status, _)) = &other {
                    eprintln!("live: FeedHQ answered {status}");
                }
                if offline_since.get_or_insert_with(Instant::now).elapsed() > OFFLINE_LIMIT {
                    break WatchEnd::Over;
                }
                takeover::nap(Duration::from_secs(2), if live { &NEVER } else { stop });
                continue;
            }
        };
        offline_since = None;
        direct.heard(&answer);
        if live {
            for input in answer.get("inputs").and_then(Value::as_array).into_iter().flatten() {
                let n = input.get("n").and_then(Value::as_i64).unwrap_or(0);
                if n <= ack {
                    continue;
                }
                if let Err(e) = screen.play(region, input) {
                    eprintln!("live: {e}");
                }
                ack = n;
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        match answer.get("status").and_then(Value::as_str).unwrap_or("") {
            "done" => break WatchEnd::Back(answer.get("note").and_then(Value::as_str).map(str::to_string)),
            "live" => {
                if !live {
                    live = true;
                    on_take();
                    if answer.get("viewer").and_then(Value::as_str) == Some("phone") {
                        screen.fit_phone();
                        region = screen.region();
                    }
                    // Inputs sent before this answer play from the next one.
                    continue;
                }
            }
            "waiting" => {}
            _ => break WatchEnd::Over,
        }
        if !live {
            if answer.get("watched").and_then(Value::as_bool).unwrap_or(false) {
                quiet_since = None;
            } else if quiet_since.get_or_insert_with(Instant::now).elapsed() > QUIET_AFTER {
                break WatchEnd::Quiet;
            }
        }
        if direct.up() {
            direct.run(Duration::from_secs(1), screen, &mut region, live, if live { &NEVER } else { stop });
        } else {
            takeover::nap(if live || direct.connecting() { Duration::from_millis(120) } else { Duration::from_millis(450) }, if live { &NEVER } else { stop });
        }
    };
    let _ = region;
    screen.finish();
    end
}

static NEVER: AtomicBool = AtomicBool::new(false);

/// What the chat hears when the person hands the browser back.
pub fn handed_back(note: Option<&str>) -> String {
    let said = note.map(str::trim).filter(|n| !n.is_empty()).map(|n| format!(" I said: \"{n}\".")).unwrap_or_default();
    format!("I took over the browser for a moment and handed it back.{said} Look at the page again (it has probably changed), then carry on with what you were doing.")
}

/// Said to a chat whose Chrome was switched on while it was working.
pub fn chrome_now_on() -> String {
    "Chrome is on for this chat now, so the Claude in Chrome tools and hand_browser_to_person are there. Carry on with what I asked.".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::Region;
    use crate::http::{read_request, write_response};
    use std::{
        io::BufReader,
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    const R: Region = Region { x: 0.0, y: 0.0, w: 800.0, h: 600.0 };

    struct Fake {
        played: Arc<Mutex<Vec<Value>>>,
        pictures: u32,
        finished: u32,
    }

    impl Screen for Fake {
        fn region(&mut self) -> Region {
            R
        }
        fn capture(&mut self, _: Region) -> Result<Vec<u8>, String> {
            self.pictures += 1;
            Ok(vec![0xFF, 0xD8, (self.pictures % 250) as u8])
        }
        fn play(&mut self, _: Region, input: &Value) -> Result<(), String> {
            self.played.lock().unwrap().push(input.clone());
            Ok(())
        }
        fn finish(&mut self) {
            self.finished += 1;
        }
    }

    fn serve(answers: Vec<Value>) -> (String, Arc<Mutex<Vec<Value>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", l.local_addr().unwrap());
        let log: Arc<Mutex<Vec<Value>>> = Arc::default();
        let keep = log.clone();
        std::thread::spawn(move || {
            let mut i = 0;
            for s in l.incoming() {
                let s = s.unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut w = s;
                while let Ok(Some(req)) = read_request(&mut r) {
                    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                    keep.lock().unwrap().push(json!({"path": req.path, "body": body}));
                    let answer = answers.get(i).cloned().unwrap_or_else(|| answers.last().cloned().unwrap());
                    i += 1;
                    write_response(&mut w, 200, &[("Content-Type", "application/json")], answer.to_string().as_bytes(), true).unwrap();
                }
            }
        });
        (origin, log)
    }

    #[test]
    fn reads_the_report() {
        let (origin, log) = serve(vec![json!({"ok": true, "threads": [
            {"threadId": "t_1", "id": "0b7d2c1e-0000-4000-8000-000000000001", "kind": "watch", "status": "waiting", "watched": true},
            {"threadId": "t_2", "id": "nope; drop table", "kind": "watch", "status": "waiting", "watched": true},
            {"threadId": "t_3", "id": "0b7d2c1e-0000-4000-8000-000000000003", "kind": "ask", "status": "waiting", "watched": false}
        ]})]);
        let listed = report_to(&origin, "bhq_test", &["t_1".into(), "t_3".into()]).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed[0].wants_pictures());
        assert!(!listed[1].wants_pictures());
        assert_eq!(log.lock().unwrap()[0]["body"]["threads"], json!(["t_1", "t_3"]));
    }

    #[test]
    fn pictures_while_watched_then_quiet_when_nobody_looks() {
        let stop = AtomicBool::new(false);
        let (origin, log) = serve(vec![json!({"status": "waiting", "watched": true, "inputs": [{"n": 1, "t": "tap", "x": 0.5, "y": 0.5}]}), json!({"status": "ended", "inputs": []})]);
        let played: Arc<Mutex<Vec<Value>>> = Arc::default();
        let mut fake = Fake { played: played.clone(), pictures: 0, finished: 0 };
        let mut took = 0;
        let end = watch_with(&origin, "bhq_test", "0b7d2c1e-0000-4000-8000-000000000001", &stop, &mut fake, &mut || took += 1);
        assert_eq!(end, WatchEnd::Over);
        // Watching only: nothing played, nobody took it.
        assert!(played.lock().unwrap().is_empty());
        assert_eq!(took, 0);
        assert_eq!(fake.finished, 1);
        assert!(log.lock().unwrap()[0]["body"]["frame"].is_string());
    }

    #[test]
    fn take_control_stops_the_chat_plays_and_hands_back() {
        let stop = AtomicBool::new(false);
        let (origin, _) = serve(vec![
            json!({"status": "waiting", "watched": true, "inputs": []}),
            json!({"status": "live", "viewer": "computer", "inputs": []}),
            json!({"status": "live", "inputs": [{"n": 1, "t": "type", "text": "4821"}, {"n": 2, "t": "key", "key": "return"}]}),
            json!({"status": "done", "note": "code in", "inputs": []}),
        ]);
        let played: Arc<Mutex<Vec<Value>>> = Arc::default();
        let mut fake = Fake { played: played.clone(), pictures: 0, finished: 0 };
        let mut took = 0;
        // Stopping the chat (as the engine does) doesn't end it once they have it.
        let end = watch_with(&origin, "bhq_test", "0b7d2c1e-0000-4000-8000-000000000001", &stop, &mut fake, &mut || {
            took += 1;
            stop.store(true, Ordering::SeqCst);
        });
        assert_eq!(end, WatchEnd::Back(Some("code in".into())));
        assert_eq!(took, 1);
        let kinds: Vec<String> = played.lock().unwrap().iter().map(|i| i["t"].as_str().unwrap().to_string()).collect();
        assert_eq!(kinds, ["type", "key"]);
        assert!(handed_back(Some("code in")).contains("\"code in\""));
    }

    #[test]
    fn stopped_while_watching_ends() {
        let stop = AtomicBool::new(true);
        let (origin, _) = serve(vec![json!({"status": "waiting", "watched": true, "inputs": []})]);
        let mut fake = Fake { played: Arc::default(), pictures: 0, finished: 0 };
        assert_eq!(watch_with(&origin, "bhq_test", "0b7d2c1e-0000-4000-8000-000000000001", &stop, &mut fake, &mut || {}), WatchEnd::Over);
    }
}
