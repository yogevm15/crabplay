//! What the user chose, kept between runs in `windows.txt` next to the
//! pairings: one `key=value` per line.

use std::path::PathBuf;

use crate::text::Texts;

/// The choices of a drop-down: what it says and what that means.
pub type Choices<T> = &'static [(fn(&Texts) -> &'static str, T)];

/// A box the picture is scaled to fit. `None`: what the input and the
/// receiver make of it, at most 1080p.
pub const RESOLUTIONS: Choices<Option<(u32, u32)>> = &[
    (|t| t.automatic, None),
    (|_| "4K", Some((3840, 2160))),
    (|_| "1440p", Some((2560, 1440))),
    (|_| "1080p", Some((1920, 1080))),
    (|_| "720p", Some((1280, 720))),
];

pub const FRAME_RATES: Choices<u32> =
    &[(|_| "30 fps", 30), (|_| "60 fps", 60), (|_| "120 fps", 120)];

/// Milliseconds. `None`: what works for the receiver, which can be 750, so the
/// long ones are longer.
pub const DELAYS: Choices<Option<u32>> = &[
    (|t| t.automatic, None),
    (|t| t.delay_short, Some(100)),
    (|t| t.delay_long, Some(1000)),
    (|t| t.delay_very_long, Some(2000)),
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

/// A receiver the user gave the address of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    /// An IP address, with a port or without.
    pub address: String,
    /// Once it is known.
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// What the receiver used last was known by, its
    /// [id](crate::receiver::Receiver::id) first.
    pub receiver: Vec<String>,
    pub added: Vec<Added>,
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
            receiver: Vec::new(),
            added: Vec::new(),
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
                "receiver" => s.receiver.push(value.to_owned()),
                "address" => s.added.push(match value.split_once(' ') {
                    Some((address, name)) => Added {
                        address: address.to_owned(),
                        name: Some(name.to_owned()),
                    },
                    None => Added {
                        address: value.to_owned(),
                        name: None,
                    },
                }),
                "resolution" => s.resolution = parse_size(value),
                "frame-rate" => s.frame_rate = value.parse().unwrap_or(s.frame_rate),
                // Older versions had others, shorter than some receivers need.
                "delay-ms" => {
                    let known = |ms: &u32| DELAYS.iter().any(|(_, d)| *d == Some(*ms));
                    s.delay = value.parse().ok().filter(known);
                }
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
        for id in &self.receiver {
            line("receiver", Some(id.clone()));
        }
        for a in &self.added {
            let name = a.name.iter().map(String::as_str);
            let parts: Vec<&str> = [a.address.as_str()].into_iter().chain(name).collect();
            line("address", Some(parts.join(" ")));
        }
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
            receiver: vec!["Tom's TV = näh".into(), "cast:12".into()],
            added: vec![
                Added {
                    address: "192.168.1.20:7000".into(),
                    name: Some("The big TV".into()),
                },
                Added {
                    address: "fe80::1".into(),
                    name: None,
                },
            ],
            resolution: Some((1280, 720)),
            frame_rate: 30,
            delay: Some(1000),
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
        // A choice that is gone.
        assert_eq!(Settings::parse("delay-ms=400").delay, None);
        // The window library refuses these.
        for bad in ["0 0 0 10 normal", "2147483647 0 10 10 normal"] {
            assert_eq!(parse_place(bad), None);
        }
    }

    #[test]
    fn a_name_cannot_add_lines() {
        let s = Settings {
            receiver: vec!["TV\nsound=false".into()],
            ..Settings::default()
        };
        assert!(Settings::parse(&s.to_text()).sound);
    }

    #[test]
    fn unknown_choices_show_the_first() {
        assert_eq!(index_of(DELAYS, &Some(1000)), 2);
        assert_eq!(index_of(DELAYS, &Some(123)), 0);
    }
}
