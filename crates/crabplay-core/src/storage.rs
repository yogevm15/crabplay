//! Where text items are kept: the AirPlay pairings, written by
//! `airplay::credentials`, and what is known about receivers ([`Memory`]).
//!
//! `cfg(target_os)` here only picks the platform's config directory.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::error::{Error, Result};

/// Overrides the config directory ([`Storage::default`]).
pub const CONFIG_DIR_ENV: &str = "CRABPLAY_CONFIG_DIR";

enum Kind {
    /// `Err` when the directory could not be determined (the message says
    /// why).
    Dir(std::result::Result<PathBuf, String>),
    /// By file name.
    Memory(Mutex<BTreeMap<&'static str, String>>),
}

/// Where pairings are kept, and what was learned about receivers. Cloning
/// shares it.
#[derive(Clone)]
pub struct Storage(Arc<Kind>);

impl Storage {
    /// A directory of the program's choosing.
    pub fn dir(path: impl Into<PathBuf>) -> Storage {
        Storage(Arc::new(Kind::Dir(Ok(path.into()))))
    }

    /// Nothing on disk: pairings last as long as the storage.
    pub fn memory() -> Storage {
        Storage(Arc::new(Kind::Memory(Mutex::default())))
    }

    /// The file `name`, for directory storages.
    pub(crate) fn file(&self, name: &str) -> Option<PathBuf> {
        match &*self.0 {
            Kind::Dir(Ok(d)) => Some(d.join(name)),
            _ => None,
        }
    }

    /// Where `name` is, for messages.
    pub(crate) fn describe(&self, name: &str) -> String {
        match (&*self.0, self.file(name)) {
            (_, Some(f)) => f.display().to_string(),
            (Kind::Dir(_), None) => format!("{name} (no directory)"),
            (Kind::Memory(_), None) => format!("{name} (in memory)"),
        }
    }

    /// The text of `name`, or `None` if nothing was saved yet.
    pub(crate) fn load(&self, name: &str) -> Result<Option<String>> {
        match &*self.0 {
            Kind::Dir(dir) => {
                let dir = dir.as_ref().map_err(|e| Error::not_found(e.clone()))?;
                match std::fs::read_to_string(dir.join(name)) {
                    Ok(t) => Ok(Some(t)),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(Error::io(
                        format!("storage: read {}", self.describe(name)),
                        e,
                    )),
                }
            }
            Kind::Memory(m) => Ok(lock(m).get(name).cloned()),
        }
    }

