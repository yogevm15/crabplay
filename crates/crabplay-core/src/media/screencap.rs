//! Screen capture through ffmpeg: its input arguments that capture a
//! screen or a window on each OS (strings for ffmpeg, no OS API).
//!
//! | OS | Screen N | Window | Sound |
//! |---|---|---|---|
//! | macOS | `avfoundation` "Capture screen N-1" | — | — (needs a virtual device) |
//! | Windows | `ddagrab` (Desktop Duplication) output N-1 of the first graphics adapter, `gfxcapture` (Windows.Graphics.Capture, ffmpeg 8.1) `hmonitor=` for those of others | `gfxcapture` `hwnd=`, else `gdigrab` `title=`, of a window from `EnumWindows` | — (no WASAPI loopback in ffmpeg) |
//! | Linux (X11) | `x11grab`, the monitor's area from `xrandr --listmonitors` | `x11grab -window_id` from `xwininfo -root -tree` | PulseAudio/PipeWire `@DEFAULT_MONITOR@` |
//!
//! Wayland sessions are refused (`x11grab` sees only X11 clients; the
//! portal capture, `media::portal`, is for them). The OS is a string
//! (`std::env::consts::OS`) and the helper programs' output is passed in,
//! so every OS's arguments are tested everywhere.
//!
//! Sources: ffmpeg's device documentation (avfoundation, gdigrab, x11grab,
//! pulse) and filter documentation (ddagrab, gfxcapture, hwdownload);
//! PulseAudio's special source names (`@DEFAULT_MONITOR@`).

use crate::error::{Error, Result};
use crate::opts::ScreenTarget;

/// ffmpeg's input arguments and what the user should know about them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenInput {
    pub args: Vec<String>,
    /// Whether the arguments capture sound.
    pub audio: bool,
    /// Warnings to show (no sound on this OS, ...).
    pub notes: Vec<String>,
}

/// A screen on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    /// Its `HMONITOR`.
    pub handle: usize,
    /// It is connected to the first graphics adapter, the only one ddagrab
    /// sees.
    pub first_adapter: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// An open window on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// Its `HWND`.
    pub handle: usize,
    pub title: String,
}

/// What the arguments are built from.
pub struct Env<'a> {
    /// `std::env::consts::OS`.
    pub os: &'a str,
    /// An environment variable.
    pub var: &'a dyn Fn(&str) -> Option<String>,
    /// Runs a helper program (`xrandr`, `xwininfo`): its stdout, `None`
    /// if it cannot run.
    pub run: &'a dyn Fn(&str, &[&str]) -> Option<String>,
    /// The screens, those of the first adapter first (asked for on Windows
    /// only).
    pub screens: &'a dyn Fn() -> Vec<Screen>,
    /// The open windows (asked for on Windows only).
    pub windows: &'a dyn Fn() -> Vec<Window>,
    /// Whether ffmpeg has this filter.
    pub filter: &'a dyn Fn(&str) -> bool,
}

/// ffmpeg input arguments that capture `target` at `fps`, with the
/// system's sound when `audio` and the OS allows.
pub fn ffmpeg_input(
    env: &Env,
    target: &ScreenTarget,
    fps: u32,
    audio: bool,
) -> Result<ScreenInput> {
    let fps = fps.clamp(1, 120).to_string();
    match env.os {
        "macos" => macos(target, &fps, audio),
        "windows" => windows(env, target, &fps, audio),
        "linux" | "freebsd" | "openbsd" | "netbsd" | "dragonfly" => x11(env, target, &fps, audio),
        os => Err(Error::unsupported(format!(
            "no ffmpeg screen capture for {os}"
        ))),
    }
}

