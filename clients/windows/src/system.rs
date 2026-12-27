//! What the window library does not offer: the file dialog, the clipboard,
//! the window's icon and place in the task bar, the user's preferences,
//! Windows' own wireless displays, and installing ffmpeg.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use crabplay_core::ScreenSource;
use windows::core::{w, Result, GUID, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_CANCELLED, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Globalization::{
    GetLocaleInfoEx, GetUserPreferredUILanguages, LOCALE_SDECIMAL, MUI_LANGUAGE_NAME,
};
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
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetDoubleClickTime, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, ShellExecuteW, FOS_FORCEFILESYSTEM, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FlashWindowEx, GetForegroundWindow, GetSystemMetrics, GetWindowLongPtrW, LoadImageW,
    SendMessageW, SetWindowLongPtrW, SystemParametersInfoW, FLASHWINFO, FLASHW_TIMERNOFG,
    FLASHW_TRAY, GWL_EXSTYLE, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR, SM_CXICON,
    SM_CXSMICON, SPI_GETHIGHCONTRAST, SW_SHOWNORMAL, WM_SETICON, WS_EX_LAYOUTRTL,
};
use windows::UI::ViewManagement::UISettings;

use crate::model::Look;
use crate::text::{t, Texts};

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

    /// For languages that are read from the right: the window's own buttons
    /// go to the left.
    pub fn mirror(self) {
        // SAFETY: only changes the style of this program's window.
        unsafe {
            let style = GetWindowLongPtrW(self.handle(), GWL_EXSTYLE);
            let style = style | WS_EX_LAYOUTRTL.0 as isize;
            SetWindowLongPtrW(self.handle(), GWL_EXSTYLE, style);
        }
    }

    /// Lets the button in the task bar flash until the user looks, unless
    /// the user is here.
    pub fn call_for_attention(self) {
        let flash = FLASHWINFO {
            cbSize: size_of::<FLASHWINFO>() as u32,
            hwnd: self.handle(),
            dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
            uCount: 3,
            dwTimeout: 0,
        };
        // SAFETY: the structure is complete and has its size in it.
        unsafe {
            if GetForegroundWindow() != self.handle() {
                let _ = FlashWindowEx(&flash);
            }
        }
    }

    /// Itself as something to share, which it is not.
    pub fn source(self) -> ScreenSource {
        ScreenSource::WindowId(self.0 as u64)
    }
}

/// Which files a dialog offers. Windows remembers the last folder of each.
#[derive(Clone, Copy)]
pub struct FileKind {
    pub title: fn(&Texts) -> &'static str,
    pub name: fn(&Texts) -> &'static str,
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
        let file = show_file_dialog(owner, kind);
        CoUninitialize();
        file.inspect_err(|e| {
            if e.code() != ERROR_CANCELLED.to_hresult() {
                eprintln!("crabplay: cannot let the user choose a file: {e}");
            }
        })
        .ok()
    }
}

unsafe fn show_file_dialog(owner: Window, kind: FileKind) -> Result<PathBuf> {
    let patterns: Vec<String> = kind.extensions.iter().map(|e| format!("*.{e}")).collect();
    let (name, patterns) = (
        HSTRING::from((kind.name)(t())),
        HSTRING::from(patterns.join(";")),
    );
    let all = HSTRING::from(t().all_files);
    let filters = [
        COMDLG_FILTERSPEC {
            pszName: PCWSTR(name.as_ptr()),
            pszSpec: PCWSTR(patterns.as_ptr()),
        },
        COMDLG_FILTERSPEC {
            pszName: PCWSTR(all.as_ptr()),
            pszSpec: w!("*.*"),
        },
    ];
    // SAFETY: see `pick_file`.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetClientGuid(&GUID::from_u128(kind.id))?;
        dialog.SetTitle(&HSTRING::from((kind.title)(t())))?;
        dialog.SetFileTypes(&filters)?;
        // ffmpeg needs a path: nothing on a phone, say.
        dialog.SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM)?;
        dialog.Show(Some(owner.handle()))?;
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let file = PathBuf::from(path.to_hstring().to_os_string());
        CoTaskMemFree(Some(path.0.cast()));
        Ok(file)
    }
}

/// How far apart the clicks of a double click may be.
pub fn double_click_time() -> Duration {
    // SAFETY: only reads a setting.
    Duration::from_millis(unsafe { GetDoubleClickTime() }.into())
}

/// Whether a button of the mouse is held: the main one may be either.
pub fn mouse_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON]
        .iter()
        // SAFETY: only asks; the highest bit says that it is down.
        .any(|key| unsafe { GetAsyncKeyState(key.0.into()) } < 0)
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

