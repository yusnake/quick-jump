pub mod dockbar;
pub mod launcher;
pub mod text_input;
pub mod theme;

use gpui::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

pub fn extract_hwnd(window: &Window) -> isize {
    if let Ok(handle) = HasWindowHandle::window_handle(window) {
        if let RawWindowHandle::Win32(h) = handle.as_raw() {
            return h.hwnd.get();
        }
    }
    0
}
