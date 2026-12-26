//! What the window library does not offer: the file dialog, previews of
//! screens and windows, the clipboard, the window's icon.

use std::path::PathBuf;
use std::sync::Arc;

use crabplay_core::{ScreenSource, Shareable};
use windows::core::{w, Result, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, SetStretchBltMode, StretchBlt, BITMAPFILEHEADER, BITMAPINFO,
    BITMAPINFOHEADER, DIB_RGB_COLORS, HALFTONE, HBITMAP, HDC, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetSystemMetrics, GetWindowRect, LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL,
    IMAGE_ICON, LR_DEFAULTCOLOR, SM_CXICON, SM_CXSMICON, WM_SETICON,
};

/// The window of the app, for other threads.
#[derive(Debug, Clone, Copy)]
pub struct Window(isize);

impl Window {
    pub fn new(handle: *mut std::ffi::c_void) -> Window {
        Window(handle as isize)
    }

    fn handle(self) -> HWND {
        HWND(self.0 as *mut _)
    }

    /// Shows the program's own icon in the task bar and the window switcher.
    pub fn show_icon(self) {
        /// Where the build script puts it.
        const ICON: PCWSTR = PCWSTR(std::ptr::without_provenance(1));
        for (kind, metric) in [(ICON_BIG, SM_CXICON), (ICON_SMALL, SM_CXSMICON)] {
            // SAFETY: loads a resource of this program; the icon has to live
            // as long as the window, so nothing frees it.
            unsafe {
                let size = GetSystemMetrics(metric);
                let icon = GetModuleHandleW(None).and_then(|module| {
                    let module = Some(module.into());
                    LoadImageW(module, ICON, IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
                });
                if let Ok(icon) = icon {
                    let (kind, icon) = (WPARAM(kind as usize), LPARAM(icon.0 as isize));
                    SendMessageW(self.handle(), WM_SETICON, Some(kind), Some(icon));
                }
            }
        }
    }
}

/// Which files a dialog offers. Windows remembers the last folder of each.
#[derive(Clone, Copy)]
pub struct FileKind {
    pub title: &'static str,
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    pub id: u128,
}

/// Lets the user choose a file; `None` when they do not. Blocks: not for the
/// window's thread.
pub fn pick_file(owner: Window, kind: FileKind) -> Option<PathBuf> {
    // SAFETY: COM is set up for this thread as long as the dialog lives; the
    // strings given to it outlive the calls.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().ok()?;
        // An error is the user closing the dialog.
        let file = show_file_dialog(owner, kind).ok();
        CoUninitialize();
        file
    }
}

unsafe fn show_file_dialog(owner: Window, kind: FileKind) -> Result<PathBuf> {
    let patterns: Vec<String> = kind.extensions.iter().map(|e| format!("*.{e}")).collect();
    let (name, patterns) = (HSTRING::from(kind.name), HSTRING::from(patterns.join(";")));
    let filters = [
        COMDLG_FILTERSPEC {
            pszName: PCWSTR(name.as_ptr()),
            pszSpec: PCWSTR(patterns.as_ptr()),
        },
        COMDLG_FILTERSPEC {
            pszName: w!("All files"),
            pszSpec: w!("*.*"),
        },
    ];
    // SAFETY: see `pick_file`.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetClientGuid(&GUID::from_u128(kind.id))?;
        dialog.SetTitle(&HSTRING::from(kind.title))?;
        dialog.SetFileTypes(&filters)?;
        dialog.Show(Some(owner.handle()))?;
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let file = PathBuf::from(path.to_hstring().to_os_string());
        CoTaskMemFree(Some(path.0.cast()));
        Ok(file)
    }
}

