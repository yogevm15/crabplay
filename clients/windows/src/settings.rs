//! What the user chose, kept between runs in `windows.txt` next to the
//! pairings: one `key=value` per line.

use std::path::PathBuf;

/// The choices of a drop-down: what it says and what that means.
pub type Choices<T> = &'static [(&'static str, T)];

/// A box the picture is scaled to fit. `None`: what the input and the
/// receiver make of it, at most 1080p.
pub const RESOLUTIONS: Choices<Option<(u32, u32)>> = &[
    ("Automatic", None),
    ("4K", Some((3840, 2160))),
    ("1440p", Some((2560, 1440))),
    ("1080p", Some((1920, 1080))),
    ("720p", Some((1280, 720))),
];

pub const FRAME_RATES: Choices<u32> = &[
    ("30 per second", 30),
    ("60 per second", 60),
    ("120 per second", 120),
];

/// Milliseconds. `None`: what works for the receiver.
pub const DELAYS: Choices<Option<u32>> = &[
    ("Automatic", None),
    ("Shortest", Some(80)),
    ("Long", Some(400)),
    ("Longest", Some(1000)),
];

/// The index of `value` in `choices` (a choice an older version saved may be
/// gone).
pub fn index_of<T: PartialEq>(choices: Choices<T>, value: &T) -> usize {
    choices.iter().position(|(_, v)| v == value).unwrap_or(0)
}

/// Where the window was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// The receiver used last.
    pub receiver: Option<String>,
    /// The receiver the user gave the address of.
    pub address: Option<String>,
    pub resolution: Option<(u32, u32)>,
    pub frame_rate: u32,
    pub delay: Option<u32>,
    pub sound: bool,
    pub hardware_encoding: bool,
    pub place: Option<Place>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            receiver: None,
            address: None,
            resolution: None,
            frame_rate: 60,
            delay: None,
            sound: true,
            hardware_encoding: true,
            place: None,
        }
    }
}

fn file() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    let dir = set("CRABPLAY_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| set("APPDATA").map(|dir| PathBuf::from(dir).join("crabplay")))?;
    Some(dir.join("windows.txt"))
}

impl Settings {
    /// What [`save`](Settings::save) saved, the defaults without it.
    pub fn load() -> Settings {
        let text = file().and_then(|f| std::fs::read_to_string(f).ok());
        Settings::parse(&text.unwrap_or_default())
    }

    pub fn save(&self) {
        let Some(file) = file() else { return };
        let saved = file
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&file, self.to_text()));
        if let Err(e) = saved {
            eprintln!("crabplay: cannot save {}: {e}", file.display());
        }
    }

    /// Lines that make no sense leave the default.
    fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for (key, value) in text.lines().filter_map(|l| l.split_once('=')) {
            match key {
                "receiver" => s.receiver = Some(value.to_owned()),
                "address" => s.address = Some(value.to_owned()),
                "resolution" => s.resolution = parse_size(value),
                "frame-rate" => s.frame_rate = value.parse().unwrap_or(s.frame_rate),
                "delay-ms" => s.delay = value.parse().ok(),
                "sound" => s.sound = value.parse().unwrap_or(s.sound),
                "hardware-encoding" => {
                    s.hardware_encoding = value.parse().unwrap_or(s.hardware_encoding);
                }
                "window" => s.place = parse_place(value),
                _ => {}
            }
        }
        s
    }

    fn to_text(&self) -> String {
        let mut text = String::new();
        let mut line = |key: &str, value: Option<String>| {
            if let Some(value) = value {
                // Names come from the network.
                let value = value.replace(['\n', '\r'], " ");
                text += &format!("{key}={value}\n");
            }
        };
        line("receiver", self.receiver.clone());
        line("address", self.address.clone());
        line(
            "resolution",
            self.resolution.map(|(w, h)| format!("{w}x{h}")),
        );
        line("frame-rate", Some(self.frame_rate.to_string()));
        line("delay-ms", self.delay.map(|d| d.to_string()));
        line("sound", Some(self.sound.to_string()));
        line(
            "hardware-encoding",
            Some(self.hardware_encoding.to_string()),
        );
        line(
            "window",
            self.place.map(|p| {
                let state = if p.maximized { "maximized" } else { "normal" };
                format!("{} {} {} {} {state}", p.x, p.y, p.width, p.height)
            }),
        );
        text
    }
}

fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

fn parse_place(text: &str) -> Option<Place> {
    let parts: Vec<&str> = text.split(' ').collect();
    let [x, y, width, height, state] = parts[..] else {
        return None;
    };
    let place = Place {
        x: x.parse().ok()?,
        y: y.parse().ok()?,
        width: width.parse().ok()?,
        height: height.parse().ok()?,
        maximized: state == "maximized",
    };
    let sane = place.width > 0
        && place.height > 0
        && place.x.checked_add(place.width).is_some()
        && place.y.checked_add(place.height).is_some();
    sane.then_some(place)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survive_the_file() {
        let s = Settings {
            receiver: Some("Tom's TV = näh".into()),
            address: Some("192.168.1.20:7000".into()),
            resolution: Some((1280, 720)),
            frame_rate: 30,
            delay: Some(400),
            sound: false,
            hardware_encoding: false,
            place: Some(Place {
                x: -1200,
                y: 40,
                width: 600,
                height: 800,
                maximized: true,
            }),
        };
        assert_eq!(Settings::parse(&s.to_text()), s);
        let default = Settings::default();
        assert_eq!(Settings::parse(&default.to_text()), default);
    }

    #[test]
    fn default_for_what_is_missing_or_broken() {
        assert_eq!(Settings::parse(""), Settings::default());
        let text = "frame-rate=fast\nresolution=big\ndelay-ms=-5\nsound=maybe\nwindow=1 2\nx\n";
        assert_eq!(Settings::parse(text), Settings::default());
        // The window library refuses these.
        for bad in ["0 0 0 10 normal", "2147483647 0 10 10 normal"] {
            assert_eq!(parse_place(bad), None);
        }
    }

    #[test]
    fn a_name_cannot_add_lines() {
        let s = Settings {
            receiver: Some("TV\nsound=false".into()),
            ..Settings::default()
        };
        assert!(Settings::parse(&s.to_text()).sound);
    }

    #[test]
    fn unknown_choices_show_the_first() {
        assert_eq!(index_of(DELAYS, &Some(400)), 2);
        assert_eq!(index_of(DELAYS, &Some(123)), 0);
    }
}
