//! The runtime behind the D-Bus calls of a program that is not async.

use std::sync::OnceLock;

use tokio::runtime::{Builder, Runtime};

use crate::error::{Error, Result};

/// The process's runtime for D-Bus. One for the whole process, never shut
/// down: ashpd keeps a process-wide D-Bus connection whose tasks live on the
/// runtime that first used it, so a runtime per capture left the second share
/// waiting forever on a dead connection.
pub fn runtime() -> Result<&'static Runtime> {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt);
    }
    let rt = Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("crabplay-dbus")
        .enable_all()
        .build()
        .map_err(|e| Error::io("D-Bus: tokio runtime", e))?;
    Ok(RUNTIME.get_or_init(|| rt))
}
