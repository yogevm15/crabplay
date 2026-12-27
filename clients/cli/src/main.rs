//! `crabplay`: play video and audio files on a TV or a
//! speaker from the command line. A thin front end on `crabplay-core`.

mod signals;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crabplay_client::{clock, RateMeter};
use crabplay_core::events::ReceiverState;
use crabplay_core::{
    Device, Event, Kind, Need, Options, PlayState, Playback, Protocol, Session, Stopper,
};

const USAGE: &str = "\
Usage: crabplay <command> [options]

Commands:
  discover                 List the TVs and speakers on the network
  pair <receiver>          Pair with a receiver that shows a PIN
  unpair <receiver>        Forget the pairing with a receiver
  video <file|url>         Play a video (anything ffmpeg plays)
  audio <file|url>         Play audio

Options:
  --to <receiver>          Receiver name (or part of it) or address;
                           optional when only one receiver is found, or
                           only one with AirPlay
  --protocol <name>        Use only airplay, cast, miracast or dlna
                           (default: what suits the receiver best)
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
    protocol: Option<Protocol>,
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
            protocol: None,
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
                "--protocol" => {
                    let name = value("--protocol")?;
                    a.protocol = Some(Protocol::from_name(&name).ok_or_else(|| {
                        format!("{name:?} is not airplay, cast, miracast or dlna")
                    })?)
                }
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
            let options = session_options(&args, Kind::Video)?;
            stream(options, |o| {
                crabplay_core::play(crabplay_core::Input::path(path), o)
            })
        }
        Command::Audio(ref path) => {
            let options = session_options(&args, Kind::Audio)?;
            stream(options, |o| crabplay_core::play_audio(path, o))
        }
    }
}

fn discover(timeout: Duration) -> crabplay_core::Result<()> {
    let devices = crabplay_core::discover(timeout)?;
    if devices.is_empty() {
        println!("No TVs or speakers found");
    }
    for d in devices {
        use Protocol::*;
        let protocols = [AirPlay, Cast, Miracast, Dlna].into_iter();
        let mut notes: Vec<String> = protocols
            .filter(|p| d.has(*p))
            .map(|p| p.to_string())
            .collect();
        notes.extend(d.model.clone());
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

/// The receivers that may take `kind`, with the protocol that was asked for;
/// not every AirPlay receiver says so.
fn receivers(kind: Kind, args: &Args) -> crabplay_core::Result<Vec<Device>> {
    let takes = |d: &Device| match args.protocol {
        Some(protocol) => d.has(protocol),
        None => d.has(Protocol::AirPlay) || !d.protocols(kind).is_empty(),
    };
    let devices = crabplay_core::discover(args.timeout)?;
    Ok(devices.into_iter().filter(takes).collect())
}

/// The receiver to take when nobody named one: the only one, or else the only
/// one with AirPlay. That was the only one before others were looked for.
fn only<T>(found: &[T], has_airplay: impl Fn(&T) -> bool) -> Option<&T> {
    if let [one] = found {
        return Some(one);
    }
    let mut with_airplay = found.iter().filter(|d| has_airplay(d));
    with_airplay
        .next()
        .filter(|_| with_airplay.next().is_none())
}

/// The options of a session: the receiver ([`only`] without `--to`), the
/// picture, PIN prompts, and live stats on stderr.
fn session_options(args: &Args, kind: Kind) -> crabplay_core::Result<Options> {
    let mut options = match &args.to {
        Some(to) => Options::new().to(to.clone()),
        None => {
            let devices = receivers(kind, args)?;
            // With `--protocol`, all of them have that one.
            let airplay = |d: &Device| args.protocol.is_none() && d.has(Protocol::AirPlay);
            match only(&devices, airplay) {
                Some(d) => {
                    eprintln!("Sending to {}", d.name);
                    Options::new().to_device(d)
                }
                None if devices.is_empty() => {
                    return Err(crabplay_core::Error::usage("no TV or speaker found"))
                }
                None => {
                    let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
                    return Err(crabplay_core::Error::usage(format!(
                        "several receivers found, choose one with --to: {}",
                        names.join(", ")
                    )));
                }
            }
        }
    };
    if let Some(protocol) = args.protocol {
        options = options.protocol(protocol);
    }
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
    let mut behind = String::new();
    Ok(options
        .on_pin(move |req| pin.clone().or_else(|| ask_pin_in_session(&req.name)))
        .on_event(move |e| match e {
            Event::Stats(s) => {
                let line = format!("{}{behind}", meter.next(s));
                status(lost.as_deref().unwrap_or(&line));
            }
            Event::Behind(b) => {
                let secs = b.by.as_secs_f64().round().max(1.0);
                behind = format!(", about {secs} s behind");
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

/// How a file plays that the receiver plays by itself: `1:23 of 45:00, paused`.
fn playback(p: &Playback) -> String {
    let mut line = clock(p.position);
    if let Some(duration) = p.duration {
        line += &format!(" of {}", clock(duration));
    }
    line += match p.state {
        PlayState::Buffering => ", loading",
        PlayState::Paused => ", paused",
        _ => "",
    };
    line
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
    fn a_protocol_by_its_name() {
        let parse = |name| {
            Args::parse(
                ["video", "a", "--protocol", name]
                    .map(String::from)
                    .into_iter(),
            )
        };
        let protocol = |name| parse(name).ok().flatten().and_then(|a| a.protocol);
        assert_eq!(protocol("cast"), Some(Protocol::Cast));
        assert_eq!(protocol("dlna"), Some(Protocol::Dlna));
        assert!(parse("betamax").is_err());
    }

    #[test]
    fn the_receiver_that_nobody_named() {
        let only = |found: &[(u32, bool)]| super::only(found, |d| d.1).map(|d| d.0);
        assert_eq!(only(&[]), None);
        assert_eq!(only(&[(1, false)]), Some(1));
        assert_eq!(only(&[(1, false), (2, true), (3, false)]), Some(2));
        assert_eq!(only(&[(1, false), (2, false)]), None);
        assert_eq!(only(&[(1, true), (2, true)]), None);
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
