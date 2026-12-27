//! `crabplay`: play video and audio files to a receiver from the command
//! line. A thin front end on `crabplay-core`.

mod signals;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crabplay_client::RateMeter;
use crabplay_core::events::ReceiverState;
use crabplay_core::{
    Device, Event, Kind, Need, Options, PlayState, Playback, Protocol, Session, Stopper,
};

const USAGE: &str = "\
Usage: crabplay <command> [options]

Commands:
  discover                 List the receivers on the network
  pair <receiver>          Pair with a receiver that shows a PIN
  unpair <receiver>        Forget the pairing with a receiver
  video <file|url>         Play a video (anything ffmpeg plays)
  audio <file|url>         Play audio (shown on the TV as a title card)

Options:
  --to <receiver>          Receiver name (or part of it) or address;
                           optional when only one receiver is found
  --fps <n>                Frame rate (the receiver may lower it)
  --size <WxH>             Largest picture sent (the receiver may lower it)
  --latency <ms>           Playout delay (0 requests the minimum; default: automatic)
  --no-audio               Send video only
  --pin <pin>              pair: the PIN, without asking
  --timeout <s>            discover: how long to look (default 3)
  -v, --verbose            Log what happens (-vv: everything)
  -h, --help               Show this help

Ctrl-C stops (a second Ctrl-C exits at once).";

fn main() -> ExitCode {
    let args = match Args::parse(std::env::args().skip(1)) {
        Ok(Some(a)) => a,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("crabplay: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if args.verbose > 0 {
        let level = if args.verbose > 1 {
            crabplay_core::log::Level::Trace
        } else {
            crabplay_core::log::Level::Debug
        };
        let t0 = Instant::now();
        let _ = crabplay_core::log::set_logger(level, move |r| {
            eprintln!(
                "{:8.3} {} {}",
                t0.elapsed().as_secs_f64(),
                r.module,
                r.message
            )
        });
    }
    match run(args) {
        Ok(()) if signals::requested() => ExitCode::from(130),
        Ok(()) => ExitCode::SUCCESS,
        // Ctrl-C while it connected.
        Err(e) if e.code() == Some("stopped") => ExitCode::from(130),
        Err(e) => {
            eprintln!("crabplay: {e}");
            ExitCode::FAILURE
        }
    }
}

/// What to do.
enum Command {
    Discover,
    Pair(String),
    Unpair(String),
    Video(PathBuf),
    Audio(PathBuf),
}

struct Args {
    command: Command,
    to: Option<String>,
    fps: Option<u32>,
    size: Option<(u32, u32)>,
    latency: Option<Duration>,
    no_audio: bool,
    pin: Option<String>,
    timeout: Duration,
    verbose: u8,
}

impl Args {
    /// `Ok(None)`: help was asked for.
    fn parse(args: impl Iterator<Item = String>) -> Result<Option<Args>, String> {
        let mut args = args;
        let mut positional = Vec::new();
        let mut a = Args {
            command: Command::Discover,
            to: None,
            fps: None,
            size: None,
            latency: None,
            no_audio: false,
            pin: None,
            timeout: Duration::from_secs(3),
            verbose: 0,
        };
        while let Some(arg) = args.next() {
            let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
            match arg.as_str() {
                "-h" | "--help" => return Ok(None),
                "-v" | "--verbose" => a.verbose = a.verbose.saturating_add(1),
                "-vv" => a.verbose = a.verbose.saturating_add(2),
                "--to" => a.to = Some(value("--to")?),
                "--fps" => a.fps = Some(number(&value("--fps")?)?),
                "--size" => a.size = Some(size(&value("--size")?)?),
                "--latency" => {
                    a.latency =
                        Some(Duration::from_millis(value("--latency")?.parse().map_err(
                            |_| "--latency needs a non-negative millisecond count",
                        )?))
                }
                "--no-audio" => a.no_audio = true,
                "--pin" => a.pin = Some(value("--pin")?),
                "--timeout" => {
                    a.timeout = Duration::from_secs(number(&value("--timeout")?)?.into())
                }
                s if s.starts_with('-') && s.len() > 1 => {
                    return Err(format!("unknown option {s}"))
                }
                _ => positional.push(arg),
            }
        }
        let mut positional = positional.into_iter();
        let command = positional.next().ok_or("no command given")?;
        let mut operand = |what: &str| {
            positional
                .next()
                .ok_or_else(|| format!("{command} needs {what}"))
        };
        a.command = match command.as_str() {
            "discover" => Command::Discover,
            "pair" => Command::Pair(operand("a receiver")?),
            "unpair" => Command::Unpair(operand("a receiver")?),
            "video" => Command::Video(operand("a file")?.into()),
            "audio" => Command::Audio(operand("a file")?.into()),
            "help" => return Ok(None),
            c => return Err(format!("unknown command {c:?}")),
        };
        if let Some(extra) = positional.next() {
            return Err(format!("unexpected argument {extra:?}"));
        }
        Ok(Some(a))
    }
}

fn number(s: &str) -> Result<u32, String> {
    s.parse()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| format!("{s:?} is not a positive number"))
}

