//! Screen sharing: a session whose input is the screen or a window.
//!
//! - **portal** (Linux on Wayland, with the `portal` feature): the
//!   desktop's ScreenCast portal and PipeWire (`media::portal`); [`play`]
//!   encodes the frames with ffmpeg (`media::live`) or, without one, the
//!   built-in encoder.
//! - **ffmpeg** (elsewhere): ffmpeg input arguments for this OS
//!   (`media::screencap`: x11grab, ddagrab/gfxcapture, avfoundation).
//!   [`play`] encodes the frames as it does the portal's
//!   (`media::capture`), or leaves everything to one ffmpeg when that
//!   captures the sound, too.

use super::*;
#[cfg(all(target_os = "linux", feature = "portal"))]
use crate::airplay::pair;
use crate::opts::ScreenTarget;

/// Highest capture rate asked of the desktop.
#[cfg(feature = "ffmpeg")]
const MAX_CAPTURE_FPS: f64 = 240.0;

/// The output size without an explicit one (the screen is fitted inside,
/// keeping its shape).
#[cfg(feature = "ffmpeg")]
const DEFAULT_SIZE: Size = Size {
    width: 1920,
    height: 1080,
};

/// Shares `target` with the receivers of `opts` (whose input is ignored)
/// until the session ends.
pub fn screen(target: ScreenTarget, opts: PlayOptions, ctx: &Ctx) -> Result<()> {
    #[cfg(all(target_os = "linux", feature = "portal"))]
    if crate::media::portal::wayland_session() {
        return screen_portal(target, opts, ctx);
    }
    screen_ffmpeg(target, opts, ctx)
}

#[cfg(feature = "ffmpeg")]
fn capture_fps(fps: Ratio) -> u32 {
    fps.as_f64().round().clamp(1.0, MAX_CAPTURE_FPS) as u32
}

/// Fails when none of the receivers can take a session. The desktop asks
/// the user what to share before the session connects: that would be for
/// nothing when the receiver is off, and once more after pairing with it.
#[cfg(all(target_os = "linux", feature = "portal"))]
fn check_receivers(to: &[pair::Wanted], ctx: &Ctx) -> Result<()> {
    use crate::airplay::credentials::Store;
    let mut store = Store::open(&ctx.storage)?;
    let mut check = |to: &pair::Wanted| {
        let r = pair::resolve(to).and_then(|t| pair::reach(&t, |t| pair::check(t, &mut store)));
        (to.to_string(), r)
    };
    keep_working("reachable", to.iter().map(&mut check).collect()).map(drop)
}

/// The portal engine: frames from the desktop's ScreenCast portal over
/// PipeWire, and the output's sound.
#[cfg(all(target_os = "linux", feature = "portal"))]
fn screen_portal(target: ScreenTarget, opts: PlayOptions, ctx: &Ctx) -> Result<()> {
    use crate::media::portal::{self, PortalCapture, PortalSource};
    use crate::opts::{RawAudioSpec, RawVideoSpec};
    /// What the built-in encoder manages.
    const BUILTIN_SIZE: Size = Size {
        width: 1280,
        height: 720,
    };

    check_receivers(&opts.to, ctx)?;
    let (default_size, default_fps) =
        match live_encoder(opts.encoder, &mut Tools::new(opts.ffmpeg.as_deref())) {
            Ok(()) => (DEFAULT_SIZE, Ratio::integer(60)),
            Err(e) => {
                warn!("screen: {e}; the built-in encoder is slower: 720p at 30 fps by default");
                (BUILTIN_SIZE, Ratio::integer(30))
            }
        };
    let fps = opts.fps.unwrap_or(default_fps);
    let fps_int = capture_fps(fps);
    let cap = PortalCapture::start(&target, fps_int, &ctx.stop)?;
    let audio = if opts.no_audio {
        None
    } else {
        match cap.start_audio(opts.ffmpeg.as_deref()) {
            Ok(a) => Some(a),
            Err(e) => {
                warn!("screen: no sound: {e}");
                None
            }
        }
    };
    let raw_video = RawVideoSpec {
        size: Size {
            width: cap.width(),
            height: cap.height(),
        },
        fps: Ratio::integer(fps_int),
        pix_fmt: cap.format().to_owned(),
    };
    let raw_audio = audio.as_ref().map(|_| RawAudioSpec {
        sample_rate: portal::AUDIO_RATE,
        channels: portal::AUDIO_CHANNELS,
    });
    let keyframe = Arc::<AtomicBool>::default();
    let source = PortalSource::new(cap, fps_int, audio, keyframe.clone(), ctx.stop.clone());
    play(
        PlayOptions {
            size: Some(opts.size.unwrap_or(default_size)),
            fps: Some(fps),
            no_audio: raw_audio.is_none(),
            looped: false,
            realtime: Some(false),
            raw_video: Some(raw_video),
            raw_audio,
            input: InputSpec::Frames,
            ..opts
        },
        Frames {
            source: Box::new(source),
            keyframe,
        },
        ctx,
    )
}

#[cfg(not(feature = "ffmpeg"))]
fn screen_ffmpeg(_target: ScreenTarget, _opts: PlayOptions, _ctx: &Ctx) -> Result<()> {
    Err(Error::feature("ffmpeg", "screen capture"))
}

