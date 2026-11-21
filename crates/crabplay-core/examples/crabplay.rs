//! A small command-line front end for the core, for testing:
//!
//! ```text
//! cargo run --release --example crabplay -- discover
//! cargo run --release --example crabplay -- video FILE --to "Living Room"
//! cargo run --release --example crabplay -- audio FILE --to "Living Room"
//! cargo run --release --example crabplay -- screen --to "Living Room" [--pick]
//! ```
//!
//! Runs until the input ends or Ctrl-C.

use std::time::Duration;

use crabplay_core::{Event, Options, ScreenSource};

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> crabplay_core::Result<()> {
    // AIRPLAY_LOG=debug|info|trace: the core's log on stderr.
    if let Some(level) = std::env::var("AIRPLAY_LOG")
        .ok()
        .and_then(|l| crabplay_core::log::Level::from_wire(&l))
    {
        let t0 = std::time::Instant::now();
        let _ = crabplay_core::log::set_logger(level, move |r| {
            eprintln!(
                "{:8.3} {} {}",
                t0.elapsed().as_secs_f64(),
                r.module,
                r.message
            )
        });
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    let to = args
        .iter()
        .position(|a| a == "--to")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let file = args.get(1).filter(|a| !a.starts_with("--")).cloned();
    if cmd == "discover" {
        for d in crabplay_core::discover(Duration::from_secs(3))? {
            println!("{}", d.name);
        }
        return Ok(());
    }
    let to = to.ok_or_else(|| crabplay_core::Error::usage("--to NAME is required"))?;
    let options = Options::new()
        .to(to)
        .on_event(|e| match e {
            Event::Stats(s) => eprintln!("{s:?}"),
            Event::End(e) => eprintln!("ended: {e:?}"),
            Event::Error(e) => eprintln!("error: {e:?}"),
            _ => {}
        })
        .on_pin(|req| {
            eprint!("PIN shown on {}: ", req.name);
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).ok()?;
            Some(line.trim().to_owned())
        });
    let session = match (cmd, file) {
        ("video", Some(f)) => crabplay_core::play(crabplay_core::Input::path(f), options)?,
        ("audio", Some(f)) => crabplay_core::play_audio(f, options)?,
        ("screen-twice", _) => {
            // Reproduces "a second share in the same process fails".
            for round in 1..=2 {
                eprintln!("--- share {round}");
                let s = crabplay_core::screen(ScreenSource::Main, options.clone())?;
                std::thread::sleep(std::time::Duration::from_secs(6));
                let end = s.stop()?;
                eprintln!("--- share {round} ended: {:?}", end.reason);
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            return Ok(());
        }
        ("screen", _) => {
            let source = if args.iter().any(|a| a == "--pick") {
                ScreenSource::Pick
            } else {
                ScreenSource::Main
            };
            crabplay_core::screen(source, options)?
        }
        _ => {
            eprintln!("usage: airplay discover | video FILE --to NAME | audio FILE --to NAME | screen --to NAME [--pick]");
            return Ok(());
        }
    };
    eprintln!("streaming; Ctrl-C to stop");
    let stopper = session.stopper();
    crabplay_core::signals::stop_on_signal(stopper);
    let end = session.wait()?;
    eprintln!("done: {end:?}");
    Ok(())
}
