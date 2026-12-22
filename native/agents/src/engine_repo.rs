//! The engine's side of code review: a checkpoint before each turn, what a
//! turn changed, diffs, undo, commit, rewind, separate copies for jobs and
//! the browser switch. Git itself is in git.rs.

use super::*;
use crate::git::{self, FileDiff, Git};

/// Kept in the engine's meta table, per turn: `ckpt/<thread>/<turn>`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Checkpoint {
    pub root: PathBuf,
    /// The folder before the turn.
    pub tree: String,
    /// The folder after it (once it ended).
    #[serde(default)]
    pub end: Option<String>,
    pub at: String,
}

/// A job's separate copy: `copy/<thread>`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Copy {
    /// The repository it came from.
    pub root: PathBuf,
    pub dest: PathBuf,
    pub branch: String,
    /// The commit it started from.
    pub base: String,
    #[serde(default)]
    pub brought_in: bool,
}

fn ckpt_key(thread: &str, turn: &str) -> String {
    format!("ckpt/{thread}/{turn}")
}

fn copy_key(thread: &str) -> String {
    format!("copy/{thread}")
}

fn browser_key(thread: &str) -> String {
    format!("browser/{thread}")
}

fn summary(files: &[FileDiff]) -> TurnChanges {
    TurnChanges {
        files: files.iter().map(|f| ChangedFile { path: f.path.clone(), old_path: f.old_path.clone(), status: f.status.into(), added: f.added, removed: f.removed }).collect(),
        added: files.iter().map(|f| f.added).sum(),
        removed: files.iter().map(|f| f.removed).sum(),
    }
}

/// Every path a set of diffs touches (both sides of a rename).
fn touched(files: &[FileDiff]) -> Vec<String> {
    let mut out = Vec::new();
    for f in files {
        if let Some(old) = &f.old_path {
            out.push(old.clone());
        }
        out.push(f.path.clone());
    }
    out
}