fn strings(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn macos(target: &ScreenTarget, fps: &str, audio: bool) -> Result<ScreenInput> {
    let device = match target {
        ScreenTarget::Display(n) => format!("Capture screen {}", n - 1),
        ScreenTarget::Window(_) | ScreenTarget::WindowId(_) => {
            return Err(Error::unsupported(
                "ffmpeg cannot capture a single window on macOS",
            ))
        }
        ScreenTarget::Pick => {
            return Err(Error::unsupported(
                "picking what to share needs the desktop's portal (Linux on Wayland)",
            ))
        }
    };
    let mut args = strings(&[
        "-f",
        "avfoundation",
        "-capture_cursor",
        "1",
        "-framerate",
        fps,
        "-i",
    ]);
    args.push(format!("{device}:none"));
    let mut notes = Vec::new();
    if audio {
        notes.push(
            "ffmpeg cannot record the computer's sound on macOS (it needs a virtual audio \
             device such as BlackHole); streaming the screen without sound"
                .to_owned(),
        );
    }
    Ok(ScreenInput {
        args,
        audio: false,
        notes,
    })
}

fn windows(env: &Env, target: &ScreenTarget, fps: &str, audio: bool) -> Result<ScreenInput> {
    let modern = || (env.filter)("gfxcapture");
    let args = match target {
        ScreenTarget::Display(n) => {
            let n = *n as usize - 1;
            match (env.screens)().get(n) {
                Some(s) if !s.first_adapter && !modern() => {
                    return Err(Error::unsupported(
                        "this screen is connected to another graphics adapter than the first; \
                         capturing it needs ffmpeg 8.1 or newer",
                    ))
                }
                Some(s) if !s.first_adapter => gfxcapture("hmonitor", s.handle, fps),
                // Desktop Duplication (Windows 8+, D3D11), copied to system
                // memory for the encoders.
                _ => vec![
                    "-f".into(),
                    "lavfi".into(),
                    "-i".into(),
                    format!(
                        "ddagrab=output_idx={n}:framerate={fps}:draw_mouse=1,hwdownload,\
                         format=bgra"
                    ),
                ],
            }
        }
        ScreenTarget::Window(_) | ScreenTarget::WindowId(_) => {
            let windows = (env.windows)();
            let window = find_open_window(&windows, target)?;
            if modern() {
                gfxcapture("hwnd", window.handle, fps)
            } else {
                // gdigrab takes the topmost window with a title.
                let same = |w: &&Window| w.title == window.title;
                if windows.iter().find(same) != Some(window) {
                    return Err(Error::unsupported(format!(
                        "another window is called \"{}\", too; telling them apart needs \
                         ffmpeg 8.1 or newer",
                        window.title
                    )));
                }
                // Black for windows the graphics card draws, as most
                // browsers' are.
                let mut a = strings(&["-f", "gdigrab", "-framerate", fps, "-draw_mouse", "1"]);
                a.extend(["-i".into(), format!("title={}", window.title)]);
                a
            }
        }
        ScreenTarget::Pick => {
            return Err(Error::unsupported(
                "picking what to share needs the desktop's portal (Linux on Wayland)",
            ))
        }
    };
    let mut notes = Vec::new();
    if audio {
        notes.push(
            "ffmpeg cannot record the computer's sound on Windows (no WASAPI loopback); \
             streaming without sound"
                .to_owned(),
        );
    }
    Ok(ScreenInput {
        args,
        audio: false,
        notes,
    })
}

/// Windows.Graphics.Capture of the `what` (`hwnd`, `hmonitor`) with this
/// handle.
fn gfxcapture(what: &str, handle: usize, fps: &str) -> Vec<String> {
    let filter = format!(
        "gfxcapture={what}={handle}:max_framerate={fps}:resize_mode=scale_aspect,\
         hwdownload,format=bgra"
    );
    vec!["-f".into(), "lavfi".into(), "-i".into(), filter]
}

/// A monitor from `xrandr --listmonitors`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    pub name: String,
    pub primary: bool,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
}

