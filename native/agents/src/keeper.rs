//! Mac keeper: while an agent works, the Mac doesn't go to sleep on its
//! own (the display still can). `caffeinate -i` runs only while a turn
//! does, and exits with Billable (`-w`). Elsewhere it does nothing.

use std::process::Child;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

#[derive(Default)]
pub struct Keeper {
    child: Option<Child>,
}

impl Keeper {
    /// Awake while `busy`; cheap to call every tick.
    pub fn set(&mut self, busy: bool) {
        if busy == self.child.is_some() {
            if let Some(child) = self.child.as_mut() {
                // Something ended it (killed by hand): start again next tick.
                if matches!(child.try_wait(), Ok(Some(_))) {
                    self.child = None;
                }
            }
            return;
        }
        if busy {
            self.child = start();
        } else if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn awake(&self) -> bool {
        self.child.is_some()
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.set(false);
    }
}

#[cfg(target_os = "macos")]
fn start() -> Option<Child> {
    Command::new("/usr/bin/caffeinate")
        .args(["-i", "-w", &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

#[cfg(not(target_os = "macos"))]
fn start() -> Option<Child> {
    None
}
