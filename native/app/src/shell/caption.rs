//! The top of the window on Windows. Windows' own title bar is left out and
//! Billable's bar takes its place, so there is one row at the top as on the
//! Mac: the app switch starts at the left edge (there are no traffic lights
//! to clear), the bar itself drags the window, and the minimise, maximise
//! and close buttons sit at its right end, drawn in Billable's own style.
//!
//! Windows still does the work: GPUI reports these areas as the real caption
//! and buttons, so snap layouts, double-click to maximise and the
//! right-click system menu behave as in any other window.
//!
//! On the Mac everything here leaves the bars as they were.

use gpui::{
    deferred, div, px, svg, AnyElement, App, Div, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels,
    Stateful, StatefulInteractiveElement, Styled, Window, WindowControlArea,
};

use super::timer_control::TimerControl;
use crate::{
    style::r,
    theme::{hex, theme},
};

/// Whether Billable draws the window's buttons itself.
pub const OURS: bool = cfg!(windows);
/// Where a bar's contents start: past the Mac's traffic lights, or in line
/// with the sidebar's rows.
pub const LEAD: f32 = if OURS { 10.0 } else { 78.0 };
/// The FeedHQ bar and the top of the sidebar.
pub const SUITE_BAR: f32 = 48.0;
/// The toolbar over Billable's pages.
pub const TOOLBAR: f32 = 58.0;
/// Room a modal leaves above and below, so it stays clear of the bar.
pub const MODAL_MARGIN: f32 = if OURS { 120.0 } else { 48.0 };

const BUTTON: f32 = 42.0;
const END: f32 = 4.0;

/// The buttons aren't there in full screen (F11 leaves it).
fn shown(window: &Window) -> bool {
    OURS && !window.is_fullscreen()
}

/// A bar's right padding: `usual`, plus room for the buttons.
pub fn trail(usual: Pixels, window: &Window) -> Pixels {
    if shown(window) {
        px(3.0 * BUTTON + END) + r(2.)
    } else {
        usual
    }
}

/// How much of a running timer fits beside the buttons in a narrow window:
/// (the project's name, the money so far). Always both on the Mac.
pub fn timer_room(window: &Window) -> (bool, bool) {
    let width = window.viewport_size().width;
    let room = |min: f32| !shown(window) || width >= px(min);
    (room(1080.), room(1200.))
}

/// Where a panel along the window's right edge starts: under the bar when
/// the buttons are there, so its own close button isn't beneath them.
pub fn panel_top(window: &Window) -> Pixels {
    if shown(window) {
        px(TOOLBAR)
    } else {
        px(0.)
    }
}

/// Make a bar move the window.
pub fn drags(bar: Stateful<Div>) -> Stateful<Div> {
    if OURS {
        bar.window_control_area(WindowControlArea::Drag)
    } else {
        bar.on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
    }
}

/// Controls inside a bar that `drags`: Windows would otherwise take a click
/// on them as a grab of the title bar.
pub fn controls(group: Div) -> Div {
    if OURS {
        group.occlude()
    } else {
        group
    }
}

/// The timer at the end of a bar that `drags`.
pub fn timer(timer: Entity<TimerControl>) -> AnyElement {
    if OURS {
        controls(div()).flex_none().child(timer).into_any_element()
    } else {
        timer.into_any_element()
    }
}

/// A minimise, maximise, restore or close glyph (`None` for any other name),
/// on a 10px grid so the lines stay sharp.
pub fn glyph(name: &str) -> Option<&'static str> {
    Some(match name {
        "minimise" => r#"<path d="M.5 5.5h9"/>"#,
        "maximise" => r#"<rect x=".5" y=".5" width="9" height="9" rx="2"/>"#,
        "restore" => r#"<rect x=".5" y="2.5" width="7" height="7" rx="1.75"/><path d="M3 .5h4.25A2.25 2.25 0 0 1 9.5 2.75V7"/>"#,
        "close" => r#"<path d="M.5.5l9 9M9.5.5l-9 9"/>"#,
        _ => return None,
    })
}

/// The window's buttons, over everything else (they work with a modal open),
/// for a bar `height` tall.
pub fn buttons(height: f32, window: &Window, cx: &App) -> Option<AnyElement> {
    if !shown(window) {
        return None;
    }
    let t = theme(cx);
    let rest = if window.is_window_active() { t.fg2 } else { t.fg4 };
    let button = |id: &'static str, icon: &'static str, area: WindowControlArea| {
        let closes = area == WindowControlArea::Close;
        let (fill, line) = if closes { (hex(0xe5484d), hex(0xffffff)) } else { (t.fg.opacity(0.08), t.fg) };
        // The whole column up to the window's edge is the target; the
        // rounded chip inside it is what lights up.
        div()
            .id(id)
            .group(id)
            .occlude()
            .window_control_area(area)
            .w(px(BUTTON + if closes { END } else { 0.0 }))
            .pr(px(if closes { END } else { 0.0 }))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(36.))
                    .h(px(30.))
                    .rounded(px(10.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .group_hover(id, move |s| s.bg(fill))
                    .child(svg().path(format!("billable/window/{icon}.svg")).size(px(10.)).text_color(rest).group_hover(id, move |s| s.text_color(line))),
            )
    };
    let maximised = window.is_maximized();
    let row = div()
        .absolute()
        .top_0()
        .right_0()
        // The bar's bottom line isn't part of the row its contents centre in.
        .h(px(height - 1.0))
        .flex()
        .child(button("window-minimise", "minimise", WindowControlArea::Min))
        .child(button("window-maximise", if maximised { "restore" } else { "maximise" }, WindowControlArea::Max))
        .child(button("window-close", "close", WindowControlArea::Close));
    Some(deferred(row).with_priority(200).into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_button_has_its_glyph() {
        for name in ["minimise", "maximise", "restore", "close"] {
            assert!(glyph(name).is_some(), "{name}");
        }
        assert!(glyph("other").is_none());
    }

    #[test]
    fn the_mac_keeps_its_traffic_lights() {
        assert_eq!(OURS, cfg!(windows));
        if cfg!(target_os = "macos") {
            assert_eq!((LEAD, MODAL_MARGIN), (78.0, 48.0));
        }
    }
}
