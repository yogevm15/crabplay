//! Ctrl-C and SIGTERM as a stop request, so the receiver gets its TEARDOWN
//! and leaves mirroring mode instead of the process dying mid-stream.
//!
//! std cannot change how a process reacts to Ctrl-C, so this calls the C
//! runtime std links anyway (no crate):
//!
//! - unix: `signal(SIGINT/SIGTERM)`; the handler only stores into an
//!   atomic (async-signal-safe); a second signal calls `_exit(130)`.
//! - windows: `SetConsoleCtrlHandler`; the first Ctrl-C is handled, the
//!   second falls through to the default handler, which ends the process.

use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);

/// Installs the handler. If the platform refuses, Ctrl-C ends the process
/// as usual.
pub fn install() {
    sys::install();
}

/// Lets Ctrl-C end the process again.
pub fn uninstall() {
    sys::uninstall();
}

/// Whether Ctrl-C or SIGTERM came since [`install`].
pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

/// Records a signal; false when one came before (exit at once).
fn first_signal() -> bool {
    !REQUESTED.swap(true, Ordering::SeqCst)
}

#[cfg(unix)]
mod sys {
    // POSIX signal numbers; identical on every unix we build for.
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    const SIG_DFL: usize = 0;

    extern "C" {
        // `sighandler_t signal(int, sighandler_t)`; a handler is a
        // pointer-sized function address.
        fn signal(signum: i32, handler: usize) -> usize;
        fn _exit(status: i32) -> !;
    }

    extern "C" fn on_signal(_signum: i32) {
        if !super::first_signal() {
            // SAFETY: `_exit` is async-signal-safe and takes any status.
            unsafe { _exit(130) }
        }
    }

    fn handle_with(handler: usize) {
        // SAFETY: `signal` is the C library's; `handler` is SIG_DFL or
        // `on_signal`, which has the `void (*)(int)` ABI it expects and
        // only touches an atomic.
        unsafe {
            signal(SIGINT, handler);
            signal(SIGTERM, handler);
        }
    }

    pub fn install() {
        handle_with(on_signal as extern "C" fn(i32) as usize);
    }

    pub fn uninstall() {
        handle_with(SIG_DFL);
    }
}

#[cfg(windows)]
mod sys {
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;

    type HandlerRoutine = unsafe extern "system" fn(u32) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<HandlerRoutine>, add: i32) -> i32;
    }

    unsafe extern "system" fn on_ctrl(event: u32) -> i32 {
        match event {
            CTRL_C_EVENT | CTRL_BREAK_EVENT => super::first_signal() as i32,
            _ => 0,
        }
    }

    pub fn install() {
        // SAFETY: `on_ctrl` has the PHANDLER_ROUTINE ABI and only touches
        // an atomic; adding a handler has no other preconditions.
        unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
    }

    pub fn uninstall() {
        // SAFETY: as above; removing a handler that is not there is an error
        // and nothing more.
        unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 0) };
    }
}

#[cfg(not(any(unix, windows)))]
mod sys {
    pub fn install() {}

    pub fn uninstall() {}
}
