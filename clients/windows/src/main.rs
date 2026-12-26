#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    crabplay_windows::app::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This is CrabPlay for Windows. Elsewhere, use one of the other apps.");
    std::process::exit(1);
}
