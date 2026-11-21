//! `screen`: a screen or a window, natively (no browser).
//!
//! - **portal** (Linux on Wayland, the default there): the desktop's
//!   ScreenCast portal and PipeWire (`media::portal`), frames as raw
//!   SLRW input to `play`.
//! - **ffmpeg** (elsewhere): `play` with ffmpeg input arguments for this
//!   OS (`media::screencap`: x11grab, ddagrab/gdigrab, avfoundation).

use super::*;
#[cfg(feature = "ffmpeg")]
use crate::media::screencap;
use crate::opts::{ScreenEngine, ScreenOptions};

/// The ffmpeg engine's output size without `--size` (the screen is fitted
/// inside, keeping its shape).
const FFMPEG_SIZE: Size = Size {
    width: 1920,
    height: 1080,
};

/// The ffmpeg engine's frame rate without `--fps`.
const FFMPEG_FPS: Ratio = Ratio::integer(30);

pub(super) fn screen(opts: ScreenOptions, ctx: &Ctx) -> Result<()> {
    #[cfg(all(target_os = "linux", feature = "portal"))]
    if opts.engine == Some(ScreenEngine::Portal)
        || (opts.engine.is_none() && crate::media::portal::wayland_session())
    {
        return screen_portal(opts, ctx);
    }
    match opts.engine {
        Some(ScreenEngine::Browser) => Err(Error::unsupported(
            "screen capture through a browser is not part of crabplay-core",
        )),
        #[cfg(not(all(target_os = "linux", feature = "portal")))]
        Some(ScreenEngine::Portal) => Err(Error::unsupported(
            "the portal engine is for Linux (a build with the portal feature)",
        )),
        _ => screen_ffmpeg(opts, ctx),
    }
}

#[cfg(not(feature = "ffmpeg"))]
fn screen_ffmpeg(_opts: ScreenOptions, _ctx: &Ctx) -> Result<()> {
    Err(Error::feature("ffmpeg", "screen capture without a browser"))
}

/// The portal engine's frame rate without `--fps`.
#[cfg(all(target_os = "linux", feature = "portal"))]
const PORTAL_FPS: Ratio = Ratio::integer(60);

/// The portal engine: frames from the desktop's ScreenCast portal over
/// PipeWire (and the output's sound) as raw SLRW input to `play`, which
/// encodes them with ffmpeg's x264 (or the built-in encoder).
#[cfg(all(target_os = "linux", feature = "portal"))]
fn screen_portal(opts: ScreenOptions, ctx: &Ctx) -> Result<()> {
    use crate::media::portal::{self, MonitorAudio, PortalCapture, PortalReader};
    // The compositor sends frames at the display's rate: 60 by default.
    let fps = opts.share.fps.unwrap_or(PORTAL_FPS);
    let fps_int = fps.as_f64().round().clamp(1.0, 120.0) as u32;
    let cap = PortalCapture::start(&opts.target, fps_int, &ctx.stop)?;
    let audio = if opts.share.no_audio {
        None
    } else {
        match MonitorAudio::start(opts.ffmpeg.as_deref()) {
            Ok(a) => Some(a),
            Err(e) => {
                warn!("screen: no sound: {e}");
                None
            }
        }
    };
    let raw_video: crate::opts::RawVideoSpec = format!(
        "{}x{}@{}:{}",
        cap.width(),
        cap.height(),
        fps_int,
        cap.format()
    )
    .parse()
    .map_err(|e: &str| Error::protocol(format!("screen: {e}")))?;
    let raw_audio = match audio {
        Some(_) => Some(
            format!("{}:{}:s16le", portal::AUDIO_RATE, portal::AUDIO_CHANNELS)
                .parse::<crate::opts::RawAudioSpec>()
                .map_err(|e: &str| Error::protocol(format!("screen: {e}")))?,
        ),
        None => None,
    };
    let no_audio = raw_audio.is_none();
    let reader = PortalReader::new(cap, fps_int, audio, ctx.stop.clone());
    let s = opts.share;
    play_io(
        PlayOptions {
            to: s.to,
            reconnect: s.reconnect,
            browser: BrowserOptions {
                open: s.open,
                ..s.player
            },
            latency_ms: s.latency_ms,
            size: Some(s.size.unwrap_or(FFMPEG_SIZE)),
            fps: Some(fps),
            bitrate_kbps: s.bitrate_kbps,
            encoder: Encoder::default(),
            no_audio,
            looped: false,
            realtime: Some(false),
            raw_video: Some(raw_video),
            raw_audio,
            ffmpeg: opts.ffmpeg,
            input: InputSpec::Stdin,
            threads: 0,
        },
        GameIo {
            stdin: Box::new(reader),
            stdout: Box::new(std::io::sink()),
            approve: Box::new(|_, _| false),
        },
        ctx,
    )
}

/// The ffmpeg engine: `play` with this OS's capture arguments.
#[cfg(feature = "ffmpeg")]
fn screen_ffmpeg(opts: ScreenOptions, ctx: &Ctx) -> Result<()> {
    let fps = opts.share.fps.unwrap_or(FFMPEG_FPS);
    let var = |k: &str| std::env::var(k).ok();
    let run = |prog: &str, args: &[&str]| -> Option<String> {
        let out = StdCommand::new(prog)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let env = screencap::Env {
        os: std::env::consts::OS,
        var: &var,
        run: &run,
    };
    let fps_int = fps.as_f64().round().clamp(1.0, 120.0) as u32;
    let input = screencap::ffmpeg_input(&env, &opts.target, fps_int, !opts.share.no_audio)?;
    for n in &input.notes {
        warn!("screen: {n}");
    }
    info!("screen: ffmpeg {}", input.args.join(" "));
    let s = opts.share;
    play(
        PlayOptions {
            to: s.to,
            reconnect: s.reconnect,
            browser: BrowserOptions {
                open: s.open,
                ..s.player
            },
            latency_ms: s.latency_ms,
            size: Some(s.size.unwrap_or(FFMPEG_SIZE)),
            fps: Some(fps),
            bitrate_kbps: s.bitrate_kbps,
            encoder: Encoder::default(),
            no_audio: s.no_audio || !input.audio,
            looped: false,
            realtime: Some(false),
            raw_video: None,
            raw_audio: None,
            ffmpeg: opts.ffmpeg,
            input: InputSpec::FfmpegArgs(input.args.into_iter().map(OsString::from).collect()),
            threads: 0,
        },
        ctx,
    )
}