/// `WxH`, e.g. `1920x1080`.
fn size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("{s:?} is not WxH"))?;
    Ok((number(w)?, number(h)?))
}

fn run(args: Args) -> crabplay_core::Result<()> {
    match args.command {
        Command::Discover => discover(args.timeout),
        Command::Pair(ref target) => {
            let pin = args.pin.clone();
            let paired = crabplay_core::pair(target, move |req| {
                pin.clone().or_else(|| ask_pin(&req.name))
            })?;
            println!("Paired with {}", paired.name);
            Ok(())
        }
        Command::Unpair(ref target) => {
            for u in crabplay_core::unpair(target, &Options::new())? {
                println!("Forgot {}", u.name);
            }
            Ok(())
        }
        Command::Video(ref path) => {
            let options = session_options(&args)?;
            stream(options, |o| {
                crabplay_core::play(crabplay_core::Input::path(path), o)
            })
        }
        Command::Audio(ref path) => {
            let options = session_options(&args)?;
            stream(options, |o| crabplay_core::play_audio(path, o))
        }
    }
}

fn discover(timeout: Duration) -> crabplay_core::Result<()> {
    let devices = receivers(timeout)?;
    if devices.is_empty() {
        println!("No receivers found");
    }
    for d in devices {
        let mut notes = Vec::new();
        if let Some(model) = &d.model {
            notes.push(model.clone());
        }
        let protocols = [
            Protocol::AirPlay,
            Protocol::Cast,
            Protocol::Miracast,
            Protocol::Dlna,
        ];
        let spoken = protocols.into_iter().filter(|p| d.has(*p));
        notes.extend(spoken.map(|p| p.to_string()));
        if d.paired() == Some(true) {
            notes.push("paired".into());
        } else if d.needs(Kind::Video) == Some(Need::Pin) {
            notes.push("needs pairing".into());
        }
        if let Some(ip) = d.addresses.first() {
            notes.push(ip.to_string());
        }
        println!("{}  ({})", d.name, notes.join(", "));
    }
    Ok(())
}

fn receivers(timeout: Duration) -> crabplay_core::Result<Vec<Device>> {
    let mut devices = crabplay_core::discover(timeout)?;
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(devices)
}

