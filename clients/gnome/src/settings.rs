//! The options the user chose, kept between runs in
//! `~/.config/crabplay/gnome.ini` (next to the pairings).

use std::path::PathBuf;

use gtk::glib;

use crate::choices::AUTOMATIC;

const GROUP: &str = "Options";

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// The receiver used last.
    pub receiver: Option<String>,
    /// What the user wants; a receiver may offer less.
    pub fps: u32,
    /// The label of a resolution, like `fps`.
    pub size: String,
    /// 0: automatic.
    pub latency_ms: u32,
    pub sound: bool,
    pub pick: bool,
    pub hardware_encoding: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            receiver: None,
            fps: 60,
            size: AUTOMATIC.to_owned(),
            latency_ms: 0,
            sound: true,
            pick: false,
            hardware_encoding: true,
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
        let number = |key, default| match keys.integer(GROUP, key) {
            Ok(n) => n.try_into().unwrap_or(default),
            Err(_) => default,
        };
        let text = |key| keys.string(GROUP, key).ok().map(String::from);
        let switch = |key, default| keys.boolean(GROUP, key).unwrap_or(default);
        Settings {
            receiver: text("receiver"),
            fps: number("fps", default.fps),
            size: text("resolution").unwrap_or(default.size),
            latency_ms: number("latency-ms", default.latency_ms),
            sound: switch("sound", default.sound),
            pick: switch("ask-what-to-share", default.pick),
            hardware_encoding: switch("hardware-encoding", default.hardware_encoding),
        }
    }

    fn to_keys(&self) -> glib::KeyFile {
        let keys = glib::KeyFile::new();
        if let Some(r) = &self.receiver {
            keys.set_string(GROUP, "receiver", r);
        }
        keys.set_integer(GROUP, "fps", self.fps as i32);
        keys.set_string(GROUP, "resolution", &self.size);
        keys.set_integer(GROUP, "latency-ms", self.latency_ms as i32);
        keys.set_boolean(GROUP, "sound", self.sound);
        keys.set_boolean(GROUP, "ask-what-to-share", self.pick);
        keys.set_boolean(GROUP, "hardware-encoding", self.hardware_encoding);
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survive_the_file() {
        let s = Settings {
            receiver: Some("Tom's TV; [2] = \"näh\"\n ".into()),
            fps: 120,
            size: "4K".into(),
            latency_ms: 250,
            sound: false,
            pick: true,
            hardware_encoding: false,
        };
        let keys = glib::KeyFile::new();
        let text = s.to_keys().to_data();
        keys.load_from_data(&text, glib::KeyFileFlags::NONE)
            .unwrap();
        assert_eq!(Settings::from_keys(&keys), s);
    }

    #[test]
    fn default_for_what_is_missing_or_broken() {
        let keys = glib::KeyFile::new();
        assert_eq!(Settings::from_keys(&keys), Settings::default());
        let text = "[Options]\nfps=fast\nlatency-ms=-5\nsound=maybe\n";
        keys.load_from_data(text, glib::KeyFileFlags::NONE).unwrap();
        assert_eq!(Settings::from_keys(&keys), Settings::default());
    }
}
