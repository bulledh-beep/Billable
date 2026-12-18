//! A change to something a texted make job made goes on in the same chat
//! (its folder, sources and session), against the fake Claude Code CLI.
//! Its own test binary: it points HOME at a temp folder.

use std::{
    path::{Path, PathBuf},
    sync::{mpsc::Receiver, Arc},
    time::{Duration, Instant},
};

use billable_agents::{
    texting::{JobHow, TextEngine},
    Engine, EngineConfig, MemorySecrets,
};
use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(20);

fn install_fake(dir: &Path, name: &str) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fakes").join(format!("{name}.py"));
    let dst = dir.join(name);
    std::fs::copy(&src, &dst).unwrap();
    if cfg!(windows) {
        // An npm-style cmd-shim (as for claude.cmd), with Python in place of
        // Node, so the engine runs it the way it runs npm's.
        let cmd = dir.join(format!("{name}.cmd"));
        let shim = format!(
            "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=python3\"\r\n)\r\n\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\{name}\" %*\r\n"
        );
        std::fs::write(&cmd, shim).unwrap();
        return cmd;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dst
}

struct H {
    engine: Engine,
    rx: Receiver<String>,
    next: u32,
}

impl H {
    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = format!("r{}", self.next);
        self.engine.handle(&json!({"v":1,"type":"request","id":id,"method":method,"params":params}).to_string());
        let until = Instant::now() + WAIT;
        loop {
            let msg = self.rx.recv_timeout(until.saturating_duration_since(Instant::now())).unwrap_or_else(|_| panic!("no reply to {method}"));
            let v: Value = serde_json::from_str(&msg).unwrap();
            if v["type"] == "reply" && v["id"] == json!(id) {
                assert_eq!(v["ok"], json!(true), "{method}: {v}");
                return v["result"].clone();
            }
        }
    }

    /// Wait until the chat's turn is over.
    fn idle(&mut self, thread: &str) {
        let until = Instant::now() + WAIT;
        while self.engine.job_running(thread) != Some(false) {
            assert!(Instant::now() < until, "{thread} never finished");
            std::thread::sleep(Duration::from_millis(100));
        }
        // Let the turn's last events settle.
        std::thread::sleep(Duration::from_millis(200));
    }

    fn user_texts(&mut self, thread: &str) -> Vec<String> {
        self.call("thread.get", json!({"threadId": thread}))["items"].as_array().unwrap().iter().filter(|i| i["kind"] == "user").filter_map(|i| i["text"].as_str().map(str::to_string)).collect()
    }
}

fn make(folder: &str) -> JobHow {
    JobHow { kind: Some("make".into()), model: Some("opus".into()), mode: Some("auto".into()), folder: Some(folder.into()), ..Default::default() }
}

#[test]
fn a_change_goes_on_in_the_chat_that_made_it() {
    if !std::process::Command::new("python3").arg("--version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("python3 isn't available; skipping");
        return;
    }
    let dir: PathBuf = std::env::temp_dir().join(format!("billable-make-continue-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let claude = install_fake(&dir, "claude");
    let codex = install_fake(&dir, "codex");
    // This test binary has this one test, so nothing else reads HOME meanwhile.
    std::env::set_var("HOME", &dir);
    let mut cfg = EngineConfig::new(dir.join("agents.db"), dir.join("work"), "http://127.0.0.1:9", Arc::new(MemorySecrets::default()));
    cfg.claude_bin = Some(claude);
    cfg.codex_bin = Some(codex);
    cfg.login_shell = false;
    let (engine, rx) = Engine::new(cfg).unwrap();
    let mut h = H { engine, rx, next: 0 };
    h.call("hello", json!({}));

    // v1: a fresh chat in its own make folder.
    let first = h.engine.start_job("Med spa carousel", "Make a 6-slide carousel.", &make("med-spa-carousel-cd8631")).unwrap();
    h.idle(&first);
    let folder = dir.join("FeedHQ/Made/med-spa-carousel-cd8631");
    assert!(folder.is_dir());

    // v2: the change goes into that chat, not a new one, and only the short prompt is sent.
    let how = JobHow { thread: Some(first.clone()), continue_prompt: Some("Make it as v2: less AI-looking.".into()), ..make("med-spa-carousel-8c9fe9") };
    let second = h.engine.start_job("Med spa carousel", "The whole brief again.", &how).unwrap();
    assert_eq!(second, first);
    h.idle(&first);
    assert_eq!(h.user_texts(&first), vec!["Make a 6-slide carousel.".to_string(), "Make it as v2: less AI-looking.".to_string()]);
    // No second folder was made for it.
    assert!(!dir.join("FeedHQ/Made/med-spa-carousel-8c9fe9").exists());

    // A chat that's gone: a fresh one with the whole brief.
    let how = JobHow { thread: Some("t_gone".into()), continue_prompt: Some("Make it as v3.".into()), ..make("med-spa-carousel-aa11bb") };
    let third = h.engine.start_job("Med spa carousel", "The whole brief again.", &how).unwrap();
    assert_ne!(third, first);
    h.idle(&third);
    assert_eq!(h.user_texts(&third), vec!["The whole brief again.".to_string()]);

    // Not a make chat (an ordinary chat of theirs): never written into.
    let mine = h.call("thread.create", json!({"agent": "claude", "model": "opus"}))["thread"]["id"].as_str().unwrap().to_string();
    let how = JobHow { thread: Some(mine.clone()), continue_prompt: Some("Make it as v2.".into()), ..make("other-112233") };
    assert_ne!(h.engine.start_job("Other", "Fresh brief.", &how).unwrap(), mine);

    let _ = std::fs::remove_dir_all(&dir);
}
