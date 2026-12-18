# gpui-pre-windows 0.3.11, patched for Billable

Copied from crates.io (Apache-2.0, see LICENSE-APACHE) with one change in
`src/directx_renderer.rs`, marked `BILLABLE PATCH`:

GPUI draws a window through DirectComposition, and it made its composition
target "topmost", which puts everything GPUI draws above the window's child
windows. FeedHQ's view on the Content tab is a WebView2 child window, so it
was hidden behind Billable's own (blank) drawing. The target is now made
with `topmost = false`, so child windows show on top, as on the Mac.
