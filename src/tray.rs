//! The program's icon in the taskbar's notification area ("system tray"), with a tooltip that says what the
//! program is doing and a menu to start or stop, open the screenshots' folder, and quit.
//!
//! The icon needs a window to tell its clicks to: a hidden one that only passes them on to its thread's message
//! queue ([`MSG_MENU`], [`MSG_RESTORE`]), so that everything is acted on in one place, `main`'s message loop.

use std::mem::size_of;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, GetCursorPos, GetSystemMetrics, HICON, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW,
    MF_SEPARATOR, MF_STRING, PostMessageW, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON,
    SM_CYSMICON, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CONTEXTMENU, WM_NULL, WNDCLASSW,
};
use windows::core::{Error, HSTRING, PCWSTR, Result, w};

/// To the hidden window: something happened to the icon (a click, a key).
const MSG_ICON: u32 = WM_APP + 1;

/// To the thread's queue: the icon was clicked, its menu is wanted ([`Tray::menu`]).
pub const MSG_MENU: u32 = WM_APP + 2;

/// To the thread's queue: the taskbar was made anew (Explorer restarted) and has lost the icon ([`Tray::restore`]).
pub const MSG_RESTORE: u32 = WM_APP + 3;

/// The icon selected with the keyboard (NIN_KEYSELECT).
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

/// The icon's id in the program's resources (`build.rs` puts `assets/icon.ico` there under 1).
const ICON_RESOURCE: usize = 1;

const ICON_ID: u32 = 1;

/// The message the taskbar sends every top-level window when it's made anew; 0 until registered.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// What was picked from the icon's menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Start screenshotting, or stop.
    Toggle = 1,
    OpenFolder = 2,
    Exit = 3,
}

pub struct Tray {
    window: HWND,
    icon: HICON,
    tip: String,
}

impl Tray {
    /// Puts the icon in the notification area, with `tip` as its tooltip. Its window belongs to the calling thread,
    /// which must run a message loop and dispatch the window's messages.
    pub fn new(tip: &str) -> Result<Self> {
        // SAFETY: plain Win32 calls with valid arguments; the class and window names are static strings.
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class = w!("poeautostash.tray");
            let registered = RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: class,
                ..Default::default()
            });
            if registered == 0 {
                return Err(Error::from_thread());
            }

            TASKBAR_CREATED.store(
                RegisterWindowMessageW(w!("TaskbarCreated")),
                Ordering::SeqCst,
            );

            // Never shown. Not a message-only window: those aren't told when the taskbar is made anew.
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("poeautostash"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )?;

            let loaded = LoadImageW(
                Some(instance),
                PCWSTR(ICON_RESOURCE as *const u16),
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR,
            );
            let icon = match loaded {
                Ok(icon) => HICON(icon.0),
                Err(error) => {
                    let _ = DestroyWindow(window);
                    return Err(error);
                }
            };

            let tray = Self {
                window,
                icon,
                tip: tip.to_owned(),
            };
            if !tray.add() {
                return Err(Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    "the taskbar did not take the icon",
                ));
            }

            Ok(tray)
        }
    }

    /// Changes the tooltip.
    pub fn set_tip(&mut self, tip: &str) {
        if self.tip != tip {
            self.tip = tip.to_owned();
            // SAFETY: the data is complete and outlives the call.
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data()) };
        }
    }

    /// Puts the icon back after the taskbar was made anew ([`MSG_RESTORE`]).
    pub fn restore(&self) {
        self.add();
    }

    /// Shows the icon's menu at the mouse and waits for a pick; `None` when it was closed without one. `running`:
    /// a screenshotting run is in progress.
    pub fn menu(&self, running: bool) -> Option<Choice> {
        // SAFETY: the menu is made, used and destroyed here; the window is this tray's, on this thread.
        unsafe {
            let menu = CreatePopupMenu().ok()?;
            let toggle = if running {
                w!("Stop screenshotting\tF7")
            } else {
                w!("Start screenshotting\tF7")
            };
            let _ = AppendMenuW(menu, MF_STRING, Choice::Toggle as usize, toggle);
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                Choice::OpenFolder as usize,
                w!("Open screenshots folder"),
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, Choice::Exit as usize, w!("Exit"));

            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            // The window in front, or the menu stays open when the user clicks elsewhere; the empty message after
            // is the other half of that well-known remedy.
            let _ = SetForegroundWindow(self.window);
            let picked = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                at.x,
                at.y,
                None,
                self.window,
                None,
            );
            let _ = PostMessageW(Some(self.window), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);

            match picked.0 {
                1 => Some(Choice::Toggle),
                2 => Some(Choice::OpenFolder),
                3 => Some(Choice::Exit),
                _ => None,
            }
        }
    }

    fn add(&self) -> bool {
        let mut data = self.data();
        // SAFETY: the data is complete and outlives the calls.
        unsafe {
            if !Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
                return false;
            }

            // The current behaviour: clicks told as WM_CONTEXTMENU and NIN_SELECT, the tooltip drawn by the taskbar.
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
        }

        true
    }

    fn data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: MSG_ICON,
            hIcon: self.icon,
            ..Default::default()
        };
        let tip: Vec<u16> = HSTRING::from(self.tip.as_str())
            .iter()
            .copied()
            .take(data.szTip.len() - 1)
            .collect();
        data.szTip[..tip.len()].copy_from_slice(&tip);
        data
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: the icon and the window are this tray's own, made in `new` on this thread.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.data());
            let _ = DestroyIcon(self.icon);
            let _ = DestroyWindow(self.window);
        }
    }
}

/// The hidden window's: passes what happens to the icon on to the thread's queue, for the message loop to act on.
unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let pass_on = if message == MSG_ICON {
        // With NOTIFYICON_VERSION_4 the low word says what happened: a right click (WM_CONTEXTMENU), a left click
        // (NIN_SELECT) or Enter on the icon (NIN_KEYSELECT) all ask for the menu.
        let event = (lparam.0 as u32) & 0xffff;
        matches!(event, WM_CONTEXTMENU | NIN_SELECT | NIN_KEYSELECT).then_some(MSG_MENU)
    } else if message != 0 && message == TASKBAR_CREATED.load(Ordering::SeqCst) {
        Some(MSG_RESTORE)
    } else {
        // SAFETY: the arguments are the ones this procedure was called with.
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    };

    if let Some(message) = pass_on {
        // SAFETY: no window given: posts to this thread's own queue.
        let _ = unsafe { PostMessageW(None, message, WPARAM(0), LPARAM(0)) };
    }

    LRESULT(0)
}
