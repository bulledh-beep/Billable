//! Git for reviewing what agents change: a checkpoint of the folder before
//! each turn (a tree object only: no commit, ref or change to the person's
//! index or files), diffs between checkpoints and the folder as it is now,
//! undo by file or by hunk, commit, and separate copies (worktrees) for jobs.
//!
//! Every call is blocking and short; the engine runs the slow ones on a
//! thread of their own.

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::process;
use crate::util::random_bytes;

/// Git's empty tree, the base of a folder with no commits yet.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// A file's diff beyond this many lines is summed up, not shown.
pub const MAX_FILE_LINES: usize = 3000;
/// The whole diff is cut off after this many bytes of patch.
pub const MAX_PATCH_BYTES: usize = 4_000_000;
const QUICK: Duration = Duration::from_secs(15);
const SLOW: Duration = Duration::from_secs(90);

#[derive(Clone, Debug)]
pub struct Git {
    bin: PathBuf,
}

/// One line of a hunk.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Line {
    /// " " context, "+" added, "-" removed.
    pub kind: char,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Hunk {
    pub header: String,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<Line>,
    /// The hunk exactly as git wrote it (for undoing it).
    #[serde(skip)]
    pub raw: String,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileDiff {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// "added", "deleted", "modified" or "renamed".
    pub status: &'static str,
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
    /// Too long to show: the counts stand, the hunks are left out.
    pub too_big: bool,
    pub hunks: Vec<Hunk>,
}

impl Git {
    /// Git on this Mac, if there is a real one. Apple's /usr/bin/git is a
    /// stub that asks to install the developer tools when they're missing,
    /// so it only counts when they're there.
    pub fn find() -> Option<Git> {
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        dirs.extend(process::candidate_dirs());
        let tools = ["/Library/Developer/CommandLineTools/usr/bin/git", "/Applications/Xcode.app/Contents/Developer/usr/bin/git"];
        let stub_ok = !cfg!(target_os = "macos") || tools.iter().any(|t| Path::new(t).exists());
        // git.exe on Windows (Git for Windows puts its cmd folder on PATH).
        let name = if cfg!(windows) { "git.exe" } else { "git" };
        dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file() && (stub_ok || p != Path::new("/usr/bin/git"))).map(|bin| Git { bin })
    }

    pub fn at(bin: PathBuf) -> Git {
        Git { bin }
    }

    fn command(&self, dir: &Path) -> Command {
        let mut cmd = process::command(&self.bin);
        cmd.current_dir(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_PAGER", "cat")
            .env("LC_ALL", "C")
            .env("PATH", process::child_path(Some(&self.bin)))
            .args(["-c", "core.quotepath=off", "-c", "color.ui=false", "-c", "core.autocrlf=false"]);
        cmd
    }

    /// Run git, giving it `input`; its stdout, or what it said went wrong.
    fn run_with(&self, dir: &Path, args: &[&str], env: &[(&str, OsString)], input: Option<&[u8]>, timeout: Duration) -> Result<Vec<u8>, String> {
        let mut cmd = self.command(dir);
        cmd.args(args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("git didn't start ({e})"))?;
        if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
            let data = data.to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&data);
            });
        }
        let out = child.stdout.take().map(read_all);
        let err = child.stderr.take().map(read_all);
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) if started.elapsed() < timeout => std::thread::sleep(Duration::from_millis(5)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("git took too long.".into());
                }
            }
        };
        let stdout = out.and_then(|h| h.join().ok()).unwrap_or_default();
        let stderr = err.and_then(|h| h.join().ok()).unwrap_or_default();
        if status.success() {
            Ok(stdout)
        } else {
            let said = String::from_utf8_lossy(&stderr);
            let line = said.lines().map(str::trim).filter(|l| !l.is_empty()).map(|l| l.trim_start_matches("fatal: ").trim_start_matches("error: ")).collect::<Vec<_>>().join(" ");
            Err(if line.is_empty() { "git didn't manage it.".into() } else { line })
        }
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Result<String, String> {
        self.run_with(dir, args, &[], None, QUICK).map(|b| String::from_utf8_lossy(&b).trim_end().to_string())
    }

    /// The top of the repository holding `dir`, if it's in one.
    pub fn root(&self, dir: &Path) -> Option<PathBuf> {
        self.run(dir, &["rev-parse", "--show-toplevel"]).ok().filter(|s| !s.is_empty()).map(PathBuf::from)
    }

    /// HEAD's commit, if there is one.
    pub fn head(&self, root: &Path) -> Option<String> {
        self.run(root, &["rev-parse", "--verify", "-q", "HEAD"]).ok().filter(|s| !s.is_empty())
    }

    /// The current branch's name (None when detached or unborn).
    pub fn branch(&self, root: &Path) -> Option<String> {
        self.run(root, &["symbolic-ref", "-q", "--short", "HEAD"]).ok().filter(|s| !s.is_empty())
    }

    /// The tree of what HEAD holds, or the empty tree.
    pub fn head_tree(&self, root: &Path) -> String {
        self.run(root, &["rev-parse", "--verify", "-q", "HEAD^{tree}"]).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| EMPTY_TREE.into())
    }

    /// The folder as it is now, as a tree: tracked and untracked files,
    /// leaving out what .gitignore leaves out. Uses an index of its own, so
    /// the person's staged changes are untouched.
    pub fn snapshot(&self, root: &Path) -> Result<String, String> {
        let real = self.run(root, &["rev-parse", "--git-path", "index"])?;
        let real = if Path::new(&real).is_absolute() { PathBuf::from(real) } else { root.join(real) };
        let temp = std::env::temp_dir().join(format!("feedhq-index-{}", hex(&random_bytes(6))));
        if real.is_file() {
            std::fs::copy(&real, &temp).map_err(|e| format!("Couldn't copy git's index ({e})."))?;
            // Keep the index's own time: git trusts a file whose stat looks
            // unchanged only when it's older than the index, so a fresh time
            // on the copy hid same-size edits made just before it.
            if let Ok(at) = std::fs::metadata(&real).and_then(|m| m.modified()) {
                let _ = std::fs::File::options().write(true).open(&temp).and_then(|f| f.set_modified(at));
            }
        }
        let env = [("GIT_INDEX_FILE", temp.clone().into_os_string())];
        let result = self.run_with(root, &["add", "-A", "--", "."], &env, None, SLOW).and_then(|_| self.run_with(root, &["write-tree"], &env, None, QUICK));
        let _ = std::fs::remove_file(&temp);
        result.map(|b| String::from_utf8_lossy(&b).trim().to_string())
    }

    /// What changed from tree (or commit) `from` to `to`, file by file.
    pub fn diff(&self, root: &Path, from: &str, to: &str, paths: &[String]) -> Result<Vec<FileDiff>, String> {
        let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "-M", "-U3", from, to];
        if !paths.is_empty() {
            args.push("--");
            args.extend(paths.iter().map(String::as_str));
        }
        let out = self.run_with(root, &args, &[], None, SLOW)?;
        let text = String::from_utf8_lossy(&out[..out.len().min(MAX_PATCH_BYTES)]).into_owned();
        Ok(parse_diff(&text))
    }

    /// Whether `path` is in tree-ish `at`.
    fn has(&self, root: &Path, at: &str, path: &str) -> bool {
        self.run(root, &["cat-file", "-e", &format!("{at}:{path}")]).is_ok()
    }

    /// Put files back as they were in `at` (removing ones it didn't have).
    /// The person's index is left alone.
    pub fn restore(&self, root: &Path, at: &str, paths: &[String]) -> Result<(), String> {
        for path in paths {
            let dest = safe_join(root, path)?;
            if self.has(root, at, path) {
                let bytes = self.run_with(root, &["cat-file", "blob", &format!("{at}:{path}")], &[], None, QUICK)?;
                if let Some(dir) = dest.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| format!("Couldn't make {} ({e}).", dir.display()))?;
                }
                std::fs::write(&dest, bytes).map_err(|e| format!("Couldn't write {path} ({e})."))?;
            } else if dest.exists() {
                std::fs::remove_file(&dest).map_err(|e| format!("Couldn't remove {path} ({e})."))?;
                prune_empty_dirs(root, &dest);
            }
        }
        Ok(())
    }

    /// Take one hunk back out of the folder.
    pub fn undo_hunk(&self, root: &Path, file: &FileDiff, hunk: &Hunk) -> Result<(), String> {
        let old = file.old_path.as_deref().unwrap_or(&file.path);
        let patch = format!("diff --git a/{old} b/{new}\n--- a/{old}\n+++ b/{new}\n{raw}", new = file.path, raw = hunk.raw);
        self.run_with(root, &["apply", "-R", "--whitespace=nowarn", "--recount", "-"], &[], Some(patch.as_bytes()), QUICK)
            .map(|_| ())
            .map_err(|e| format!("That part changed again since, so it can't be undone on its own ({e})."))
    }

    /// Commit `paths` (all changes when empty) with `message`.
    pub fn commit(&self, root: &Path, message: &str, paths: &[String]) -> Result<String, String> {
        let mut add = vec!["add", "-A", "--"];
        if paths.is_empty() {
            add.push(".");
        } else {
            add.extend(paths.iter().map(String::as_str));
        }
        self.run_with(root, &add, &[], None, SLOW)?;
        let mut commit = vec!["commit", "-m", message];
        if !paths.is_empty() {
            commit.push("--");
            commit.extend(paths.iter().map(String::as_str));
        }
        self.run_with(root, &commit, &[], None, SLOW).map_err(|e| if e.contains("user.email") || e.contains("identity") { "Git doesn't know your name and email yet. Set them in Terminal with git config --global user.name and user.email, then commit again.".into() } else { e })?;
        self.head(root).ok_or_else(|| "The commit didn't land.".into())
    }

    /// Start tracking changes in a folder that isn't a repository yet: a
    /// new repository with everything in it as the first commit.
    pub fn init(&self, dir: &Path) -> Result<(), String> {
        self.run(dir, &["init", "-q"])?;
        self.run_with(dir, &["add", "-A", "--", "."], &[], None, SLOW)?;
        let env = [
            ("GIT_AUTHOR_NAME", OsString::from("FeedHQ")),
            ("GIT_AUTHOR_EMAIL", OsString::from("agents@feedhq.app")),
            ("GIT_COMMITTER_NAME", OsString::from("FeedHQ")),
            ("GIT_COMMITTER_EMAIL", OsString::from("agents@feedhq.app")),
        ];
        self.run_with(dir, &["commit", "-q", "--allow-empty", "-m", "Start tracking changes"], &env, None, SLOW).map(|_| ())
    }

    /// A separate copy of the repository on a new branch, for a job.
    pub fn add_worktree(&self, root: &Path, dest: &Path, branch: &str) -> Result<String, String> {
        let head = self.head(root).ok_or("Commit something first: a separate copy starts from the last commit.")?;
        if let Some(dir) = dest.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("Couldn't make {} ({e}).", dir.display()))?;
        }
        let dest_s = dest.to_string_lossy().to_string();
        self.run_with(root, &["worktree", "add", "-q", "-b", branch, &dest_s, &head], &[], None, SLOW)?;
        Ok(head)
    }

    /// Bring a copy's changes (since `base`) into `into` as uncommitted
    /// edits. Returns the files it touched.
    pub fn bring_in(&self, copy: &Path, base: &str, into: &Path) -> Result<Vec<String>, String> {
        let now = self.snapshot(copy)?;
        let patch = self.run_with(copy, &["diff", "--binary", "--no-ext-diff", "-M", base, &now], &[], None, SLOW)?;
        if patch.is_empty() {
            return Ok(Vec::new());
        }
        let files: Vec<String> = parse_diff(&String::from_utf8_lossy(&patch)).into_iter().map(|f| f.path).collect();
        if self.run_with(into, &["apply", "--whitespace=nowarn", "-"], &[], Some(&patch), SLOW).is_err() {
            self.run_with(into, &["apply", "--3way", "--whitespace=nowarn", "-"], &[], Some(&patch), SLOW)
                .map_err(|e| format!("Those changes clash with edits made here since ({e}). Open the copy and sort it out there, or ask the coordinator to."))?;
        }
        Ok(files)
    }

    /// Remove a job's copy and its branch.
    pub fn remove_worktree(&self, root: &Path, dest: &Path, branch: &str) -> Result<(), String> {
        let dest_s = dest.to_string_lossy().to_string();
        let removed = self.run_with(root, &["worktree", "remove", "--force", &dest_s], &[], None, SLOW);
        if removed.is_err() && dest.exists() {
            let _ = std::fs::remove_dir_all(dest);
            let _ = self.run(root, &["worktree", "prune"]);
        }
        let _ = self.run(root, &["branch", "-D", branch]);
        Ok(())
    }
}