/// The ffmpeg engine: [`play`] with this OS's capture arguments.
#[cfg(feature = "ffmpeg")]
fn screen_ffmpeg(target: ScreenTarget, opts: PlayOptions, ctx: &Ctx) -> Result<()> {
    use crate::media::capture::{FfmpegCapture, PIX_FMT};
    use crate::media::screencap;
    use crate::opts::RawVideoSpec;
    /// ffmpeg's capture devices struggle beyond this without a choice.
    const FFMPEG_FPS: Ratio = Ratio::integer(30);

    let fps = opts.fps.unwrap_or(FFMPEG_FPS);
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
    let filter = |name: &str| {
        let ffmpeg = crate::media::ffmpeg::locate(opts.ffmpeg.as_deref());
        ffmpeg
            .and_then(|f| crate::media::ffmpeg::Probe::run(&f))
            .is_ok_and(|p| p.has_filter(name))
    };
    let env = screencap::Env {
        os: std::env::consts::OS,
        var: &var,
        run: &run,
        #[cfg(windows)]
        screens: &crate::media::windows::screens,
        #[cfg(not(windows))]
        screens: &Vec::new,
        #[cfg(windows)]
        windows: &crate::media::windows::open_windows,
        #[cfg(not(windows))]
        windows: &Vec::new,
        filter: &filter,
    };
    // Whatever is missing, the receiver is not to blame.
    let input = screencap::ffmpeg_input(&env, &target, capture_fps(fps), !opts.no_audio)
        .map_err(|e| e.with_code("capture-unavailable"))?;
    for n in &input.notes {
        warn!("screen: {n}");
    }
    info!("screen: ffmpeg {}", input.args.join(" "));
    let size = opts.size.unwrap_or(DEFAULT_SIZE);
    let (raw_video, frames, spec) = if input.audio {
        let args = input.args.into_iter().map(OsString::from).collect();
        (None, Frames::none(), InputSpec::FfmpegArgs(args))
    } else {
        let video = RawVideoSpec {
            size: Size {
                width: (size.width & !1).max(2),
                height: (size.height & !1).max(2),
            },
            fps: Ratio::integer(capture_fps(fps)),
            pix_fmt: PIX_FMT.to_owned(),
        };
        let bin = crate::media::ffmpeg::locate(opts.ffmpeg.as_deref())?;
        let (keyframe, stop) = (Arc::<AtomicBool>::default(), ctx.stop.clone());
        let source = FfmpegCapture::start(&bin, &input.args, &video, keyframe.clone(), stop)?;
        let frames = Frames {
            source: Box::new(source),
            keyframe,
        };
        (Some(video), frames, InputSpec::Frames)
    };
    play(
        PlayOptions {
            size: Some(size),
            fps: Some(fps),
            no_audio: !input.audio,
            looped: false,
            realtime: Some(false),
            raw_video,
            raw_audio: None,
            input: spec,
            ..opts
        },
        frames,
        ctx,
    )
    .map_err(|e| match (e.code(), e.device()) {
        // Neither the network nor a receiver: ffmpeg could not go on.
        (None, None) => e.with_code("capture-failed"),
        _ => e,
    })
}

#[cfg(all(test, feature = "ffmpeg"))]
mod tests {
    use super::*;
    use crate::airplay::fake_mirror::{Behaviour, FakeMirror};
    use crate::airplay::sink::connect_with;
    use crate::media::capture::tests::still;
    use crate::net::rtsp::RtspClient;

    /// Nothing moves in the shared window, then the receiver is switched
    /// off.
    #[test]
    fn a_still_window_is_shown_until_the_receiver_is_gone() {
        let Some((source, video, keyframe)) = still(600) else {
            return;
        };
        let fake = FakeMirror::start(Behaviour::default());
        let opts = PlayOptions {
            size: Some(video.size),
            fps: Some(video.fps),
            raw_video: Some(video),
            no_audio: true,
            encoder: Encoder::X264,
            ..crate::Options::new()
                .to(fake.addr.to_string())
                .play_options(InputSpec::Frames)
        };
        let ctx = Ctx::new(crate::storage::Storage::memory());
        let mut rejoin = Rejoin::system(Duration::from_millis(500), &ctx);
        rejoin.connect = Arc::new(|_, _| Err(Error::timeout("no answer")));
        let (addr, secret) = (fake.addr, fake.secret.clone());
        let session = std::thread::spawn(move || {
            let connect = move |_: &Target, m: &MirrorOptions| -> Result<Box<dyn Sink>> {
                Ok(Box::new(connect_with("fake".into(), m, |_| {
                    let socket = std::net::TcpStream::connect(addr)?;
                    Ok((RtspClient::new(socket), addr, secret.clone(), true))
                })?))
            };
            let frames = Frames {
                source: Box::new(source),
                keyframe,
            };
            play_with(opts, frames, &connect, &ctx, &rejoin)
        });
        let t0 = Instant::now();
        while fake.rec().video.len() < 10 {
            assert!(!session.is_finished(), "{:?}", session.join());
            assert!(t0.elapsed() < Duration::from_secs(30), "nothing is shown");
            std::thread::sleep(Duration::from_millis(20));
        }
        fake.vanish();
        let e = session.join().unwrap().unwrap_err();
        assert_eq!(
            (e.code(), e.device()),
            (Some("connection-lost"), Some("fake")),
            "{e}"
        );
        assert!(rejoin::is_loss(&e));
    }

    #[test]
    fn a_receiver_that_refuses_is_not_lost() {
        let failed = |e| receiver_failed("TV".into(), e);
        assert_eq!(failed(Error::protocol("no")).code(), None);
        let e = failed(Error::closed("no").with_code("fairplay-required"));
        assert_eq!(
            (e.code(), e.device()),
            (Some("fairplay-required"), Some("TV"))
        );
    }
}
