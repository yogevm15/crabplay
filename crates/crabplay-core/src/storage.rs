//! Where the AirPlay pairings are kept: one text item, written by
//! `airplay::credentials`.
//!
//! `cfg(target_os)` here only picks the platform's config directory.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};

/// The file in a directory storage.
const FILE_NAME: &str = "credentials.txt";

/// Overrides the config directory ([`Storage::cli`]).
pub const CONFIG_DIR_ENV: &str = "CRABPLAY_CONFIG_DIR";

enum Kind {
    /// `Err` when the directory could not be determined (the message says
    /// why).
    Dir(std::result::Result<PathBuf, String>),
    Memory(Mutex<Option<String>>),
}

/// Where pairings are kept. Cloning shares it.
#[derive(Clone)]
pub struct Storage(Arc<Kind>);

impl Storage {
    /// The config directory every crabplay client shares, so a receiver is
    /// paired once for all of them: `$CRABPLAY_CONFIG_DIR` if set, else
    /// `crabplay` in the platform's config directory. The default.
    pub fn cli() -> Storage {
        Storage(Arc::new(Kind::Dir(cli_dir().map_err(|e| e.to_string()))))
    }

    /// A directory of the program's choosing.
    pub fn dir(path: impl Into<PathBuf>) -> Storage {
        Storage(Arc::new(Kind::Dir(Ok(path.into()))))
    }

    /// Nothing on disk: pairings last as long as the storage.
    pub fn memory() -> Storage {
        Storage(Arc::new(Kind::Memory(Mutex::new(None))))
    }

    /// The file, for directory storages.
    pub(crate) fn file(&self) -> Option<PathBuf> {
        match &*self.0 {
            Kind::Dir(Ok(d)) => Some(d.join(FILE_NAME)),
            _ => None,
        }
    }

    /// Where it is, for messages.
    pub(crate) fn describe(&self) -> String {
        match (&*self.0, self.file()) {
            (_, Some(f)) => f.display().to_string(),
            (Kind::Dir(_), None) => format!("{FILE_NAME} (no directory)"),
            (Kind::Memory(_), None) => format!("{FILE_NAME} (in memory)"),
        }
    }

    /// The text, or `None` if nothing was saved yet.
    pub(crate) fn load(&self) -> Result<Option<String>> {
        match &*self.0 {
            Kind::Dir(dir) => {
                let dir = dir.as_ref().map_err(|e| Error::not_found(e.clone()))?;
                match std::fs::read_to_string(dir.join(FILE_NAME)) {
                    Ok(t) => Ok(Some(t)),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(Error::io(format!("storage: read {}", self.describe()), e)),
                }
            }
            Kind::Memory(m) => Ok(m.lock().unwrap_or_else(|e| e.into_inner()).clone()),
        }
    }

    pub(crate) fn save(&self, text: &str) -> Result<()> {
        match &*self.0 {
            Kind::Dir(dir) => {
                let dir = dir.as_ref().map_err(|e| Error::not_found(e.clone()))?;
                write_private(dir, FILE_NAME, text.as_bytes())
            }
            Kind::Memory(m) => {
                *m.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_owned());
                Ok(())
            }
        }
    }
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
    /// [`Storage::cli`].
    fn default() -> Storage {
        Storage::cli()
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
pub(crate) fn cli_dir() -> Result<PathBuf> {
    if let Some(dir) = env_path(CONFIG_DIR_ENV) {
        return Ok(dir);
    }
    // Unit tests never touch the user's real credentials; the hardware
    // tests (which set CRABPLAY_ATV) do on purpose.
    #[cfg(test)]
    if std::env::var_os("CRABPLAY_ATV").is_none() {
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
            assert_eq!(s.load().unwrap(), None);
            s.save("x").unwrap();
            assert_eq!(s.clone().load().unwrap().as_deref(), Some("x"));
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("credentials.txt")).unwrap(),
            "x"
        );
    }

    #[test]
    fn concurrent_saves_do_not_collide() {
        let s = Storage::dir(temp_dir("storage-concurrent"));
        std::thread::scope(|scope| {
            for t in 0..8 {
                let s = &s;
                scope.spawn(move || {
                    for _ in 0..10 {
                        s.save(&t.to_string().repeat(100)).unwrap();
                    }
                });
            }
        });
        // Whole, and written by one of them.
        let text = s.load().unwrap().unwrap();
        assert_eq!(text, text[..1].repeat(100));
    }

    #[test]
    fn tests_use_a_scratch_cli_dir() {
        let dir = cli_dir().unwrap();
        assert!(dir.starts_with(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target")));
    }
}
