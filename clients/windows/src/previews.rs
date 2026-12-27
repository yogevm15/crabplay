//! What can be shared, with pictures of it.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use crabplay_core::{ScreenSource, Shareable};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, SetStretchBltMode, StretchBlt, BITMAPFILEHEADER, BITMAPINFO,
    BITMAPINFOHEADER, DIB_RGB_COLORS, HALFTONE, HBITMAP, HDC, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsHungAppWindow};

/// The bytes of an image file.
pub type Picture = Arc<[u8]>;

/// What a [`Lister`] tells.
pub enum News {
    /// All there is now.
    List(Vec<Shareable>),
    Picture(Shareable, Picture),
}

/// Watches what can be shared until it is dropped.
pub struct Lister {
    over: Arc<AtomicBool>,
}

impl Drop for Lister {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Relaxed);
    }
}

impl Lister {
    pub fn start(tell: impl Fn(News) + Clone + Send + 'static) -> Lister {
        const PAUSE: Duration = Duration::from_secs(1);
        let over = Arc::new(AtomicBool::new(false));
        let is_over = {
            let over = over.clone();
            move || over.load(Ordering::Relaxed)
        };
        let (to_draw, drawn) = mpsc::sync_channel(1);
        let news = tell.clone();
        // A thread of its own: a program that hangs could hold up its picture.
        std::thread::spawn(move || {
            // Each only once: new ones would flicker.
            let mut done = HashSet::new();
            for list in drawn {
                draw(list, &mut done, &news);
            }
        });
        std::thread::spawn(move || {
            while !is_over() {
                let list = crabplay_core::screen_sources();
                tell(News::List(list.clone()));
                let _ = to_draw.try_send(list);
                std::thread::sleep(PAUSE);
            }
        });
        Lister { over }
    }
}

fn draw(list: Vec<Shareable>, done: &mut HashSet<String>, tell: &impl Fn(News)) {
    for shareable in list {
        // A screen's place, too: another one may be the first one now. But
        // not a window's title.
        let key = match &shareable {
            Shareable::Screen { .. } => format!("{shareable:?}"),
            _ => format!("{:?}", shareable.source()),
        };
        if done.contains(&key) {
            continue;
        }
        if let Some(picture) = preview(&shareable) {
            done.insert(key);
            tell(News::Picture(shareable, picture));
        }
    }
}

/// The size a preview is scaled down to fit, in pixels.
const PREVIEW: (i32, i32) = (400, 225);

/// A picture of what is on a screen or in a window now, as a BMP file.
pub fn preview(of: &Shareable) -> Option<Picture> {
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
            source: ScreenSource::WindowId(id),
            ..
        } => {
            let window = HWND(std::ptr::without_provenance_mut(*id as usize));
            /// Also what the graphics card draws.
            const RENDER_FULL_CONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
            // SAFETY: the window may be gone at any time, then the calls fail.
            unsafe {
                // It would not answer, and hold this thread up.
                if IsHungAppWindow(window).as_bool() {
                    return None;
                }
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
unsafe fn scaled(from: HDC, at: (i32, i32), size: (i32, i32)) -> Option<Picture> {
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
unsafe fn bmp(dc: HDC, bitmap: HBITMAP, (width, height): (i32, i32)) -> Option<Picture> {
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
