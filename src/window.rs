//! Finds the game's window.

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, IsIconic, IsWindowVisible,
};
use windows::core::BOOL;

/// The window class of Path of Exile and Path of Exile 2.
const POE_CLASS: &str = "POEWindowClass";

#[derive(Clone, Debug)]
pub struct GameWindow {
    pub hwnd: HWND,
    pub title: String,
    pub class: String,
}

impl GameWindow {
    pub fn is_minimised(&self) -> bool {
        // SAFETY: takes any handle; a stale one answers false.
        unsafe { IsIconic(self.hwnd).as_bool() }
    }
}

/// The game's window: Path of Exile's by its window class, or with `title` the first visible window titled so
/// (an exact match before one that only contains it; letter case ignored).
pub fn find(title: Option<&str>) -> Option<GameWindow> {
    let windows = visible_windows();
    match title {
        None => windows.into_iter().find(|window| window.class == POE_CLASS),
        Some(title) => {
            let wanted = title.to_lowercase();
            let exact = windows
                .iter()
                .find(|window| window.title.to_lowercase() == wanted);
            exact
                .or_else(|| {
                    windows
                        .iter()
                        .find(|window| window.title.to_lowercase().contains(&wanted))
                })
                .cloned()
        }
    }
}

/// Every visible top-level window with a title, front to back.
fn visible_windows() -> Vec<GameWindow> {
    unsafe extern "system" fn each(hwnd: HWND, found: LPARAM) -> BOOL {
        // SAFETY: `found` is the vector `visible_windows` passed, alive and not otherwise used during the enumeration.
        let found = unsafe { &mut *(found.0 as *mut Vec<GameWindow>) };
        // SAFETY: the handle comes from the enumeration, and the buffers are valid for writes.
        unsafe {
            if IsWindowVisible(hwnd).as_bool() {
                let (mut title, mut class) = ([0u16; 512], [0u16; 256]);
                let title_length = GetWindowTextW(hwnd, &mut title).max(0) as usize;
                let class_length = GetClassNameW(hwnd, &mut class).max(0) as usize;
                if title_length > 0 {
                    found.push(GameWindow {
                        hwnd,
                        title: String::from_utf16_lossy(&title[..title_length]),
                        class: String::from_utf16_lossy(&class[..class_length]),
                    });
                }
            }
        }

        true.into()
    }

    let mut found: Vec<GameWindow> = Vec::new();
    // SAFETY: the callback only uses `found` while EnumWindows runs.
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&raw mut found as isize)) };
    found
}
