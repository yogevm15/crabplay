//! Screen sharing: a session whose input is the screen or a window.
//!
//! The picture comes from one of two:
//!
//! - **portal** (Linux on Wayland, with the `portal` feature): the
//!   desktop's ScreenCast portal and PipeWire (`media::portal`).
//! - **ffmpeg** (elsewhere): an ffmpeg that only captures
//!   (`media::capture`), with input arguments for this OS
//!   (`media::screencap`: x11grab, ddagrab/gfxcapture, avfoundation).
//!
//! The sound is recorded beside it (`media::monitor`), on Wayland and X11.
//! There is none on Windows and macOS: ffmpeg cannot record there what the
//! computer plays.
//!
//! [`play`] gets both as one source (`media::desktop`) and encodes the
//! frames with ffmpeg (`media::live`) or, without one, the built-in encoder.

use super::*;
#[cfg(feature = "ffmpeg")]
use crate::media::{
    desktop::{Desktop, DesktopSource},
    monitor::{self, MonitorAudio},
    pacer::FramePacer,
};
#[cfg(feature = "ffmpeg")]
use crate::opts::RawVideoSpec;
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
/// The session begins with what works, and does not wait for the rest again.
#[cfg(all(target_os = "linux", feature = "portal"))]
fn check_receivers(opts: &PlayOptions, ctx: &Ctx) -> Result<Vec<Contact>> {
    let mut contacts = resolve_all(&opts.to, Kind::Screen, opts.protocol, ctx)?;
    let check = |contact: &mut Contact| {
        let check = |t: &Target, _| ways::check(t, ctx).map(|()| t.protocol);
        contact.begin_with(contact.connect(check, ctx)?);
        Ok(())
    };
    let results = contacts
        .iter_mut()
        .map(|contact| (contact.label(), check(contact)))
        .collect();
    keep_working("reachable", results)?;
    Ok(contacts)
}

