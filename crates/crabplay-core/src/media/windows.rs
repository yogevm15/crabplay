//! The screens and windows ffmpeg can capture on Windows, which it cannot
//! list itself.

use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, TRUE};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetShellWindow, GetWindowLongPtrW, GetWindowTextW, IsIconic, IsWindowVisible,
    GWL_EXSTYLE, WS_EX_TOOLWINDOW,
};

use crate::media::screencap::Monitor;

/// The screens in the order of ddagrab's `output_idx`: the outputs of the
/// first graphics adapter.
pub fn monitors() -> Vec<Monitor> {
    let mut monitors = Vec::new();
    // SAFETY: plain COM calls on objects that live as long as they are used.
    unsafe {
        let adapter = CreateDXGIFactory1::<IDXGIFactory1>().and_then(|f| f.EnumAdapters1(0));
        let Ok(adapter) = adapter else {
            return monitors;
        };
        while let Ok(output) = adapter.EnumOutputs(monitors.len() as u32) {
            let Ok(desc) = output.GetDesc() else { break };
            let r = desc.DesktopCoordinates;
            let name = &desc.DeviceName;
            let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            monitors.push(Monitor {
                name: String::from_utf16_lossy(&name[..end]),
                // The main screen is where the desktop's coordinates start.
                primary: (r.left, r.top) == (0, 0),
                width: (r.right - r.left) as u32,
                height: (r.bottom - r.top) as u32,
                x: r.left,
                y: r.top,
            });
        }
    }
    monitors
}

/// The titles of the windows a user would call open, topmost first.
pub fn titles() -> Vec<String> {
    let mut titles: Vec<String> = Vec::new();
    // SAFETY: `collect` is only called during this call, with the pointer to
    // `titles`, which nothing else uses then.
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&raw mut titles as isize));
    }
    titles
}

unsafe extern "system" fn collect(window: HWND, titles: LPARAM) -> BOOL {
    // SAFETY: `window` comes from EnumWindows and `titles` is the pointer
    // `titles()` passed.
    unsafe {
        if is_open(window) {
            let mut text = [0u16; 512];
            let n = GetWindowTextW(window, &mut text);
            if n > 0 {
                (*(titles.0 as *mut Vec<String>))
                    .push(String::from_utf16_lossy(&text[..n as usize]));
            }
        }
    }
    TRUE
}

/// Not minimized (there would be nothing to capture), not a helper window or
/// the desktop, and not one that Windows only pretends to show: those of
/// suspended apps and other virtual desktops are "cloaked".
unsafe fn is_open(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: the window may be gone by now, then the calls fail; `cloaked`
    // has the size given.
    unsafe {
        let _ = DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        );
        IsWindowVisible(window).as_bool()
            && !IsIconic(window).as_bool()
            && cloaked == 0
            && window != GetShellWindow()
            && GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0
    }
}
