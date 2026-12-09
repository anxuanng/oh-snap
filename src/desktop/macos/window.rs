//! What AppKit must be told about the overlay window that winit has no call for.

use objc2::MainThreadMarker;
use objc2_app_kit::{NSPopUpMenuWindowLevel, NSScreen, NSView};
use objc2_foundation::{NSNumber, NSString};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

/// Puts the overlay above the menu bar and the Dock. winit's "always on top" is the floating
/// level, which is under both: a drag that began in the menu bar opened a menu instead of a
/// selection, and the menu bar covered the top of the toolbar.
pub fn cover_menu_bar(window: &Window) {
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // The handle of a live winit window is its NSView, and windows live on the main thread.
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    if let Some(window) = view.window() {
        window.setLevel(NSPopUpMenuWindowLevel);
    }
}

/// How many points at the top of a display the camera housing hides; 0 without a notch, and
/// 0 off the main thread, where AppKit cannot be asked.
pub fn top_inset_points(display_id: u32) -> f64 {
    let Some(main_thread) = MainThreadMarker::new() else {
        return 0.0;
    };
    let key = NSString::from_str("NSScreenNumber");
    NSScreen::screens(main_thread)
        .iter()
        .find(|screen| {
            let number = screen.deviceDescription().objectForKey(&key);
            number.and_then(|number| number.downcast_ref::<NSNumber>().map(NSNumber::unsignedIntValue)) == Some(display_id)
        })
        .map_or(0.0, |screen| screen.safeAreaInsets().top)
}