pub fn copy_text(owner: Window, text: &str) {
    let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SAFETY: the memory has the size of the text; the clipboard owns it
    // once it took it.
    unsafe {
        if OpenClipboard(Some(owner.handle())).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, size_of_val(&text[..])) {
            let to = GlobalLock(memory).cast::<u16>();
            if !to.is_null() {
                to.copy_from_nonoverlapping(text.as_ptr(), text.len());
                let _ = GlobalUnlock(memory);
                let _ = SetClipboardData(CF_UNICODETEXT.0.into(), Some(HANDLE(memory.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

/// The size a preview is scaled down to fit, in pixels.
const PREVIEW: (i32, i32) = (400, 225);

/// A picture of what is on a screen or in a window now, as a BMP file.
pub fn preview(of: &Shareable) -> Option<Arc<[u8]>> {
    match of {
        Shareable::Screen {
            x,
            y,
            width,
            height,
            ..
        } => {
            let (width, height) = (*width as i32, *height as i32);
            // SAFETY: the whole desktop's context is released after use.
            unsafe {
                let desktop = GetDC(None);
                let picture = scaled(desktop, (*x, *y), (width, height));
                ReleaseDC(None, desktop);
                picture
            }
        }
        Shareable::Window {
            source: ScreenSource::Window(title),
            ..
        } => {
            /// Also what the graphics card draws.
            const RENDER_FULL_CONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
            // SAFETY: the window may be gone at any time, then the calls fail.
            unsafe {
                let window = FindWindowW(None, &HSTRING::from(title.as_str())).ok()?;
                let mut outer = RECT::default();
                GetWindowRect(window, &mut outer).ok()?;
                // Without the invisible border for resizing.
                let mut frame = outer;
                let _ = DwmGetWindowAttribute(
                    window,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    (&raw mut frame).cast(),
                    size_of::<RECT>() as u32,
                );
                let size = |r: &RECT| (r.right - r.left, r.bottom - r.top);
                let at = (frame.left - outer.left, frame.top - outer.top);
                Canvas::new(size(&outer))?.filled(|to| {
                    PrintWindow(window, to, RENDER_FULL_CONTENT)
                        .as_bool()
                        .then(|| scaled(to, at, size(&frame)))?
                })
            }
        }
        _ => None,
    }
}

/// The area of `from` at `at`, scaled down.
///
/// # Safety
/// `from` is a valid device context.
unsafe fn scaled(from: HDC, at: (i32, i32), size: (i32, i32)) -> Option<Arc<[u8]>> {
    let factor = f64::min(
        f64::from(PREVIEW.0) / f64::from(size.0.max(1)),
        f64::from(PREVIEW.1) / f64::from(size.1.max(1)),
    )
    .min(1.0);
    let fit = |length: i32| ((f64::from(length) * factor) as i32).max(1);
    let to = (fit(size.0), fit(size.1));
    let canvas = Canvas::new(to)?;
    // SAFETY: both contexts and the bitmap are valid during the calls.
    unsafe {
        canvas.filled(|dc| {
            SetStretchBltMode(dc, HALFTONE);
            StretchBlt(
                dc,
                0,
                0,
                to.0,
                to.1,
                Some(from),
                at.0,
                at.1,
                size.0,
                size.1,
                SRCCOPY,
            )
            .as_bool()
            .then_some(())
        })?;
        bmp(canvas.dc, canvas.bitmap, to)
    }
}

/// A bitmap in memory to draw on.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
}

impl Canvas {
    fn new((width, height): (i32, i32)) -> Option<Canvas> {
        // SAFETY: creates objects, which `drop` deletes.
        unsafe {
            let screen = GetDC(None);
            let canvas = Canvas {
                dc: CreateCompatibleDC(Some(screen)),
                bitmap: CreateCompatibleBitmap(screen, width, height),
            };
            ReleaseDC(None, screen);
            (!canvas.dc.is_invalid() && !canvas.bitmap.is_invalid()).then_some(canvas)
        }
    }

    /// Calls `draw` with a context whose drawing goes to the bitmap.
    unsafe fn filled<T>(&self, draw: impl FnOnce(HDC) -> Option<T>) -> Option<T> {
        // SAFETY: the objects are valid; the old bitmap goes back before
        // they are deleted.
        unsafe {
            let old = SelectObject(self.dc, self.bitmap.into());
            let result = draw(self.dc);
            SelectObject(self.dc, old);
            result
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: they are this canvas' own, and not selected any more.
        unsafe {
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// `bitmap` as the bytes of a BMP file.
///
/// # Safety
/// `dc` and `bitmap` are valid, `bitmap` is not selected and `width` x
/// `height` large.
unsafe fn bmp(dc: HDC, bitmap: HBITMAP, (width, height): (i32, i32)) -> Option<Arc<[u8]>> {
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; (width * height * 4) as usize];
    let headers = size_of::<BITMAPFILEHEADER>() + size_of::<BITMAPINFOHEADER>();
    // SAFETY: the buffer has room for all rows at 32 bits per pixel. The
    // header is plain data without padding.
    unsafe {
        let rows = GetDIBits(
            dc,
            bitmap,
            0,
            height as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        if rows == 0 {
            return None;
        }
        let mut file = Vec::with_capacity(headers + pixels.len());
        file.extend(b"BM");
        file.extend(((headers + pixels.len()) as u32).to_le_bytes());
        file.extend([0; 4]);
        file.extend((headers as u32).to_le_bytes());
        let header = (&raw const info.bmiHeader).cast::<u8>();
        file.extend(std::slice::from_raw_parts(
            header,
            size_of::<BITMAPINFOHEADER>(),
        ));
        file.extend(pixels);
        Some(file.into())
    }
}