/// Shares what `capture` puts into `desktop`, frames as in `video`, together
/// with the sound unless `opts` say otherwise. `contacts`: see [`play_to`];
/// `pacer`: see [`DesktopSource::new`].
#[cfg(feature = "ffmpeg")]
#[allow(clippy::too_many_arguments)]
fn share(
    contacts: Option<Vec<Contact>>,
    desktop: Arc<Desktop>,
    capture: impl Send + 'static,
    video: RawVideoSpec,
    pacer: FramePacer,
    opts: PlayOptions,
    ctx: &Ctx,
) -> Result<()> {
    let audio = if opts.no_audio {
        None
    } else {
        MonitorAudio::start(&desktop, opts.ffmpeg.as_deref())
            .inspect_err(|e| warn!("screen: no sound: {e}"))
            .ok()
    };
    let raw_audio = audio.is_some().then_some(monitor::FORMAT);
    let (keyframe, stop) = (Arc::<AtomicBool>::default(), ctx.stop.clone());
    let capture = (capture, audio);
    let source = DesktopSource::new(desktop, capture, video.fps, pacer, keyframe.clone(), stop);
    play_to(
        contacts,
        PlayOptions {
            no_audio: raw_audio.is_none(),
            looped: false,
            raw_video: Some(video),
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

/// The portal engine: frames from the desktop's ScreenCast portal over
/// PipeWire.
#[cfg(all(target_os = "linux", feature = "portal"))]
fn screen_portal(target: ScreenTarget, opts: PlayOptions, ctx: &Ctx) -> Result<()> {
    use crate::media::portal::PortalCapture;
    /// What the built-in encoder manages.
    const BUILTIN_SIZE: Size = Size {
        width: 1280,
        height: 720,
    };

    let contacts = check_receivers(&opts, ctx)?;
    let (default_size, default_fps) =
        match live_encoder(opts.encoder, &mut Tools::new(opts.ffmpeg.as_deref())) {
            Ok(()) => (DEFAULT_SIZE, Ratio::integer(60)),
            Err(e) => {
                warn!("screen: {e}; the built-in encoder is slower: 720p at 30 fps by default");
                (BUILTIN_SIZE, Ratio::integer(30))
            }
        };
    let fps = opts.fps.unwrap_or(default_fps);
    let rate = Ratio::integer(capture_fps(fps));
    let desktop = Arc::<Desktop>::default();
    let cap = PortalCapture::start(&desktop, &target, rate.num, &ctx.stop)?;
    let video = RawVideoSpec {
        size: Size {
            width: cap.width(),
            height: cap.height(),
        },
        fps: rate,
        pix_fmt: cap.format().to_owned(),
    };
    let opts = PlayOptions {
        size: Some(opts.size.unwrap_or(default_size)),
        fps: Some(fps),
        ..opts
    };
    // Some desktops send every frame of a faster screen.
    let pacer = FramePacer::new(rate);
    share(Some(contacts), desktop, cap, video, pacer, opts, ctx)
}

#[cfg(not(feature = "ffmpeg"))]
fn screen_ffmpeg(_target: ScreenTarget, _opts: PlayOptions, _ctx: &Ctx) -> Result<()> {
    Err(Error::feature("ffmpeg", "screen capture"))
}

/// The ffmpeg engine: frames that ffmpeg captures with this OS's arguments.
#[cfg(feature = "ffmpeg")]
fn screen_ffmpeg(target: ScreenTarget, opts: PlayOptions, ctx: &Ctx) -> Result<()> {
    use crate::media::capture::{FfmpegCapture, PIX_FMT};
    use crate::media::screencap;
    use std::process::{Command, Stdio};
    /// ffmpeg's capture devices struggle beyond this without a choice.
    const FFMPEG_FPS: Ratio = Ratio::integer(30);

    let fps = opts.fps.unwrap_or(FFMPEG_FPS);
    let var = |k: &str| std::env::var(k).ok();
    let run = |prog: &str, args: &[&str]| -> Option<String> {
        let out = Command::new(prog)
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
    let video = RawVideoSpec {
        size: Size {
            width: (size.width & !1).max(2),
            height: (size.height & !1).max(2),
        },
        fps: Ratio::integer(capture_fps(fps)),
        pix_fmt: PIX_FMT.to_owned(),
    };
    let bin = crate::media::ffmpeg::locate(opts.ffmpeg.as_deref())?;
    let desktop = Arc::<Desktop>::default();
    let capture = FfmpegCapture::start(&desktop, &bin, &input.args, &video)?;
    // It keeps to the rate by itself; to pace that would only skip the frames
    // that come a little early.
    let pacer = FramePacer::cutting(video.fps, video.fps);
    let opts = PlayOptions {
        size: Some(size),
        fps: Some(fps),
        no_audio: !input.audio,
        ..opts
    };
    share(None, desktop, capture, video, pacer, opts, ctx).map_err(|e| {
        match (e.code(), e.device()) {
            // Neither the network nor a receiver: ffmpeg could not go on.
            (None, None) => e.with_code("capture-failed"),
            _ => e,
        }
    })
}

#[cfg(all(test, feature = "ffmpeg"))]
mod tests {
    use super::*;
    use crate::airplay::fake_mirror::{Behaviour, FakeMirror};
    use crate::media::capture::tests::still;
    use crate::session::contract::Screen;

    /// Nothing moves in the shared window, then the receiver is switched
    /// off.
    #[test]
    fn a_still_window_is_shown_until_the_receiver_is_gone() {
        let Some((source, video, keyframe)) = still(600) else {
            return;
        };
        let fake = Arc::new(FakeMirror::start(Behaviour::default()));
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
        rejoin.connect = Arc::new(|_, _, _| Err(Error::timeout("no answer")));
        let tv = fake.clone();
        let session = std::thread::spawn(move || {
            let connect = |_: &Target, wish: &Wish| tv.connect(wish);
            let frames = Frames {
                source: Box::new(source),
                keyframe,
            };
            let connect_player = |t: &Target| ways::connect_player(t, &ctx);
            play_with(None, opts, frames, &connect, &connect_player, &ctx, &rejoin)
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

    /// Whoever waited for AirPlay before the dialog does not do so after it.
    #[cfg(all(target_os = "linux", feature = "portal"))]
    #[test]
    fn a_session_begins_with_what_was_found_to_work() {
        use crate::cast::fake::FakeCast;
        let cast = FakeCast::default();
        let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut airplay = crate::net::device::tests::lan_devices().remove(0);
        let service = airplay.airplay.as_mut().unwrap();
        (service.txt.features, service.txt.flags) = (Some(1 << 7), None);
        service.endpoint.addrs = vec!["127.0.0.1".parse().unwrap()];
        service.endpoint.port = nobody.local_addr().unwrap().port();
        drop(nobody);
        let tv = crate::net::receiver::Receiver {
            airplay: Some(airplay),
            ..cast.receiver()
        };
        let opts = PlayOptions {
            to: vec![Wanted::Device(Box::new(tv))],
            ..crate::Options::new().play_options(InputSpec::Frames)
        };
        let ctx = Ctx::new(crate::storage::Storage::memory());
        let contacts = check_receivers(&opts, &ctx).unwrap();
        let tried = std::cell::RefCell::new(Vec::new());
        let refuses = |t: &Target, _| {
            tried.borrow_mut().push(t.protocol);
            Err::<(), _>(Error::timeout("no answer"))
        };
        contacts[0].connect(refuses, &ctx).unwrap_err();
        assert_eq!(tried.take(), [Protocol::Cast, Protocol::AirPlay]);
        // Only for this session.
        let contacts = resolve_all(&opts.to, Kind::Screen, None, &ctx).unwrap();
        contacts[0].connect(refuses, &ctx).unwrap_err();
        assert_eq!(tried.take(), [Protocol::AirPlay, Protocol::Cast]);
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