/// The languages the user reads, the best one first.
pub fn languages() -> Vec<String> {
    let mut buffer = [0u16; 512];
    let (mut count, mut length) = (0, buffer.len() as u32);
    // SAFETY: the buffer has the length given.
    let got = unsafe {
        let text = Some(PWSTR(buffer.as_mut_ptr()));
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, text, &mut length)
    };
    // Each ends with a zero, the list with another one.
    let names = buffer.split(|c| *c == 0).take(count as usize);
    match got.is_ok() {
        true => names.map(String::from_utf16_lossy).collect(),
        false => Vec::new(),
    }
}

/// What the user writes between a number and its fraction.
pub fn decimal_separator() -> String {
    let mut buffer = [0u16; 8];
    // SAFETY: plain call; no name means the user's own settings.
    let n = unsafe { GetLocaleInfoEx(None, LOCALE_SDECIMAL, Some(&mut buffer)) };
    match n {
        // With the zero at the end.
        2.. => String::from_utf16_lossy(&buffer[..n as usize - 1]),
        _ => ".".to_owned(),
    }
}

/// Fills in what the window library does not tell.
pub fn update_look(look: &mut Look) {
    look.high_contrast = high_contrast();
    if let Ok(scale) = UISettings::new().and_then(|s| s.TextScaleFactor()) {
        look.text_scale = scale;
    }
}

/// Whether one of the contrast themes is on.
fn high_contrast() -> bool {
    let size = size_of::<HIGHCONTRASTW>() as u32;
    let mut info = HIGHCONTRASTW {
        cbSize: size,
        ..Default::default()
    };
    // SAFETY: fills in the structure, which has its size in it.
    let got = unsafe {
        let to = Some((&raw mut info).cast());
        SystemParametersInfoW(SPI_GETHIGHCONTRAST, size, to, Default::default())
    };
    got.is_ok() && info.dwFlags.contains(HCF_HIGHCONTRASTON)
}

/// Opens Windows' own panel for wireless displays, as Win+K does. It mirrors
/// the whole screen to Miracast receivers that are not on the network, to
/// which Windows lets no other program send. False if it does not open: tell
/// the user the keys.
pub fn open_wireless_displays() -> bool {
    // Not documented, but Windows' own settings use it.
    const PANEL: PCWSTR = w!("ms-settings-connectabledevices:devicediscovery");
    // SAFETY: the strings are constants.
    let result = unsafe { ShellExecuteW(None, w!("open"), PANEL, None, None, SW_SHOWNORMAL) };
    // Up to 32 are errors.
    result.0 as usize > 32
}

/// Adds the directories to this program's `PATH` that were added to the
/// user's since it started, so that it finds what was just installed.
pub fn refresh_path() {
    let machine = w!(r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment");
    let own = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&own).collect();
    let before = dirs.len();
    for (root, key) in [
        (HKEY_CURRENT_USER, w!("Environment")),
        (HKEY_LOCAL_MACHINE, machine),
    ] {
        for dir in std::env::split_paths(&registry_text(root, key, w!("Path"))) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    if let (true, Ok(path)) = (dirs.len() > before, std::env::join_paths(&dirs)) {
        std::env::set_var("PATH", path);
    }
}

/// Empty when it is not there. Variables in it are replaced.
fn registry_text(root: HKEY, key: PCWSTR, name: PCWSTR) -> OsString {
    use std::os::windows::ffi::OsStringExt;
    // The longest an environment variable can be.
    let mut text = vec![0u16; 32 * 1024];
    let mut size = size_of_val(&text[..]) as u32;
    // SAFETY: the buffer has the size given, in bytes.
    let got = unsafe {
        let to = Some(text.as_mut_ptr().cast());
        RegGetValueW(root, key, name, RRF_RT_REG_SZ, None, to, Some(&mut size))
    };
    let end = text.iter().position(|c| *c == 0).unwrap_or(0);
    match got.is_ok() {
        true => OsString::from_wide(&text[..end]),
        false => OsString::new(),
    }
}

/// Installs ffmpeg with Windows' own package manager; what it says when it
/// cannot. Blocks: not for the window's thread.
pub fn install_ffmpeg() -> std::result::Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut winget = std::process::Command::new("winget");
    winget
        .args(["install", "--exact", "--id", "Gyan.FFmpeg.Essentials"])
        .args(["--source", "winget", "--disable-interactivity"])
        .stdin(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let out = winget.output().map_err(|e| format!("winget: {e}"))?;
    refresh_path();
    // It says that it failed when ffmpeg is there already.
    if crabplay_core::find_ffmpeg().is_some() {
        return Ok(());
    }
    // Lines that show progress are overwritten again and again.
    let text = String::from_utf8_lossy(&out.stdout);
    let lines = text.lines().filter_map(|l| l.rsplit('\r').next());
    let said = |l: &&str| l.chars().filter(|c| c.is_alphabetic()).count() > 3;
    let lines: Vec<&str> = lines.map(str::trim).filter(said).collect();
    Err(format!("winget: {}\n{}", out.status, lines.join("\n")))
}
