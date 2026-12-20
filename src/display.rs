//! How Windows shows colours on the monitor a window is on: in HDR or not, and how bright it draws SDR content
//! there (the "SDR content brightness" slider), which is where the game's white lands in a picture captured off
//! that screen (see [`crate::scrgb`]). Windows' own display settings: nothing of the game is asked.

use std::fmt;
use std::mem::size_of;

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LUID};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
};

/// DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO_2 (Windows 11 24H2): tells HDR from a wide-gamut SDR mode.
const GET_ADVANCED_COLOR_INFO_2: DISPLAYCONFIG_DEVICE_INFO_TYPE =
    DISPLAYCONFIG_DEVICE_INFO_TYPE(15);

/// DISPLAYCONFIG_ADVANCED_COLOR_MODE_HDR.
const ADVANCED_COLOR_MODE_HDR: u32 = 2;

/// DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, its flags as one number (bit 1: advanced colour is on).
#[repr(C)]
#[derive(Default)]
struct AdvancedColorInfo {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
    color_encoding: u32,
    bits_per_color_channel: u32,
}

/// DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2.
#[repr(C)]
#[derive(Default)]
struct AdvancedColorInfo2 {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    value: u32,
    color_encoding: u32,
    bits_per_color_channel: u32,
    active_color_mode: u32,
}

/// DISPLAYCONFIG_SDR_WHITE_LEVEL.
#[repr(C)]
#[derive(Default)]
struct SdrWhiteLevel {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    /// 1000 is 80 nits.
    sdr_white_level: u32,
}

/// The colour state of one monitor.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayColor {
    /// Its name to Windows (`\\.\DISPLAY2`); empty when it couldn't be told.
    pub monitor: String,
    /// HDR is on for it.
    pub hdr: bool,
    /// Where SDR white is drawn, in nits (80 on a screen that isn't in HDR).
    pub sdr_white_nits: f64,
}

impl DisplayColor {
    /// A screen that isn't in HDR, or one nothing could be found out about.
    pub fn sdr(monitor: impl Into<String>) -> Self {
        Self {
            monitor: monitor.into(),
            hdr: false,
            sdr_white_nits: 80.0,
        }
    }

    /// The monitor most of `hwnd` is on.
    pub fn of_window(hwnd: HWND) -> Self {
        let Some(device) = monitor_device(hwnd) else {
            return Self::sdr("");
        };

        let Some(paths) = active_paths() else {
            return Self::sdr(device);
        };

        for path in &paths {
            let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            if !ask(
                &mut name,
                DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                path.sourceInfo.adapterId,
                path.sourceInfo.id,
            ) {
                continue;
            }

            if !text(&name.viewGdiDeviceName).eq_ignore_ascii_case(&device) {
                continue;
            }

            let (adapter, id) = (path.targetInfo.adapterId, path.targetInfo.id);
            return Self {
                monitor: device,
                hdr: is_hdr(adapter, id),
                sdr_white_nits: white_nits(adapter, id),
            };
        }

        Self::sdr(device)
    }
}

impl fmt::Display for DisplayColor {
    /// For the log: `HDR screen \\.\DISPLAY2, SDR white 200 nits`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = if self.monitor.is_empty() {
            String::new()
        } else {
            format!(" {}", self.monitor)
        };
        if self.hdr {
            write!(
                f,
                "HDR screen{name}, SDR white {:.0} nits",
                self.sdr_white_nits
            )
        } else {
            write!(f, "SDR screen{name}")
        }
    }
}

/// The device name (`\\.\DISPLAY2`) of the monitor most of the window is on.
fn monitor_device(hwnd: HWND) -> Option<String> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info` is a MONITORINFOEXW with its size set, which GetMonitorInfoW accepts through a MONITORINFO pointer.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.is_invalid()
            || !GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()).as_bool()
        {
            return None;
        }
    }

    Some(text(&info.szDevice))
}

/// Every active display path (a source, the monitor's side of the GPU, and its target, the monitor).
fn active_paths() -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
    let (mut path_count, mut mode_count) = (0u32, 0u32);
    // SAFETY: both counts are valid for writes; the arrays passed to QueryDisplayConfig hold as many elements as the counts say.
    unsafe {
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            != ERROR_SUCCESS
            || path_count == 0
        {
            return None;
        }

        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count.max(1) as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        ) != ERROR_SUCCESS
        {
            return None;
        }

        paths.truncate(path_count as usize);
        Some(paths)
    }
}

fn is_hdr(adapter: LUID, id: u32) -> bool {
    // The newer question first: "advanced colour" alone is also on for a wide-gamut SDR mode.
    let mut newer = AdvancedColorInfo2::default();
    if ask(&mut newer, GET_ADVANCED_COLOR_INFO_2, adapter, id) {
        return newer.active_color_mode == ADVANCED_COLOR_MODE_HDR;
    }

    let mut older = AdvancedColorInfo::default();
    ask(
        &mut older,
        DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
        adapter,
        id,
    ) && older.value & 2 != 0 // advancedColorEnabled
}

fn white_nits(adapter: LUID, id: u32) -> f64 {
    let mut packet = SdrWhiteLevel::default();
    let answered = ask(
        &mut packet,
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
        adapter,
        id,
    );
    if answered && (250..=20_000).contains(&packet.sdr_white_level) {
        f64::from(packet.sdr_white_level) / 1000.0 * 80.0
    } else {
        80.0
    }
}

/// A request packet for `DisplayConfigGetDeviceInfo`: a `#[repr(C)]` struct that starts with the header.
///
/// # Safety
/// The implementing type must be `#[repr(C)]`, hold only plain data, and have the header as its first field.
unsafe trait Packet: Sized {
    fn header(&mut self) -> &mut DISPLAYCONFIG_DEVICE_INFO_HEADER;
}

macro_rules! packet {
    ($($type:ty),*) => {$(
        // SAFETY: #[repr(C)], plain data, the header first.
        unsafe impl Packet for $type {
            fn header(&mut self) -> &mut DISPLAYCONFIG_DEVICE_INFO_HEADER {
                &mut self.header
            }
        }
    )*};
}

packet!(
    DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    AdvancedColorInfo,
    AdvancedColorInfo2,
    SdrWhiteLevel
);

/// One question to Windows about a display; true when it answered into `packet`.
fn ask<T: Packet>(
    packet: &mut T,
    kind: DISPLAYCONFIG_DEVICE_INFO_TYPE,
    adapter: LUID,
    id: u32,
) -> bool {
    let header = packet.header();
    header.r#type = kind;
    header.size = size_of::<T>() as u32;
    header.adapterId = adapter;
    header.id = id;
    // SAFETY: a Packet is a whole request starting with its header, and its size is the one given in the header.
    unsafe { DisplayConfigGetDeviceInfo((&raw mut *packet).cast()) == 0 }
}

fn text(utf16: &[u16]) -> String {
    let end = utf16.iter().position(|&c| c == 0).unwrap_or(utf16.len());
    String::from_utf16_lossy(&utf16[..end])
}
