//! Prints what a continuous [`crabplay_core::Discovery`] sees, every second.
use std::time::Duration;

fn main() -> crabplay_core::Result<()> {
    let d = crabplay_core::Discovery::start(&crabplay_core::Options::new())?;
    for i in 0..12 {
        std::thread::sleep(Duration::from_secs(1));
        let names: Vec<String> = d
            .devices()
            .into_iter()
            .map(|d| format!("{} (airplay: {})", d.name, d.airplay.is_some()))
            .collect();
        println!("{i}s: {names:?}");
    }
    Ok(())
}
