//! Tries FeedHQ's own Chrome profile and the painted-over pictures on a real
//! Mac (scripts/browser-check.sh, on the build Macs). Not part of the app.
//!
//! `browser_check <folder> <url> <host>`: makes the profile, opens the page
//! in it, takes the picture and writes it to the folder, before and after.

use std::{path::Path, time::Duration};

use billable_agents::{computer, own_chrome, picture, takeover};

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().collect();
    let [_, out, url, host] = a.as_slice() else {
        return Err("browser_check <folder> <url> <host>".into());
    };
    let access = computer::access();
    println!("screen recording {}, accessibility {}", access.screen, access.control);
    println!("profile before: {}", own_chrome::state().word());
    println!("profile after set up: {}", own_chrome::set_up()?.word());
    // A build Mac's first Chrome start is slow.
    for waited in 0..60 {
        if computer::chrome_window().is_some() {
            println!("a window after about {} s", waited * 2);
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    own_chrome::open(Some(url));
    std::thread::sleep(Duration::from_secs(8));
    println!("in front: {:?}, page: {:?}, window: {:?}", computer::front_app(), computer::chrome_url(), computer::chrome_window());
    std::fs::write(Path::new(out).join("screen.jpg"), computer::capture_region(computer::main_display(), 1600, 80)?).map_err(|e| e.to_string())?;
    if !access.control || !access.screen {
        println!("SKIPPED: this Mac doesn't allow Accessibility and Screen Recording");
        return Ok(());
    }
    let started = std::time::Instant::now();
    let boxes = picture::password_boxes(Duration::from_secs(6))?;
    println!("{} password box(es) in {:?}: {boxes:?}", boxes.len(), started.elapsed());
    let r = computer::chrome_window().ok_or("no window")?;
    std::fs::write(Path::new(out).join("plain-page.jpg"), computer::capture_region(r, takeover::LONG_SIDE, 85)?).map_err(|e| e.to_string())?;
    std::fs::write(Path::new(out).join("painted.jpg"), picture::take(host)?).map_err(|e| e.to_string())?;
    if boxes.len() != 2 {
        return Err(format!("expected the page's 2 password boxes, found {}", boxes.len()));
    }
    Ok(())
}