/// Parses `xrandr --listmonitors`:
///
/// ```text
/// Monitors: 2
///  0: +*eDP-1 1920/344x1080/194+0+0  eDP-1
///  1: +HDMI-1 2560/597x1440/336+1920+0  HDMI-1
/// ```
pub fn parse_monitors(out: &str) -> Vec<Monitor> {
    let mut v = Vec::new();
    for line in out
        .lines()
        .skip_while(|l| !l.starts_with("Monitors:"))
        .skip(1)
    {
        let mut f = line.split_whitespace();
        let (Some(_index), Some(flags_name), Some(geom)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let primary = flags_name.trim_start_matches('+').starts_with('*');
        let name = f
            .next()
            .unwrap_or_else(|| flags_name.trim_start_matches(['+', '*']))
            .to_owned();
        if let Some(m) = parse_geometry(geom) {
            v.push(Monitor {
                name,
                primary,
                width: m.0,
                height: m.1,
                x: m.2,
                y: m.3,
            });
        }
    }
    v
}

/// `W/mmxH/mm+X+Y` → (W, H, X, Y).
fn parse_geometry(g: &str) -> Option<(u32, u32, i32, i32)> {
    let (w, rest) = g.split_once('x')?;
    let w = w.split('/').next()?.parse().ok()?;
    let h_end = rest.find(['+', '-'])?;
    let h = rest[..h_end].split('/').next()?.parse().ok()?;
    // `+X+Y`, where X and Y may be negative (`+-1280+0`).
    let pos = &rest[h_end..];
    let pos = pos.strip_prefix('+').unwrap_or(pos);
    let split = pos.get(1..)?.find(['+', '-'])? + 1;
    let x = pos[..split].parse().ok()?;
    let y = pos[split..].trim_start_matches('+').parse().ok()?;
    Some((w, h, x, y))
}

/// Whether a window titled `title` is meant by `text`, a part of it.
fn title_matches(title: &str, text: &str) -> bool {
    title.to_lowercase().contains(&text.to_lowercase())
}

/// The one of `windows` that `target` means.
fn find_open_window<'a>(windows: &'a [Window], target: &ScreenTarget) -> Result<&'a Window> {
    let find = |matches: &dyn Fn(&Window) -> bool| windows.iter().find(|w| matches(w));
    match target {
        ScreenTarget::Window(text) => find(&|w| w.title == *text)
            .or_else(|| find(&|w| title_matches(&w.title, text)))
            .ok_or_else(|| no_window(text)),
        ScreenTarget::WindowId(id) => find(&|w| w.handle as u64 == *id)
            .ok_or_else(|| Error::not_found("the window is closed or minimized")),
        _ => unreachable!("not a window"),
    }
}

fn no_window(text: &str) -> Error {
    Error::not_found(format!("no window whose title contains \"{text}\""))
}

/// The window id of the first window whose title contains `text`, from
/// `xwininfo -root -tree`:
///
/// ```text
///      0x3a00003 "Slides - Impress": ("libreoffice" "libreoffice")  1920x1080+0+0  +0+0
/// ```
pub fn find_window(tree: &str, text: &str) -> Option<String> {
    tree.lines().find_map(|line| {
        let line = line.trim_start();
        let (id, rest) = line.split_once(' ')?;
        if !id.starts_with("0x") {
            return None;
        }
        let name = rest.strip_prefix('"')?;
        let end = name.find("\":")?;
        title_matches(&name[..end], text).then(|| id.to_owned())
    })
}