/// The options of a session: the receiver (the only one found, without
/// `--to`), the picture, PIN prompts, and live stats on stderr.
fn session_options(args: &Args) -> crabplay_core::Result<Options> {
    let mut options = match &args.to {
        Some(to) => Options::new().to(to.clone()),
        None => {
            let devices = receivers(args.timeout)?;
            match devices.as_slice() {
                [d] => {
                    eprintln!("Sending to {}", d.name);
                    Options::new().to_device(d)
                }
                [] => return Err(crabplay_core::Error::usage("no receiver found")),
                _ => {
                    let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
                    return Err(crabplay_core::Error::usage(format!(
                        "several receivers found, choose one with --to: {}",
                        names.join(", ")
                    )));
                }
            }
        }
    };
    if let Some(fps) = args.fps {
        options = options.fps(fps);
    }
    if let Some((w, h)) = args.size {
        options = options.size(w, h);
    }
    if let Some(latency) = args.latency {
        options = options.latency(latency);
    }
    if args.no_audio {
        options = options.no_audio();
    }
    let pin = args.pin.clone();
    let mut meter = RateMeter::default();
    let mut lost: Option<String> = None;
    Ok(options
        .on_pin(move |req| pin.clone().or_else(|| ask_pin_in_session(&req.name)))
        .on_event(move |e| match e {
            Event::Stats(s) => {
                let line = meter.next(s).to_string();
                status(lost.as_deref().unwrap_or(&line));
            }
            Event::Playback(p) => {
                let line = playback(p);
                status(lost.as_deref().unwrap_or(&line));
            }
            Event::Receiver(r) if r.state == ReceiverState::Asks => {
                status(&format!("Allow this on {}", r.name));
            }
            Event::Receiver(r) => {
                lost = (r.state == ReceiverState::Lost)
                    .then(|| format!("Reconnecting to {}…", r.name));
            }
            _ => {}
        }))
}

/// `1:02:03 of 1:45:00, paused`.
fn playback(p: &Playback) -> String {
    let clock = |t: Duration| {
        let (hours, minutes, seconds) =
            (t.as_secs() / 3600, t.as_secs() / 60 % 60, t.as_secs() % 60);
        match hours {
            0 => format!("{minutes}:{seconds:02}"),
            _ => format!("{hours}:{minutes:02}:{seconds:02}"),
        }
    };
    let length = p.duration.map(|d| format!(" of {}", clock(d)));
    let state = match p.state {
        PlayState::Paused => ", paused",
        PlayState::Buffering => ", loading",
        _ => "",
    };
    format!("{}{}{state}", clock(p.position), length.unwrap_or_default())
}

/// Replaces the status line.
fn status(text: &str) {
    // Padded over what a longer line left.
    eprint!("\r{text:<60}");
    let _ = std::io::stderr().flush();
}

/// Runs the session `start` makes until it ends or Ctrl-C stops it, which
/// works while it connects too.
fn stream(
    options: Options,
    start: impl FnOnce(Options) -> crabplay_core::Result<Session>,
) -> crabplay_core::Result<()> {
    let stopper = Stopper::new();
    let options = options.stopper(stopper.clone());
    signals::install();
    std::thread::spawn(move || {
        while !signals::requested() {
            std::thread::sleep(Duration::from_millis(50));
        }
        stopper.stop();
    });
    let session = start(options)?;
    eprintln!("Streaming; Ctrl-C to stop");
    let end = session.wait();
    eprintln!();
    end.map(|_| ())
}

/// [`ask_pin`], with Ctrl-C ending the program at once: a stop request
/// would not interrupt the reading.
fn ask_pin_in_session(receiver: &str) -> Option<String> {
    signals::uninstall();
    let pin = ask_pin(receiver);
    signals::install();
    pin
}

fn ask_pin(receiver: &str) -> Option<String> {
    eprint!("PIN shown on {receiver}: ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok()?;
    Some(line.trim().to_owned()).filter(|p| !p.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_playback_accepts_zero_latency() {
        let args = Args::parse(
            ["video", "clip.mp4", "--latency", "0"]
                .into_iter()
                .map(String::from),
        )
        .unwrap()
        .unwrap();
        assert_eq!(args.latency, Some(Duration::ZERO));
    }

    #[test]
    fn rejects_screen_capture() {
        for args in [
            &["screen"][..],
            &["video", "clip.mp4", "--pick"],
            &["video", "clip.mp4", "--display", "1"],
            &["video", "clip.mp4", "--window", "example"],
        ] {
            assert!(Args::parse(args.iter().map(|s| s.to_string())).is_err());
        }
    }
}