fn text_param(p: &Value, key: &str) -> Option<String> {
    p.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

impl State {
    // ---------- Checkpoints ----------

    pub(super) fn checkpoint(&self, thread: &str, turn: &str) -> Option<Checkpoint> {
        self.store.meta(&ckpt_key(thread, turn)).ok().flatten().and_then(|v| serde_json::from_str(&v).ok())
    }

    fn save_checkpoint(&self, thread: &str, turn: &str, c: &Checkpoint) {
        if let Ok(v) = serde_json::to_string(c) {
            let _ = self.store.set_meta(&ckpt_key(thread, turn), &v);
        }
    }

    pub(super) fn copy_of(&self, thread: &str) -> Option<Copy> {
        self.store.meta(&copy_key(thread)).ok().flatten().and_then(|v| serde_json::from_str(&v).ok())
    }

    pub(super) fn browser_on(&self, thread: &str) -> bool {
        self.store.meta(&browser_key(thread)).ok().flatten().as_deref() == Some("1")
    }

    pub(super) fn set_browser(&self, thread: &str, on: bool) {
        let _ = if on { self.store.set_meta(&browser_key(thread), "1") } else { self.store.delete_meta(&browser_key(thread)) };
    }

    /// A message that needs a browser (a site, a link, a form, a CAPTCHA)
    /// turns Chrome on for a Claude Code chat by itself, and says so.
    pub(super) fn browser_if_needed(&self, thread: &str, agent: &str, text: &str) {
        if agent != crate::claude::AGENT_ID || self.browser_on(thread) || !needs_browser(text) {
            return;
        }
        self.set_browser(thread, true);
        self.emit(Event::ThreadBrowser { thread_id: thread.to_string(), on: true });
    }

    /// Git and the repository a chat works in, if it works in one.
    pub(super) fn repo_of(&self, thread: &str) -> Option<(Git, PathBuf)> {
        let git = self.git.clone()?;
        let dir = self.work_dir(thread).ok()?;
        let root = git.root(&dir)?;
        Some((git, root))
    }

    /// Start a turn's agent, after a checkpoint of its folder when it works
    /// in a repository (a lookup never changes anything, so it gets none).
    pub(super) fn start_agent(&mut self, thread: &str, prompt: &str, session: Option<String>) {
        let Some(turn) = self.turns.get(thread) else {
            return;
        };
        let turn_id = turn.id.clone();
        if turn.lookup {
            return self.launch_agent(thread, prompt, session);
        }
        let Some((git, root)) = self.repo_of(thread) else {
            return self.launch_agent(thread, prompt, session);
        };
        let (tx, thread, prompt) = (self.tx.clone(), thread.to_string(), prompt.to_string());
        std::thread::spawn(move || {
            let point = match git.snapshot(&root) {
                Ok(tree) => Some(Checkpoint { root, tree, end: None, at: now_iso() }),
                Err(e) => {
                    eprintln!("[agents] no checkpoint for this turn: {e}");
                    None
                }
            };
            let _ = tx.send(Cmd::Checkpointed { thread, turn_id, prompt, session, point: point.map(Box::new) });
        });
    }

    pub(super) fn checkpointed(&mut self, thread: &str, turn_id: &str, prompt: &str, session: Option<String>, point: Option<Checkpoint>) {
        let Some(turn) = self.turns.get(thread).filter(|t| t.id == turn_id) else {
            return;
        };
        if turn.stop_at.is_some() {
            return self.finish_turn(thread, TurnStatus::Stopped, None, None);
        }
        if let Some(p) = point {
            self.save_checkpoint(thread, turn_id, &p);
        }
        self.launch_agent(thread, prompt, session);
    }

    /// After a turn: what it changed, as a changes item, when it changed
    /// anything.
    pub(super) fn after_turn(&mut self, thread: &str, turn_id: &str) {
        let (Some(point), Some(git)) = (self.checkpoint(thread, turn_id), self.git.clone()) else {
            return;
        };
        let (tx, thread, turn_id) = (self.tx.clone(), thread.to_string(), turn_id.to_string());
        std::thread::spawn(move || {
            let Ok(end) = git.snapshot(&point.root) else {
                return;
            };
            let files = if end == point.tree { Vec::new() } else { git.diff(&point.root, &point.tree, &end, &[]).unwrap_or_default() };
            let _ = tx.send(Cmd::TurnChanged { thread, turn_id, end, files });
        });
    }

    pub(super) fn turn_changed(&mut self, thread: &str, turn_id: &str, end: String, files: Vec<FileDiff>) {
        let Some(mut point) = self.checkpoint(thread, turn_id) else {
            return;
        };
        point.end = Some(end);
        self.save_checkpoint(thread, turn_id, &point);
        if files.is_empty() || self.store.thread(thread).ok().flatten().is_none() {
            return;
        }
        let changes = summary(&files);
        self.add_item(thread, Some(turn_id), ItemKind::Changes, None, |i| i.changes = Some(changes));
    }

    // ---------- Requests ----------

    /// repo.* and the rewind and browser requests. Slow git work runs off
    /// the engine thread and answers through Cmd::Answer.
    pub(super) fn repo_request(&mut self, method: &str, p: &Value, to: ReplyTo) {
        let Some(thread) = text_param(p, "threadId") else {
            return self.reply(&to, Err(ProtoError::bad_request("Say which chat.")));
        };
        if let Err(e) = self.thread(&thread) {
            return self.reply(&to, Err(e));
        }
        match method {
            "thread.setBrowser" => {
                let on = p.get("on").and_then(Value::as_bool).unwrap_or(false);
                self.set_browser(&thread, on);
                self.reply(&to, Ok(json!({ "browser": on })));
                // Claude Code only learns its tools when it starts, so a turn
                // already running without Chrome stops and carries on with it.
                if on && self.turns.contains_key(&thread) && self.running_without_chrome(&thread) {
                    let _ = self.turn_stop(&thread);
                    self.resume.insert(thread.clone(), crate::live::chrome_now_on());
                }
                return;
            }
            "thread.rewind" => {
                let result = self.rewind(&thread, &text_param(p, "turnId").unwrap_or_default());
                return self.reply(&to, result);
            }
            "repo.init" => {
                let result = match (self.git.clone(), self.store.thread(&thread).ok().flatten().and_then(|t| t.cwd).map(PathBuf::from)) {
                    (None, _) => Err(ProtoError::bad_request("Git isn't on this Mac. Install Apple's developer tools (xcode-select --install in Terminal) first.")),
                    (Some(_), None) => Err(ProtoError::bad_request("Pick a folder for this chat first.")),
                    (Some(g), Some(dir)) if g.root(&dir).is_some() => Ok(json!({ "git": true })),
                    (Some(g), Some(dir)) => g.init(&dir).map(|_| json!({ "git": true })).map_err(ProtoError::bad_request),
                };
                return self.reply(&to, result);
            }
            _ => {}
        }
        let Some((git, root)) = self.repo_of(&thread) else {
            let tracked = self.store.thread(&thread).ok().flatten().and_then(|t| t.cwd).is_some();
            let result = if method == "repo.changes" { Ok(json!({ "git": false, "canTrack": tracked && self.git.is_some() })) } else { Err(ProtoError::bad_request("This chat's folder isn't a git repository.")) };
            return self.reply(&to, result);
        };
        let turn = text_param(p, "turnId");
        let point = turn.as_deref().and_then(|t| self.checkpoint(&thread, t));
        if turn.is_some() && point.is_none() {
            return self.reply(&to, Err(ProtoError::bad_request("There's no checkpoint for that reply.")));
        }
        let running = self.turns.get(&thread).map(|t| t.id.clone());
        let copy = self.copy_of(&thread);
        let p = p.clone();
        let method = method.to_string();
        let tx = self.tx.clone();
        // A copy's work is everything since it was made; otherwise what
        // isn't committed yet, or one reply's changes.
        let base = match (&point, &copy) {
            (Some(c), _) => c.tree.clone(),
            (None, Some(c)) => c.base.clone(),
            (None, None) => git.head_tree(&root),
        };
        let fixed_end = point.as_ref().filter(|_| running.as_deref() != turn.as_deref()).and_then(|c| c.end.clone());
        std::thread::spawn(move || {
            let end = || fixed_end.clone().map(Ok).unwrap_or_else(|| git.snapshot(&root));
            let paths: Vec<String> = p.get("paths").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
            let result: Result<Value, String> = match method.as_str() {
                "repo.changes" => end().and_then(|end| git.diff(&root, &base, &end, &paths)).map(|files| {
                    json!({
                        "git": true,
                        "root": root.to_string_lossy(),
                        "branch": git.branch(&root),
                        "scope": if turn.is_some() { "turn" } else if copy.is_some() { "copy" } else { "open" },
                        "files": files,
                        "copy": copy.as_ref().map(|c| json!({ "branch": c.branch, "into": c.root.to_string_lossy(), "broughtIn": c.brought_in })),
                    })
                }),
                "repo.undo" => (|| {
                    let path = text_param(&p, "path").ok_or("Say which file.")?;
                    let end = end()?;
                    let files = git.diff(&root, &base, &end, std::slice::from_ref(&path))?;
                    let file = files.iter().find(|f| f.path == path || f.old_path.as_deref() == Some(&path)).ok_or("That file has no changes to undo.")?;
                    match p.get("hunk").and_then(Value::as_u64) {
                        Some(n) => {
                            let hunk = file.hunks.get(n as usize).ok_or("That part isn't there any more.")?;
                            git.undo_hunk(&root, file, hunk)?;
                        }
                        None => git.restore(&root, &base, &touched(std::slice::from_ref(file)))?,
                    }
                    Ok(json!({ "ok": true }))
                })(),
                "repo.undoAll" => end().and_then(|end| git.diff(&root, &base, &end, &paths)).and_then(|files| git.restore(&root, &base, &touched(&files)).map(|_| json!({ "ok": true, "files": files.len() }))),
                "repo.commit" => match text_param(&p, "message") {
                    None => Err("Write a commit message first.".into()),
                    Some(message) => git.commit(&root, &message, &paths).map(|sha| json!({ "commit": sha })),
                },
                "repo.bringIn" => match &copy {
                    None => Err("This chat doesn't work in a separate copy.".into()),
                    Some(c) => git.bring_in(&c.dest, &c.base, &c.root).map(|files| json!({ "files": files })),
                },
                "repo.dropCopy" => match &copy {
                    None => Err("This chat doesn't work in a separate copy.".into()),
                    Some(c) => git.remove_worktree(&c.root, &c.dest, &c.branch).map(|_| json!({ "ok": true })),
                },
                _ => Err("Billable doesn't know that request.".into()),
            };
            let followup = match (method.as_str(), &result) {
                ("repo.bringIn", Ok(_)) => Some(Cmd::CopyDone { thread: thread.clone(), dropped: false }),
                ("repo.dropCopy", Ok(_)) => Some(Cmd::CopyDone { thread: thread.clone(), dropped: true }),
                _ => None,
            };
            if let Some(cmd) = followup {
                let _ = tx.send(cmd);
            }
            let _ = tx.send(Cmd::Answer { to, result: result.map_err(ProtoError::bad_request) });
        });
    }

    /// A copy was brought in (it stays, marked) or dropped (the chat goes
    /// back to the repository's own folder).
    pub(super) fn copy_done(&mut self, thread: &str, dropped: bool) {
        let Some(mut c) = self.copy_of(thread) else {
            return;
        };
        if dropped {
            let _ = self.store.delete_meta(&copy_key(thread));
            if let Ok(Some(mut t)) = self.store.thread(thread) {
                t.cwd = Some(c.root.to_string_lossy().to_string());
                t.updated_at = now_iso();
                self.save_thread(&t);
            }
        } else {
            c.brought_in = true;
            if let Ok(v) = serde_json::to_string(&c) {
                let _ = self.store.set_meta(&copy_key(thread), &v);
            }
        }
    }

    /// Back to before `turn`: its folder as it was then, and the chat from
    /// that message on gone. The agent starts fresh next time, with a
    /// handoff of what's left.
    fn rewind(&mut self, thread: &str, turn: &str) -> Result<Value, ProtoError> {
        if self.turns.contains_key(thread) {
            return Err(ProtoError::new(ErrorCode::Busy, "Stop the chat before rewinding it."));
        }
        let items = self.store.items(thread).map_err(store_err)?;
        let first = items.iter().find(|i| i.turn_id.as_deref() == Some(turn)).ok_or_else(|| ProtoError::bad_request("That reply isn't in this chat."))?;
        let said = items.iter().find(|i| i.turn_id.as_deref() == Some(turn) && i.kind == ItemKind::User).cloned();
        let mut restored: Vec<String> = Vec::new();
        if let (Some(point), Some(git)) = (self.checkpoint(thread, turn), self.git.clone()) {
            let now = git.snapshot(&point.root).map_err(ProtoError::bad_request)?;
            let files = git.diff(&point.root, &point.tree, &now, &[]).map_err(ProtoError::bad_request)?;
            restored = touched(&files);
            git.restore(&point.root, &point.tree, &restored).map_err(ProtoError::bad_request)?;
            // Later checkpoints go with the turns they belonged to.
            let later: Vec<String> = self
                .store
                .meta_with_prefix(&format!("ckpt/{thread}/"))
                .map_err(store_err)?
                .into_iter()
                .filter(|(_, v)| serde_json::from_str::<Checkpoint>(v).is_ok_and(|c| c.at >= point.at))
                .map(|(k, _)| k)
                .collect();
            for k in later {
                let _ = self.store.delete_meta(&k);
            }
        }
        let removed = self.store.delete_items_from(thread, &first.id).map_err(store_err)?;
        for agent in [claude::AGENT_ID, codex::AGENT_ID, crate::antigravity::AGENT_ID] {
            let _ = self.store.clear_session(thread, agent);
        }
        if let Some(mut run) = self.claude.remove(thread) {
            run.session.stop();
        }
        self.drop_agy(thread);
        if let Some(c) = self.codex.as_mut() {
            c.loaded.remove(thread);
        }
        if let Ok(Some(mut t)) = self.store.thread(thread) {
            let last = self.store.items(thread).ok().and_then(|i| i.into_iter().rev().find_map(|i| i.text.filter(|t| !t.trim().is_empty())));
            t.preview = last.map(|l| one_line(&l, 140)).unwrap_or_default();
            t.updated_at = now_iso();
            self.save_thread(&t);
        }
        Ok(json!({ "removed": removed, "restored": restored, "text": said.as_ref().and_then(|i| i.text.clone()), "attachments": said.and_then(|i| i.attachments) }))
    }

    // ---------- Jobs' copies ----------

    /// A separate copy of the coordinator's repository for a new job, on a
    /// branch of its own. Returns the folder it works in.
    pub(super) fn make_copy(&mut self, lead: &Thread, job: &str, title: &str) -> Result<(String, String), String> {
        let (git, root) = self.repo_of(&lead.id).ok_or("The coordinator's folder isn't a git repository, so there's nothing to copy.")?;
        let dest = self.cfg.db_path.parent().map(Path::to_path_buf).unwrap_or_else(std::env::temp_dir).join("worktrees").join(job);
        let branch = git::branch_for(title, job);
        let base = git.add_worktree(&root, &dest, &branch)?;
        let c = Copy { root, dest: dest.clone(), branch: branch.clone(), base, brought_in: false };
        if let Ok(v) = serde_json::to_string(&c) {
            let _ = self.store.set_meta(&copy_key(job), &v);
        }
        Ok((dest.to_string_lossy().to_string(), branch))
    }

    /// A deleted chat's checkpoints, browser switch and copy go with it.
    pub(super) fn forget_repo_state(&mut self, thread: &str) {
        if let (Some(c), Some(git)) = (self.copy_of(thread), self.git.clone()) {
            std::thread::spawn(move || {
                let _ = git.remove_worktree(&c.root, &c.dest, &c.branch);
            });
        }
        let _ = self.store.delete_meta_with_prefix(&format!("ckpt/{thread}/"));
        let _ = self.store.delete_meta(&copy_key(thread));
        let _ = self.store.delete_meta(&browser_key(thread));
    }

    /// What thread.get adds: the browser switch and a job's copy.
    pub(super) fn repo_extras(&self, thread: &str) -> Value {
        json!({
            "browser": self.browser_on(thread),
            "copy": self.copy_of(thread).map(|c| json!({ "branch": c.branch, "into": c.root.to_string_lossy(), "broughtIn": c.brought_in })),
        })
    }
}


/// Whether a message asks for something only a browser can do: a link or a
/// site's address, or words like "website", "log in to", "fill in the form",
/// "captcha". Plain coding talk ("the login form component") isn't enough on
/// its own.
pub fn needs_browser(text: &str) -> bool {
    let t = text.to_lowercase();
    if t.contains("http://") || t.contains("https://") || t.contains("www.") {
        return true;
    }
    // A bare address: word.tld, not a file name like page.tsx.
    const TLDS: &[&str] = &["com", "ca", "org", "net", "io", "co", "app", "dev", "ai", "us", "uk", "shop", "store"];
    let bare = t.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | '"' | '\'' | '<' | '>')).any(|word| {
        let word = word.trim_end_matches(['.', '!', '?', ':', ';']);
        let mut parts = word.rsplitn(2, '.');
        match (parts.next(), parts.next()) {
            (Some(tld), Some(name)) => TLDS.contains(&tld.split('/').next().unwrap_or("")) && name.len() >= 2 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.'),
            _ => false,
        }
    });
    if bare {
        return true;
    }
    const PHRASES: &[&str] = &[
        "website", "web site", "web page", "webpage", "in chrome", "in the browser", "in a browser", "use the browser", "open the browser", "browse to", "go to the site",
        "captcha", "i'm not a robot", "im not a robot", "i am human", "live chat", "support chat", "chat with support", "fill in the form", "fill out the form", "fill out their form",
        "online form", "web form", "sign in to my", "log in to my", "login to my", "log into my", "my account on", "book online", "order online", "checkout page", "on their site", "their website",
    ];
    PHRASES.iter().any(|p| t.contains(p))
}

#[cfg(test)]
mod browser_tests {
    use super::needs_browser;

    #[test]
    fn a_site_or_a_browser_job_turns_chrome_on() {
        for yes in [
            "This is a test of the takeover link. Open https://www.google.com/recaptcha/api2/demo in Chrome.",
            "check bestbuy.ca for the RTX price",
            "Can you go on corsair.com and start a warranty claim?",
            "fill out the form on their website for a refund",
            "Solve the captcha for me",
            "Join the live chat with Air Canada",
            "log in to my Rogers account and download the bill",
        ] {
            assert!(needs_browser(yes), "{yes}");
        }
        for no in [
            "Fix the failing test in src/app/page.tsx",
            "Rename LoginForm to SignInForm",
            "What does the build script do?",
            "Write a caption for my beach video. Make it funny.",
            "update package.json and run npm i",
        ] {
            assert!(!needs_browser(no), "{no}");
        }
    }
}