    pub(crate) fn save(&self, name: &'static str, text: &str) -> Result<()> {
        match &*self.0 {
            Kind::Dir(dir) => {
                let dir = dir.as_ref().map_err(|e| Error::not_found(e.clone()))?;
                write_private(dir, name, text.as_bytes())
            }
            Kind::Memory(m) => {
                lock(m).insert(name, text.to_owned());
                Ok(())
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Values are single-line: control characters become spaces and the value
/// is trimmed, so a hostile name from the network cannot inject keys.
pub(crate) fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &*self.0 {
            Kind::Dir(Ok(d)) => f.debug_tuple("Storage::dir").field(d).finish(),
            Kind::Dir(Err(e)) => f.debug_tuple("Storage::dir").field(e).finish(),
            Kind::Memory(_) => f.write_str("Storage::memory"),
        }
    }
}

impl Default for Storage {
    /// The config directory all programs built on crabplay share, so a
    /// receiver is paired once for all of them: `$CRABPLAY_CONFIG_DIR` if
    /// set, else `crabplay` in the platform's config directory.
    fn default() -> Storage {
        Storage(Arc::new(Kind::Dir(config_dir().map_err(|e| e.to_string()))))
    }
}

// ---------------------------------------------------------------------------
// What is known about receivers

const RECEIVERS: &str = "receivers.txt";

/// Of how many ids something is remembered: 200 receivers with four each.
const MAX_IDS: usize = 800;

/// Held while the memory is read, changed and written back, so that threads
/// do not undo each other's changes.
static UPDATE: Mutex<()> = Mutex::new(());

/// What the user chose for a receiver, and what turned out to work with it:
/// in `receivers.txt`, one line `<id> TAB <key> TAB <value>` each, the newest
/// last. A receiver has a line for each of its ids, so that any of them finds
/// it when it has lost the others. Without a value it is forgotten: the lines
/// of ids that were not there then do not count. Lines with keys of a later
/// version are kept.
#[derive(Debug, Default)]
pub(crate) struct Memory(Vec<Entry>);

#[derive(Debug)]
struct Entry {
    /// One of the receiver's ids (`net::receiver`).
    id: String,
    key: String,
    value: String,
}

impl Memory {
    /// What is known now; nothing if it cannot be read.
    pub fn load(storage: &Storage) -> Memory {
        Memory::read(storage).unwrap_or_else(|e| {
            debug!("{e}");
            Memory::default()
        })
    }

    fn read(storage: &Storage) -> Result<Memory> {
        let text = storage.load(RECEIVERS)?.unwrap_or_default();
        let entry = |line: &str| {
            let mut parts = line.splitn(3, '\t').map(str::to_owned);
            Some(Entry {
                id: parts.next()?,
                key: parts.next()?,
                value: parts.next()?,
            })
        };
        Ok(Memory(text.lines().filter_map(entry).collect()))
    }

    /// The value for the receiver with these ids.
    pub fn get(&self, ids: &[String], key: &str) -> Option<&str> {
        let ids: Vec<String> = ids.iter().map(|id| clean(id)).collect();
        let mut newest_first = self.0.iter().rev();
        let entry = newest_first.find(|e| e.key == key && ids.contains(&e.id))?;
        Some(entry.value.as_str()).filter(|value| !value.is_empty())
    }

    /// Remembers `value` for the receiver with these ids; `None`: forgets it.
    pub fn set(storage: &Storage, ids: &[String], key: &str, value: Option<&str>) -> Result<()> {
        let _lock = lock(&UPDATE);
        let mut entries = Memory::read(storage)?.0;
        let ids: Vec<String> = ids.iter().map(|id| clean(id)).collect();
        entries.retain(|e| e.key != key || !ids.contains(&e.id));
        entries.extend(ids.into_iter().map(|id| Entry {
            id,
            key: key.to_owned(),
            value: clean(value.unwrap_or_default()),
        }));
        let mut newest: HashSet<&str> = HashSet::new();
        for e in entries.iter().rev() {
            if newest.len() < MAX_IDS {
                newest.insert(&e.id);
            }
        }
        let text: String = entries
            .iter()
            .filter(|e| newest.contains(&*e.id))
            .map(|e| format!("{}\t{}\t{}\n", e.id, e.key, e.value))
            .collect();
        storage.save(RECEIVERS, &text)
    }
}

// ---------------------------------------------------------------------------
// Directories

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `$CRABPLAY_CONFIG_DIR`, else `crabplay` in `$XDG_CONFIG_HOME` (or
/// `~/.config`) on unix, `~/Library/Application Support` on macOS and
/// `%APPDATA%` on Windows.
pub(crate) fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = env_path(CONFIG_DIR_ENV) {
        return Ok(dir);
    }
    // Unit tests never touch the user's real credentials; the hardware
    // tests (which set CRABPLAY_TEST_RECEIVER) do on purpose.
    #[cfg(test)]
    if std::env::var_os("CRABPLAY_TEST_RECEIVER").is_none() {
        return Ok(PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("config-{}", std::process::id())));
    }
    platform_config_dir()
        .map(|d| d.join("crabplay"))
        .ok_or_else(|| Error::not_found("storage: cannot determine the config directory"))
}

#[cfg(target_os = "macos")]
fn platform_config_dir() -> Option<PathBuf> {
    env_path("HOME").map(|h| h.join("Library").join("Application Support"))
}

#[cfg(target_os = "windows")]
fn platform_config_dir() -> Option<PathBuf> {
    env_path("APPDATA")
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_config_dir() -> Option<PathBuf> {
    env_path("XDG_CONFIG_HOME")
        .filter(|p| p.is_absolute())
        .or_else(|| env_path("HOME").map(|h| h.join(".config")))
}

/// Writes `dir/name` through a temporary file and a rename, with mode 0600
/// on unix.
fn write_private(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    use std::io::Write;
    // Unique per write: two threads must not share a temporary file.
    static WRITES: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(dir)
        .map_err(|e| Error::io(format!("storage: create {}", dir.display()), e))?;
    let path = dir.join(name);
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    let ctx = |what: &str| format!("storage: {what} {}", tmp.display());
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = (|| {
        let mut f = opts.open(&tmp).map_err(|e| Error::io(ctx("create"), e))?;
        f.write_all(data).map_err(|e| Error::io(ctx("write"), e))?;
        f.sync_all().map_err(|e| Error::io(ctx("sync"), e))?;
        drop(f);
        std::fs::rename(&tmp, &path)
            .map_err(|e| Error::io(format!("storage: rename to {}", path.display()), e))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fresh directory under `target/test-tmp`.
    pub(crate) fn temp_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dir_and_memory() {
        let dir = temp_dir("storage-dir");
        for s in [Storage::dir(&dir), Storage::memory()] {
            assert_eq!(s.load("a.txt").unwrap(), None);
            s.save("a.txt", "x").unwrap();
            assert_eq!(s.clone().load("a.txt").unwrap().as_deref(), Some("x"));
            assert_eq!(s.load("b.txt").unwrap(), None);
        }
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "x");
    }

    #[test]
    fn concurrent_saves_do_not_collide() {
        let s = Storage::dir(temp_dir("storage-concurrent"));
        std::thread::scope(|scope| {
            for t in 0..8 {
                let s = &s;
                scope.spawn(move || {
                    for _ in 0..10 {
                        s.save("a.txt", &t.to_string().repeat(100)).unwrap();
                    }
                });
            }
        });
        // Whole, and written by one of them.
        let text = s.load("a.txt").unwrap().unwrap();
        assert_eq!(text, text[..1].repeat(100));
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn a_receiver_is_remembered_by_all_its_ids() {
        let s = Storage::memory();
        let cast = ids(&["cast:1"]);
        Memory::set(&s, &cast, "protocol", Some("cast")).unwrap();
        // Later it turns out to speak AirPlay as well.
        let both = ids(&["airplay:TV", "cast:1"]);
        assert_eq!(Memory::load(&s).get(&both, "protocol"), Some("cast"));
        Memory::set(&s, &both, "protocol", Some("airplay")).unwrap();
        assert_eq!(Memory::load(&s).get(&both, "protocol"), Some("airplay"));
        assert_eq!(Memory::load(&s).get(&both, "delay"), None);
        // AirPlay is switched off, or the receiver was renamed.
        for later in [&cast, &ids(&["airplay:Den", "cast:1"])] {
            assert_eq!(Memory::load(&s).get(later, "protocol"), Some("airplay"));
        }

        // What was chosen last counts, also if not all of its ids were there.
        for (value, expected) in [(Some("dlna"), Some("dlna")), (None, None)] {
            Memory::set(&s, &both, "protocol", Some("airplay")).unwrap();
            Memory::set(&s, &cast, "protocol", value).unwrap();
            assert_eq!(Memory::load(&s).get(&both, "protocol"), expected);
        }
    }

    #[test]
    fn the_memory_keeps_what_it_does_not_know() {
        let s = Storage::memory();
        let later = "cast:1\tfrom.later\ta\tb\n";
        s.save(RECEIVERS, &format!("{later}no value\n")).unwrap();
        let hostile = ids(&["cast:2\tprotocol\tdlna\ncast:1"]);
        Memory::set(&s, &hostile, "protocol", Some("cast")).unwrap();
        let text = s.load(RECEIVERS).unwrap().unwrap();
        assert_eq!(
            text,
            format!("{later}cast:2 protocol dlna cast:1\tprotocol\tcast\n")
        );
        assert_eq!(Memory::load(&s).get(&hostile, "protocol"), Some("cast"));
        assert_eq!(Memory::load(&s).get(&ids(&["cast:1"]), "protocol"), None);
    }

    #[test]
    fn the_memory_does_not_grow_for_ever() {
        let s = Storage::memory();
        for i in 0..MAX_IDS + 2 {
            Memory::set(&s, &ids(&[&i.to_string()]), "a", Some("1")).unwrap();
            // Always the newest.
            Memory::set(&s, &ids(&["0"]), "a", Some("1")).unwrap();
        }
        let memory = Memory::load(&s);
        assert_eq!(memory.0.len(), MAX_IDS);
        assert_eq!(memory.get(&ids(&["0"]), "a"), Some("1"));
        assert_eq!(memory.get(&ids(&["1"]), "a"), None);
    }

    #[test]
    fn tests_use_a_scratch_config_dir() {
        let dir = config_dir().unwrap();
        assert!(dir.starts_with(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target")));
    }
}
