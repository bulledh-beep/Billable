//! Windows glue.
//!
//! On the Mac a `billable://` link is handed to the running app by macOS.
//! On Windows the link starts a second copy of billable.exe with the link
//! as its argument, so that copy passes it to the running one over a
//! loopback socket and quits. The running copy writes its port and a random
//! key to the data folder; a sender must give the key first, so a web page
//! poking at localhost can't send links.

use std::{
    io::{BufRead as _, BufReader, Write as _},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    os::windows::process::CommandExt as _,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use gpui::App;

const NO_WINDOW: u32 = 0x0800_0000;
/// Sent instead of a link: just bring the window forward.
const SHOW: &str = "show";

fn instance_file() -> PathBuf {
    billable_core::profiles::user_data_dir().join("instance.txt")
}

/// The links this copy was started with.
fn links_from_args() -> Vec<String> {
    std::env::args().skip(1).filter(|a| a.starts_with("billable:")).collect()
}

/// Hand this copy's links (or a "show") to the copy already running.
/// True when one took them, and this copy should quit.
pub fn forward_to_running() -> bool {
    let links = links_from_args();
    if let Some((port, key)) = std::fs::read_to_string(instance_file()).ok().and_then(|s| {
        let (port, key) = s.trim().split_once(' ')?;
        Some((port.parse::<u16>().ok()?, key.to_string()))
    }) {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(400)) {
            let mut msg = format!("{key}\n");
            if links.is_empty() {
                msg.push_str(SHOW);
                msg.push('\n');
            }
            for l in &links {
                msg.push_str(l.trim());
                msg.push('\n');
            }
            if stream.write_all(msg.as_bytes()).is_ok() {
                return true;
            }
        }
    }
    // No copy running: this one opens, and handles its own links.
    for l in links {
        super::queue_link(l);
    }
    false
}

/// Take links from later copies, for as long as the app runs.
pub fn listen_for_links(cx: &mut App) {
    let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) else { return };
    let Ok(port) = listener.local_addr().map(|a| a.port()) else { return };
    let key: String = {
        let mut b = [0u8; 24];
        let _ = getrandom::fill(&mut b);
        b.iter().map(|x| format!("{x:02x}")).collect()
    };
    let file = instance_file();
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::write(&file, format!("{port} {key}")).is_err() {
        return;
    }
    let inbox: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = inbox.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut lines = BufReader::new(stream).lines().map_while(Result::ok);
            if lines.next().as_deref() != Some(key.as_str()) {
                continue;
            }
            let got: Vec<String> = lines.take(16).filter(|l| l == SHOW || (l.starts_with("billable:") && l.len() <= 8192)).collect();
            if let Ok(mut q) = sink.lock() {
                q.extend(got);
            }
        }
    });
    cx.spawn(async move |cx| loop {
        cx.background_executor().timer(Duration::from_millis(150)).await;
        let got: Vec<String> = inbox.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
        if got.is_empty() {
            continue;
        }
        cx.update(|cx| {
            for l in got {
                if l == SHOW {
                    super::show_main_window(cx);
                } else {
                    super::queue_link(l);
                }
            }
        });
    })
    .detach();
}

/// Open an address in the default browser (or a file in its app) without
/// going through cmd.exe, which would split it at `&`.
pub fn shell_open(target: &str) {
    let _ = std::process::Command::new("rundll32.exe").arg("url.dll,FileProtocolHandler").arg(target).creation_flags(NO_WINDOW).spawn();
}