fn read_all(mut r: impl std::io::Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = r.read_to_end(&mut buf);
        buf
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `root/path`, refusing anything that climbs out of `root`.
pub fn safe_join(root: &Path, path: &str) -> Result<PathBuf, String> {
    let p = Path::new(path);
    // Also anything rooted ("/etc/passwd" or "C:..." on Windows, where those
    // aren't "absolute" but still replace the folder when joined).
    if p.is_absolute() || p.has_root() || p.components().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::Prefix(_))) {
        return Err(format!("{path} isn't inside this folder."));
    }
    Ok(root.join(p))
}

fn prune_empty_dirs(root: &Path, file: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir.filter(|d| *d != root && d.starts_with(root)) {
        if std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// A branch name for a job's copy: `feedhq/<words>-<short id>`.
pub fn branch_for(title: &str, id: &str) -> String {
    let words: String = title.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let words: Vec<&str> = words.split('-').filter(|w| !w.is_empty()).take(5).collect();
    let short: String = id.chars().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect();
    if words.is_empty() {
        format!("feedhq/job-{short}")
    } else {
        format!("feedhq/{}-{short}", words.join("-"))
    }
}

/// `@@ -a,b +c,d @@ rest` → (a, b, c, d).
fn hunk_range(line: &str) -> Option<(u32, u32, u32, u32)> {
    let body = line.strip_prefix("@@ ")?;
    let end = body.find(" @@")?;
    let mut parts = body[..end].split(' ');
    let one = |s: &str, sign: char| -> Option<(u32, u32)> {
        let s = s.strip_prefix(sign)?;
        let (a, b) = s.split_once(',').unwrap_or((s, "1"));
        Some((a.parse().ok()?, b.parse().ok()?))
    };
    let (a, b) = one(parts.next()?, '-')?;
    let (c, d) = one(parts.next()?, '+')?;
    Some((a, b, c, d))
}

fn strip_side(p: &str, side: &str) -> Option<String> {
    let p = p.trim_end_matches('\t');
    if p == "/dev/null" {
        return None;
    }
    let p = p.strip_prefix('"').and_then(|q| q.strip_suffix('"')).unwrap_or(p);
    Some(p.strip_prefix(side).unwrap_or(p).to_string())
}

/// Parse `git diff` output into files and hunks.
pub fn parse_diff(text: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut lines_in_file = 0usize;
    let mut in_hunk = false;
    for line in text.split_inclusive('\n') {
        let bare = line.trim_end_matches('\n');
        if let Some(rest) = bare.strip_prefix("diff --git ") {
            // "a/x b/y": the b side is the new path (exact for ordinary names).
            let path = rest.rfind(" b/").map(|at| rest[at + 3..].to_string()).unwrap_or_else(|| rest.to_string());
            files.push(FileDiff { path, old_path: None, status: "modified", added: 0, removed: 0, binary: false, too_big: false, hunks: Vec::new() });
            lines_in_file = 0;
            in_hunk = false;
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if !in_hunk || !matches!(bare.chars().next(), None | Some(' ' | '+' | '-' | '\\')) {
            if bare.starts_with("new file mode") {
                file.status = "added";
                continue;
            }
            if bare.starts_with("deleted file mode") {
                file.status = "deleted";
                continue;
            }
            if let Some(from) = bare.strip_prefix("rename from ") {
                file.old_path = Some(from.to_string());
                file.status = "renamed";
                continue;
            }
            if let Some(to) = bare.strip_prefix("rename to ") {
                file.path = to.to_string();
                continue;
            }
            if bare.starts_with("Binary files ") || bare == "GIT binary patch" {
                file.binary = true;
                continue;
            }
            if let Some(p) = bare.strip_prefix("--- ") {
                if let (Some(old), true) = (strip_side(p, "a/"), file.status == "renamed") {
                    file.old_path = Some(old);
                }
                continue;
            }
            if let Some(p) = bare.strip_prefix("+++ ") {
                if let Some(new) = strip_side(p, "b/") {
                    file.path = new;
                }
                continue;
            }
            if let Some((a, b, c, d)) = hunk_range(bare) {
                in_hunk = true;
                file.hunks.push(Hunk { header: bare.to_string(), old_start: a, old_lines: b, new_start: c, new_lines: d, lines: Vec::new(), raw: line.to_string() });
                continue;
            }
            in_hunk = false;
            continue;
        }
        let Some(hunk) = file.hunks.last_mut() else {
            continue;
        };
        hunk.raw.push_str(line);
        if !line.ends_with('\n') {
            hunk.raw.push('\n');
        }
        let kind = bare.chars().next().unwrap_or(' ');
        if kind == '\\' {
            continue;
        }
        match kind {
            '+' => file.added += 1,
            '-' => file.removed += 1,
            _ => {}
        }
        lines_in_file += 1;
        if lines_in_file <= MAX_FILE_LINES {
            hunk.lines.push(Line { kind, text: bare.get(1..).unwrap_or("").to_string() });
        } else {
            file.too_big = true;
        }
    }
    for f in &mut files {
        if f.too_big {
            f.hunks.clear();
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git() -> Option<Git> {
        Git::find()
    }

    fn repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("feedhq-git-{name}-{}", hex(&random_bytes(4))));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_a_diff() {
        let text = "diff --git a/src/a.rs b/src/a.rs\nindex 1..2 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,3 +1,3 @@ fn main\n line one\n-old\n+new\n line three\n@@ -10 +10,2 @@\n ten\n+eleven\n\\ No newline at end of file\ndiff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hi\ndiff --git a/old name.txt b/new name.txt\nsimilarity index 100%\nrename from old name.txt\nrename to new name.txt\ndiff --git a/logo.png b/logo.png\nBinary files a/logo.png and b/logo.png differ\n";
        let files = parse_diff(text);
        assert_eq!(files.len(), 4);
        assert_eq!((files[0].path.as_str(), files[0].status, files[0].added, files[0].removed), ("src/a.rs", "modified", 2, 1));
        assert_eq!(files[0].hunks.len(), 2);
        assert_eq!((files[0].hunks[1].old_start, files[0].hunks[1].old_lines, files[0].hunks[1].new_lines), (10, 1, 2));
        assert_eq!(files[0].hunks[0].lines[1], Line { kind: '-', text: "old".into() });
        assert!(files[0].hunks[1].raw.ends_with("\\ No newline at end of file\n"));
        assert_eq!((files[1].path.as_str(), files[1].status, files[1].added), ("new.txt", "added", 1));
        assert_eq!((files[2].path.as_str(), files[2].old_path.as_deref(), files[2].status), ("new name.txt", Some("old name.txt"), "renamed"));
        assert!(files[3].binary);
    }

    #[test]
    fn branch_names() {
        assert_eq!(branch_for("Fix the login test!", "th_abc123456"), "feedhq/fix-the-login-test-123456");
        assert_eq!(branch_for("✨", "th_x1"), "feedhq/job-th_x1");
    }

    #[test]
    fn refuses_paths_outside() {
        assert!(safe_join(Path::new("/r"), "../etc/passwd").is_err());
        assert!(safe_join(Path::new("/r"), "/etc/passwd").is_err());
        assert_eq!(safe_join(Path::new("/r"), "a/b").unwrap(), PathBuf::from("/r/a/b"));
    }

    #[test]
    fn checkpoints_diffs_undo_and_commit() {
        let Some(g) = git() else {
            return;
        };
        let dir = repo("flow");
        std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n").unwrap();
        std::fs::write(dir.join(".gitignore"), "secret.txt\n").unwrap();
        g.init(&dir).unwrap();
        let root = g.root(&dir).unwrap();
        // The person's staged change survives a snapshot
        std::fs::write(dir.join("staged.txt"), "mine\n").unwrap();
        g.run(&root, &["add", "staged.txt"]).unwrap();
        let before = g.snapshot(&root).unwrap();
        assert_eq!(g.run(&root, &["diff", "--cached", "--name-only"]).unwrap(), "staged.txt");
        // An agent edits two places, adds a file, writes an ignored one
        std::fs::write(dir.join("a.txt"), "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nTEN\n").unwrap();
        std::fs::write(dir.join("b.txt"), "new\n").unwrap();
        std::fs::write(dir.join("secret.txt"), "x\n").unwrap();
        let after = g.snapshot(&root).unwrap();
        let files = g.diff(&root, &before, &after, &[]).unwrap();
        let names: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, vec!["a.txt", "b.txt"]);
        assert_eq!(files[0].hunks.len(), 2);
        // Undo just the second hunk
        g.undo_hunk(&root, &files[0], &files[0].hunks[1]).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n");
        // Undo the new file: it goes
        g.restore(&root, &before, &["b.txt".into()]).unwrap();
        assert!(!dir.join("b.txt").exists());
        // Changes against HEAD, then commit them
        let head = g.head_tree(&root);
        let now = g.snapshot(&root).unwrap();
        let open: Vec<String> = g.diff(&root, &head, &now, &[]).unwrap().into_iter().map(|f| f.path).collect();
        assert_eq!(open, vec!["a.txt", "staged.txt"]);
        let env = [("GIT_AUTHOR_NAME", OsString::from("T")), ("GIT_AUTHOR_EMAIL", OsString::from("t@e")), ("GIT_COMMITTER_NAME", OsString::from("T")), ("GIT_COMMITTER_EMAIL", OsString::from("t@e"))];
        g.run_with(&root, &["add", "-A"], &env, None, QUICK).unwrap();
        g.run_with(&root, &["commit", "-qm", "x"], &env, None, QUICK).unwrap();
        assert!(g.diff(&root, &g.head_tree(&root), &g.snapshot(&root).unwrap(), &[]).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copies_for_jobs() {
        let Some(g) = git() else {
            return;
        };
        let dir = repo("copy");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        g.init(&dir).unwrap();
        let root = g.root(&dir).unwrap();
        let copy = std::env::temp_dir().join(format!("feedhq-copy-{}", hex(&random_bytes(4))));
        let base = g.add_worktree(&root, &copy, "feedhq/test-1").unwrap();
        std::fs::write(copy.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(copy.join("c.txt"), "made in the copy\n").unwrap();
        let touched = g.bring_in(&copy, &base, &root).unwrap();
        assert_eq!(touched, vec!["a.txt", "c.txt"]);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\ntwo\n");
        assert!(dir.join("c.txt").exists());
        g.remove_worktree(&root, &copy, "feedhq/test-1").unwrap();
        assert!(!copy.exists());
        assert!(g.run(&root, &["rev-parse", "--verify", "-q", "feedhq/test-1"]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
