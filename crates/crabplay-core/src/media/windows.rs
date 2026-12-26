//! The open windows' titles, which ffmpeg cannot list: `EnumWindows` and
//! friends from user32, a system DLL (no crate).

use std::ffi::c_void;

type Hwnd = *mut c_void;
type EnumProc = unsafe extern "system" fn(Hwnd, isize) -> i32;

#[link(name = "user32")]
extern "system" {
    fn EnumWindows(callback: EnumProc, param: isize) -> i32;
    fn IsWindowVisible(window: Hwnd) -> i32;
    fn GetWindowTextW(window: Hwnd, text: *mut u16, max: i32) -> i32;
}

/// The titles of the visible top-level windows, topmost first.
pub fn titles() -> Vec<String> {
    let mut titles: Vec<String> = Vec::new();
    // SAFETY: `collect` has the callback's ABI and is only called during
    // this call, with the pointer to `titles`, which nothing else uses then.
    unsafe { EnumWindows(collect, &raw mut titles as isize) };
    titles
}

unsafe extern "system" fn collect(window: Hwnd, titles: isize) -> i32 {
    let mut text = [0u16; 512];
    // SAFETY: `window` comes from EnumWindows, the buffer has the length
    // given, and `titles` is the pointer `titles()` passed.
    unsafe {
        if IsWindowVisible(window) != 0 {
            let n = GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32);
            if n > 0 {
                (*(titles as *mut Vec<String>)).push(String::from_utf16_lossy(&text[..n as usize]));
            }
        }
    }
    1 // go on
}
