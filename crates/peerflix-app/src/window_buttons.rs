//! The window's close, minimize and zoom buttons, which macOS centers in a
//! title bar of its own height.

use cpui::{
    Ui,
    raw_window_handle::{HasWindowHandle as _, RawWindowHandle},
};
use objc2_app_kit::{NSView, NSWindowButton};

/// How far the first button is from the window's left edge.
const LEFT: f64 = 18.;
/// The width to leave the buttons.
pub const WIDTH: f32 = 88.;

/// Centers the buttons in a title bar height tall. macOS puts them back as
/// it lays the window out, as on a resize, so it's for every frame.
pub fn center(ui: &Ui<'_>, height: f32) {
    let Ok(handle) = ui.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: the handle is of the window being drawn, so its view is alive,
    // and cpui draws on the main thread, which AppKit needs.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
    let Some(window) = view.window() else { return };
    let buttons = [
        NSWindowButton::CloseButton,
        NSWindowButton::MiniaturizeButton,
        NSWindowButton::ZoomButton,
    ]
    .map(|button| window.standardWindowButton(button));
    let [Some(close), Some(minimize), Some(zoom)] = buttons else {
        return;
    };
    // The system's title bar, which only takes clicks on the buttons inside it.
    // SAFETY: the superviews are only used here, while the window keeps them.
    let bar = unsafe { close.superview().and_then(|view| view.superview()) };
    let Some(bar) = bar else { return };

    let height = f64::from(height);
    let mut frame = bar.frame();
    let bottom = window.frame().size.height - height;
    if frame.size.height != height || frame.origin.y != bottom {
        frame.size.height = height;
        frame.origin.y = bottom;
        bar.setFrame(frame);
    }
    let step = minimize.frame().origin.x - close.frame().origin.x;
    for (button, x) in [
        (close, LEFT),
        (minimize, LEFT + step),
        (zoom, LEFT + 2. * step),
    ] {
        let mut origin = button.frame().origin;
        let y = (height - button.frame().size.height) / 2.;
        if origin.x != x || origin.y != y {
            (origin.x, origin.y) = (x, y);
            button.setFrameOrigin(origin);
        }
    }
}