fn x11(env: &Env, target: &ScreenTarget, fps: &str, audio: bool) -> Result<ScreenInput> {
    let display = (env.var)("DISPLAY").filter(|d| !d.is_empty());
    let wayland = (env.var)("WAYLAND_DISPLAY").is_some_and(|w| !w.is_empty())
        || (env.var)("XDG_SESSION_TYPE").as_deref() == Some("wayland");
    if wayland {
        return Err(Error::unsupported(
            "a Wayland session: ffmpeg's x11grab sees only X11 windows (a build with the \
             portal feature asks through the desktop's screen-sharing portal)",
        ));
    }
    let Some(display) = display else {
        return Err(Error::unsupported("no X11 display ($DISPLAY is not set)"));
    };
    let mut args = strings(&["-f", "x11grab", "-framerate", fps, "-draw_mouse", "1"]);
    match target {
        ScreenTarget::Window(text) => {
            let tree = (env.run)("xwininfo", &["-root", "-tree"])
                .ok_or_else(|| Error::not_found("capturing a window needs xwininfo (x11-utils)"))?;
            let id = find_window(&tree, text).ok_or_else(|| no_window(text))?;
            args.extend(["-window_id".into(), id, "-i".into(), display]);
        }
        ScreenTarget::WindowId(id) => {
            args.extend(["-window_id".into(), id.to_string(), "-i".into(), display]);
        }
        ScreenTarget::Display(_) => {
            let monitors = (env.run)("xrandr", &["--listmonitors"])
                .map(|o| parse_monitors(&o))
                .unwrap_or_default();
            let chosen = match target {
                ScreenTarget::Display(1) => monitors
                    .iter()
                    .find(|m| m.primary)
                    .or_else(|| monitors.first()),
                ScreenTarget::Display(n) => monitors.get(*n as usize - 1),
                _ => None,
            };
            match (chosen, target) {
                // One monitor (or no xrandr): the whole X screen.
                (Some(_), ScreenTarget::Display(1)) | (None, ScreenTarget::Display(1))
                    if monitors.len() <= 1 =>
                {
                    args.extend(["-i".into(), display]);
                }
                (Some(m), _) => {
                    args.extend([
                        "-video_size".into(),
                        format!("{}x{}", m.width, m.height),
                        "-i".into(),
                        format!("{display}+{},{}", m.x, m.y),
                    ]);
                }
                (None, _) => {
                    let names: Vec<&str> = monitors.iter().map(|m| m.name.as_str()).collect();
                    return Err(Error::not_found(if monitors.is_empty() {
                        "choosing a screen needs xrandr to find the monitors (screen 1 is the \
                         whole X screen)"
                            .to_owned()
                    } else {
                        format!("no such monitor; xrandr lists {}", names.join(", "))
                    }));
                }
            }
        }
        ScreenTarget::Pick => {
            return Err(Error::unsupported(
                "picking what to share needs the desktop's portal (Linux on Wayland)",
            ))
        }
    }
    if audio {
        // The monitor of the default output (PulseAudio, and PipeWire's
        // pulse server).
        args.extend(strings(&[
            "-f",
            "pulse",
            "-thread_queue_size",
            "64",
            "-i",
            "@DEFAULT_MONITOR@",
        ]));
    }
    Ok(ScreenInput {
        args,
        audio,
        notes: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITORS: &str = "Monitors: 2\n 0: +*eDP-1 1920/344x1080/194+0+0  eDP-1\n \
                            1: +HDMI-1 2560/597x1440/336+1920+0  HDMI-1\n";
    const TREE: &str = "\nxwininfo: Window id: 0x1e7 (the root window) (has no name)\n\n  \
        Root window id: 0x1e7 (the root window) (has no name)\n  Parent window id: 0x0 (none)\n     \
        2 children:\n     0x3a00003 \"Slides - Impress\": (\"libreoffice\" \"libreoffice\")  \
        1920x1080+0+0  +0+0\n     0x2800001 (has no name): ()  1x1+-1+-1  +-1+-1\n";

    fn env<'a>(
        os: &'a str,
        run: &'a dyn Fn(&str, &[&str]) -> Option<String>,
        var: &'a dyn Fn(&str) -> Option<String>,
    ) -> Env<'a> {
        Env {
            os,
            var,
            run,
            screens: &|| {
                let screen = |handle, first_adapter| Screen {
                    handle,
                    first_adapter,
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                };
                vec![screen(7, true), screen(8, true), screen(9, false)]
            },
            windows: &|| {
                let titles = ["Gmail", "Mail", "Untitled - Notepad", "Mail"];
                let window = |(i, title): (usize, &str)| Window {
                    handle: 100 + i,
                    title: title.into(),
                };
                titles.into_iter().enumerate().map(window).collect()
            },
            filter: &|_| false,
        }
    }

    fn x11_env(prog: &str, args: &[&str]) -> Option<String> {
        match (prog, args) {
            ("xrandr", ["--listmonitors"]) => Some(MONITORS.into()),
            ("xwininfo", ["-root", "-tree"]) => Some(TREE.into()),
            _ => None,
        }
    }

    fn no_run(_: &str, _: &[&str]) -> Option<String> {
        None
    }

    fn joined(i: &ScreenInput) -> String {
        i.args.join(" ")
    }

    #[test]
    fn macos_args() {
        let var = |_: &str| None;
        let e = env("macos", &no_run, &var);
        let i = ffmpeg_input(&e, &ScreenTarget::Display(1), 30, true).unwrap();
        assert_eq!(
            i.args,
            [
                "-f",
                "avfoundation",
                "-capture_cursor",
                "1",
                "-framerate",
                "30",
                "-i",
                "Capture screen 0:none"
            ]
        );
        assert!(!i.audio);
        assert_eq!(i.notes.len(), 1);
        let i = ffmpeg_input(&e, &ScreenTarget::Display(2), 60, false).unwrap();
        assert!(joined(&i).ends_with("-framerate 60 -i Capture screen 1:none"));
        assert!(i.notes.is_empty());
        assert!(ffmpeg_input(&e, &ScreenTarget::Window("x".into()), 30, true).is_err());
        assert!(ffmpeg_input(&e, &ScreenTarget::Pick, 30, true).is_err());
    }

    #[test]
    fn windows_args() {
        let var = |_: &str| None;
        let e = env("windows", &no_run, &var);
        let i = ffmpeg_input(&e, &ScreenTarget::Display(2), 30, true).unwrap();
        assert_eq!(
            joined(&i),
            "-f lavfi -i ddagrab=output_idx=1:framerate=30:draw_mouse=1,hwdownload,format=bgra"
        );
        assert!(!i.audio && i.notes.len() == 1);
        // A whole title is that window's, wherever else it occurs.
        let i = ffmpeg_input(&e, &ScreenTarget::Window("Mail".into()), 30, false).unwrap();
        assert!(joined(&i).ends_with("-i title=Mail"));
        // gdigrab gets the whole title of the window with that part.
        let i = ffmpeg_input(&e, &ScreenTarget::Window("notepad".into()), 30, false).unwrap();
        assert_eq!(
            i.args,
            [
                "-f",
                "gdigrab",
                "-framerate",
                "30",
                "-draw_mouse",
                "1",
                "-i",
                "title=Untitled - Notepad"
            ]
        );
        assert!(ffmpeg_input(&e, &ScreenTarget::Window("Paint".into()), 30, false).is_err());
        // By their handles, whatever they are called.
        let i = ffmpeg_input(&e, &ScreenTarget::WindowId(101), 30, false).unwrap();
        assert!(joined(&i).ends_with("-i title=Mail"));
        assert!(ffmpeg_input(&e, &ScreenTarget::WindowId(103), 30, false).is_err());
        assert!(ffmpeg_input(&e, &ScreenTarget::WindowId(99), 30, false).is_err());
        assert!(ffmpeg_input(&e, &ScreenTarget::Display(3), 30, false).is_err());
        // An ffmpeg that can captures what the graphics card draws, too.
        let e = Env {
            filter: &|name| name == "gfxcapture",
            ..e
        };
        let i = ffmpeg_input(&e, &ScreenTarget::Window("notepad".into()), 60, false).unwrap();
        assert_eq!(
            joined(&i),
            "-f lavfi -i gfxcapture=hwnd=102:max_framerate=60:resize_mode=scale_aspect,\
             hwdownload,format=bgra"
        );
        let i = ffmpeg_input(&e, &ScreenTarget::WindowId(103), 60, false).unwrap();
        assert!(joined(&i).contains("gfxcapture=hwnd=103:"));
        // ddagrab does not see the screens of other adapters.
        let i = ffmpeg_input(&e, &ScreenTarget::Display(2), 60, false).unwrap();
        assert!(joined(&i).contains("ddagrab=output_idx=1:"));
        let i = ffmpeg_input(&e, &ScreenTarget::Display(3), 60, false).unwrap();
        assert!(joined(&i).contains("gfxcapture=hmonitor=9:"));
    }

    #[test]
    fn x11_args() {
        let var = |k: &str| (k == "DISPLAY").then(|| ":1".to_owned());
        let e = env("linux", &x11_env, &var);
        let i = ffmpeg_input(&e, &ScreenTarget::Display(1), 30, true).unwrap();
        assert_eq!(
            joined(&i),
            "-f x11grab -framerate 30 -draw_mouse 1 -video_size 1920x1080 -i :1+0,0 \
             -f pulse -thread_queue_size 64 -i @DEFAULT_MONITOR@"
        );
        assert!(i.audio);
        let i = ffmpeg_input(&e, &ScreenTarget::Display(2), 30, false).unwrap();
        assert_eq!(
            joined(&i),
            "-f x11grab -framerate 30 -draw_mouse 1 -video_size 2560x1440 -i :1+1920,0"
        );
        assert!(ffmpeg_input(&e, &ScreenTarget::Display(3), 30, false)
            .unwrap_err()
            .to_string()
            .contains("eDP-1, HDMI-1"));
        let i = ffmpeg_input(&e, &ScreenTarget::Window("Impress".into()), 30, false).unwrap();
        assert_eq!(
            joined(&i),
            "-f x11grab -framerate 30 -draw_mouse 1 -window_id 0x3a00003 -i :1"
        );
        assert!(ffmpeg_input(&e, &ScreenTarget::Window("Keynote".into()), 30, false).is_err());

        // Without xrandr: the whole X screen for the first display only.
        let e = env("linux", &no_run, &var);
        let i = ffmpeg_input(&e, &ScreenTarget::Display(1), 30, false).unwrap();
        assert_eq!(joined(&i), "-f x11grab -framerate 30 -draw_mouse 1 -i :1");
        assert!(ffmpeg_input(&e, &ScreenTarget::Display(2), 30, false).is_err());

        // Wayland, or no display at all.
        let wl = |k: &str| match k {
            "DISPLAY" => Some(":0".to_owned()),
            "WAYLAND_DISPLAY" => Some("wayland-0".to_owned()),
            _ => None,
        };
        let e = env("linux", &x11_env, &wl);
        assert!(ffmpeg_input(&e, &ScreenTarget::Display(1), 30, false)
            .unwrap_err()
            .to_string()
            .contains("Wayland"));
        let none = |_: &str| None;
        let e = env("linux", &x11_env, &none);
        assert!(ffmpeg_input(&e, &ScreenTarget::Display(1), 30, false).is_err());
    }

    #[test]
    fn monitors_and_geometry() {
        let m = parse_monitors(MONITORS);
        assert_eq!(m.len(), 2);
        assert_eq!(
            m[0],
            Monitor {
                name: "eDP-1".into(),
                primary: true,
                width: 1920,
                height: 1080,
                x: 0,
                y: 0
            }
        );
        assert!(!m[1].primary);
        assert_eq!(
            parse_geometry("1280/1x1024/1+-1280+0"),
            Some((1280, 1024, -1280, 0))
        );
        assert_eq!(
            parse_geometry("1280/1x1024/1+0+-1024"),
            Some((1280, 1024, 0, -1024))
        );
        assert_eq!(parse_geometry("800/1x600/1-10+5"), Some((800, 600, -10, 5)));
        assert_eq!(parse_geometry("garbage"), None);
        assert!(parse_monitors("").is_empty());
        assert!(parse_monitors("Monitors: 1\n 0: broken\n").is_empty());
        assert_eq!(find_window(TREE, "Slides"), Some("0x3a00003".into()));
        assert_eq!(find_window(TREE, "nothing"), None);
        assert_eq!(find_window("", "x"), None);
    }

    #[test]
    fn other_systems() {
        let var = |_: &str| None;
        let e = env("haiku", &no_run, &var);
        assert!(ffmpeg_input(&e, &ScreenTarget::Display(1), 30, true).is_err());
    }
}
