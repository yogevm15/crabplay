//! What is kept between runs in `~/.config/crabplay/gnome.ini` (next to the
//! pairings).

use std::path::PathBuf;

use gtk::glib;

const OPTIONS: &str = "Options";
const WINDOW: &str = "Window";

/// The resolutions to choose from: a box the picture is scaled to fit. The
/// names are in the file, too.
pub const SIZES: [(&str, (u32, u32)); 5] = [
    ("4K", (3840, 2160)),
    ("1440p", (2560, 1440)),
    ("1080p", (1920, 1080)),
    ("720p", (1280, 720)),
    ("540p", (960, 540)),
];
const AUTOMATIC: &str = "Automatic";

/// The frame rates to choose from.
pub const FPS: [u32; 4] = [30, 60, 120, 144];

/// The latencies to choose from, in milliseconds. 0 leaves it to the
/// receiver.
pub const LATENCIES: [u32; 5] = [0, 100, 250, 500, 1000];

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// The receiver used last.
    pub receiver: Option<String>,
    /// Receivers the user added by address.
    pub addresses: Vec<String>,
    /// One of [`SIZES`]; `None` leaves it to the input and the receiver.
    pub size: Option<(u32, u32)>,
    /// One of [`FPS`]; a receiver may take less.
    pub fps: u32,
    /// One of [`LATENCIES`].
    pub latency_ms: u32,
    pub sound: bool,
    /// Ask which screen to share every time.
    pub pick: bool,
    pub hardware_encoding: bool,
    pub window: (i32, i32),
    pub maximized: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            receiver: None,
            addresses: Vec::new(),
            size: None,
            fps: 60,
            latency_ms: 0,
            sound: true,
            pick: false,
            hardware_encoding: true,
            window: (460, 580),
            maximized: false,
        }
    }
}

fn file() -> PathBuf {
    glib::user_config_dir().join("crabplay/gnome.ini")
}

impl Settings {
    /// What [`save`](Settings::save) saved, the defaults without it.
    pub fn load() -> Settings {
        let keys = glib::KeyFile::new();
        // There is no file before the first change.
        let _ = keys.load_from_file(file(), glib::KeyFileFlags::NONE);
        Settings::from_keys(&keys)
    }

    pub fn save(&self) {
        let file = file();
        let saved = file
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                self.to_keys()
                    .save_to_file(&file)
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = saved {
            eprintln!("crabplay: cannot save {}: {e}", file.display());
        }
    }

    fn from_keys(keys: &glib::KeyFile) -> Settings {
        let default = Settings::default();
        let number = |key| u32::try_from(keys.integer(OPTIONS, key).ok()?).ok();
        let text = |key| keys.string(OPTIONS, key).ok().map(String::from);
        let switch = |key, default| keys.boolean(OPTIONS, key).unwrap_or(default);
        let length = |key| keys.integer(WINDOW, key).ok().filter(|n| *n > 0);
        let size = text("resolution");
        Settings {
            receiver: text("receiver"),
            addresses: text("addresses")
                .map(|list| list.split_whitespace().map(str::to_owned).collect())
                .unwrap_or_default(),
            size: SIZES
                .iter()
                .find(|(name, _)| Some(*name) == size.as_deref())
                .map(|(_, pixels)| *pixels),
            fps: number("fps")
                .filter(|fps| FPS.contains(fps))
                .unwrap_or(default.fps),
            // It used to be any number.
            latency_ms: number("latency-ms").map_or(default.latency_ms, nearest_latency),
            sound: switch("sound", default.sound),
            pick: switch("ask-what-to-share", default.pick),
            hardware_encoding: switch("hardware-encoding", default.hardware_encoding),
            window: (
                length("width").unwrap_or(default.window.0),
                length("height").unwrap_or(default.window.1),
            ),
            maximized: keys.boolean(WINDOW, "maximized").unwrap_or(false),
        }
    }

    fn to_keys(&self) -> glib::KeyFile {
        let keys = glib::KeyFile::new();
        if let Some(r) = &self.receiver {
            keys.set_string(OPTIONS, "receiver", r);
        }
        if !self.addresses.is_empty() {
            keys.set_string(OPTIONS, "addresses", &self.addresses.join(" "));
        }
        let size = SIZES.iter().find(|(_, pixels)| Some(*pixels) == self.size);
        keys.set_string(OPTIONS, "resolution", size.map_or(AUTOMATIC, |s| s.0));
        keys.set_integer(OPTIONS, "fps", self.fps as i32);
        keys.set_integer(OPTIONS, "latency-ms", self.latency_ms as i32);
        keys.set_boolean(OPTIONS, "sound", self.sound);
        keys.set_boolean(OPTIONS, "ask-what-to-share", self.pick);
        keys.set_boolean(OPTIONS, "hardware-encoding", self.hardware_encoding);
        keys.set_integer(WINDOW, "width", self.window.0);
        keys.set_integer(WINDOW, "height", self.window.1);
        keys.set_boolean(WINDOW, "maximized", self.maximized);
        keys
    }
}

/// The step for a latency that is not one; not automatic, unless it is 0.
fn nearest_latency(ms: u32) -> u32 {
    let steps = LATENCIES
        .into_iter()
        .filter(|step| (*step == 0) == (ms == 0));
    steps.min_by_key(|step| step.abs_diff(ms)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Settings {
        let keys = glib::KeyFile::new();
        keys.load_from_data(text, glib::KeyFileFlags::NONE).unwrap();
        Settings::from_keys(&keys)
    }

    #[test]
    fn survive_the_file() {
        let s = Settings {
            receiver: Some("Tom's TV; [2] = \"näh\"\n ".into()),
            addresses: vec!["192.168.1.20".into(), "[fe80::1]:7000".into()],
            size: Some((3840, 2160)),
            fps: 120,
            latency_ms: 250,
            sound: false,
            pick: true,
            hardware_encoding: false,
            window: (800, 600),
            maximized: true,
        };
        assert_eq!(parse(&s.to_keys().to_data()), s);
    }

    #[test]
    fn default_for_what_is_missing_or_broken() {
        assert_eq!(parse(""), Settings::default());
        let broken = "[Options]\nfps=fast\nlatency-ms=-5\nsound=maybe\nresolution=8K\n\
                      [Window]\nwidth=0\n";
        assert_eq!(parse(broken), Settings::default());
    }

    #[test]
    fn files_of_older_versions() {
        let s = parse(
            "[Options]\nreceiver=Bedroom\nfps=144\nresolution=1440p\nlatency-ms=180\n\
             sound=false\nask-what-to-share=true\nhardware-encoding=false\n",
        );
        let expected = Settings {
            receiver: Some("Bedroom".into()),
            size: Some((2560, 1440)),
            fps: 144,
            latency_ms: 250,
            sound: false,
            pick: true,
            hardware_encoding: false,
            ..Settings::default()
        };
        assert_eq!(s, expected);
        assert_eq!(nearest_latency(10), 100);
        assert_eq!(nearest_latency(0), 0);
    }
}
