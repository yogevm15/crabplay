//! Long-running screen shares against a simulated weak network: what the
//! receiver could show on time, second by second.
use super::contract::Screen;
use super::*;
use crate::airplay::fake_mirror::FakeMirror;
use crate::cast::fake::FakeCast;
use crate::dlna::fake;
use crate::media::desktop::{Desktop, DesktopSource, Sound};
use crate::media::pacer::FramePacer;
use crate::media::packet::Pool;
use crate::miracast::fake_sink::FakeSink;
use crate::opts::{RawAudioSpec, RawVideoSpec};
use std::sync::Arc;

fn var(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// How many seconds the bitrate may take from the lowest to the highest.
const COMES_BACK: usize = 100;

/// The fake receiver of the protocol in `$SINK`.
fn receiver() -> Arc<dyn Screen + Send + Sync> {
    match std::env::var("SINK").as_deref() {
        Err(_) | Ok("airplay") => Arc::new(FakeMirror::tv()),
        Ok("dlna") => Arc::new(fake::FakeRenderer::tv(Duration::from_secs(2))),
        Ok("cast") => Arc::new(FakeCast::tv()),
        Ok("miracast") => Arc::new(FakeSink::tv()),
        Ok(other) => panic!("no fake receiver for {other}"),
    }
}

#[test]
#[ignore = "a measurement, not a check"]
fn soak() {
    if std::env::var_os("LOG").is_some() {
        crate::log::to_stderr(crate::log::Level::Debug);
    }
    let (w, h) = (var("W", 1920.) as u32, var("H", 1080.) as u32);
    let secs = var("SECS", 30.) as usize;
    let mbit = var("MBIT", 0.);
    // A dip in the network: rate and when.
    let (dip, from, to) = (
        var("DIP", 0.),
        var("DIP_FROM", 1e9) as usize,
        var("DIP_TO", 1e9) as usize,
    );
    let audio_scale = var("AUDIO_SCALE", 1.0);
    let bytes = |m: f64| (m * 125_000.) as usize;
    let receiver = receiver();
    receiver.slow_down(bytes(mbit));
    let desk = Arc::<Desktop>::default();
    let ctx = Ctx::new(crate::storage::Storage::memory());
    let stop = ctx.stop.clone();
    let mut threads = Vec::new();
    let (video, sound) = (desk.clone(), desk.clone());
    {
        let (desk, stop) = (video, stop.clone());
        threads.push(std::thread::spawn(move || {
            let row = w as usize * 4;
            let mut noise = 1u32;
            let base: Vec<u8> = (0..row * (h as usize + 480))
                .map(|i| {
                    let (x, y) = ((i % row) / 4, i / row);
                    if i % 1024 == 0 {
                        noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
                    }
                    (noise >> 24) as u8 ^ ((x / 16 + y / 16) * 13) as u8
                })
                .collect();
            let pool = Pool::default();
            let t0 = Instant::now();
            for n in 0u32.. {
                if stop.requested() {
                    return;
                }
                let at = (n as usize * 4 % 480) * row;
                let mut frame = pool.get(row * h as usize);
                frame.copy_from_slice(&base[at..][..row * h as usize]);
                desk.push_frame(Instant::now(), frame);
                std::thread::sleep(
                    (t0 + Duration::from_secs(1) * n / 60)
                        .saturating_duration_since(Instant::now()),
                );
            }
        }));
        let (desk, stop) = (sound, ctx.stop.clone());
        threads.push(std::thread::spawn(move || {
            let t0 = Instant::now();
            for n in 1u32.. {
                if stop.requested() {
                    return;
                }
                // 10 ms of a constant level.
                desk.push_sound(Sound {
                    at: Instant::now() - Duration::from_millis(10),
                    pcm: [n as u8, 0].repeat(441 * 2),
                });
                std::thread::sleep(
                    (t0 + (Duration::from_millis(10) * n).mul_f64(audio_scale))
                        .saturating_duration_since(Instant::now()),
                );
            }
        }));
    }
    let with_audio = var("AUDIO", 1.) > 0.;
    let audio = with_audio.then_some(RawAudioSpec {
        sample_rate: 44_100,
        channels: 2,
    });
    let hurry = Arc::<AtomicBool>::default();
    let fps = Ratio::integer(60);
    let (pacer, stopped) = (FramePacer::new(fps), stop.clone());
    let source = DesktopSource::new(desk, (), fps, pacer, hurry.clone(), stopped);
    let opts = PlayOptions {
        size: Some(Size {
            width: 1920,
            height: 1080,
        }),
        fps: Some(fps),
        raw_video: Some(RawVideoSpec {
            size: Size {
                width: w,
                height: h,
            },
            fps,
            pix_fmt: "bgr0".into(),
        }),
        raw_audio: audio,
        no_audio: !with_audio,
        ..crate::Options::new()
            .to("127.0.0.1:7000")
            .play_options(InputSpec::Frames)
    };
    let tv = receiver.clone();
    let session = std::thread::spawn(move || {
        let connect = |_: &Target, wish: &Wish| tv.connect(wish);
        let rejoin = Rejoin::system(Duration::ZERO, &ctx);
        play_with(
            None,
            opts,
            Frames {
                source: Box::new(source),
                keyframe: hurry,
            },
            &connect,
            &|t| ways::connect_player(t, &ctx),
            &ctx,
            &rejoin,
        )
    });
    let mut heard = Duration::ZERO;
    let mut last_shown: Option<Instant> = None;
    let mut kbits = Vec::new();
    for s in 0..secs {
        let slow = (from..to).contains(&s);
        receiver.slow_down(bytes(if slow { dip } else { mbit }));
        std::thread::sleep(Duration::from_secs(1));
        let pictures = receiver.pictures();
        let on_time = pictures.iter().filter(|p| p.due >= p.at).count();
        // One of the two is zero.
        let headroom = pictures.iter().map(|p| {
            p.due.saturating_duration_since(p.at).as_millis() as i64
                - p.at.saturating_duration_since(p.due).as_millis() as i64
        });
        let gap = pictures.iter().map(|p| {
            let last = last_shown.replace(p.due).unwrap_or(p.due);
            p.due.saturating_duration_since(last).as_millis()
        });
        let gap = gap.max().unwrap_or(0);
        let kbit = pictures.iter().map(|p| p.bytes).sum::<usize>() / 125;
        kbits.push(kbit);
        let sound = receiver.sound();
        println!(
            "{s:3}s video {:3} on time {on_time:3} headroom {:5}..{:5} ms, max ts gap {gap:5} ms, \
             {kbit:6} kbit; audio {:4} ms",
            pictures.len(),
            headroom.clone().min().unwrap_or(0),
            headroom.max().unwrap_or(0),
            (sound - heard).as_millis()
        );
        heard = sound;
    }
    stop.request();
    println!("{:?}", session.join().unwrap());
    for t in threads {
        t.join().unwrap();
    }
    // The bitrate comes back some time after the network does.
    if from >= 5 && to + COMES_BACK <= secs {
        let median = |of: &[usize]| {
            let mut of = of.to_vec();
            of.sort_unstable();
            of[of.len() / 2]
        };
        let (before, after) = (median(&kbits[2..from]), median(&kbits[kbits.len() - 5..]));
        println!("{before} kbit/s before, {after} in the end");
        assert!(after * 10 > before * 7, "the bitrate stays low");
    }
}
