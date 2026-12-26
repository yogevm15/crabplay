//! Long-running screen shares against a simulated weak network: what the
//! receiver could show on time, second by second.
use super::*;
use crate::airplay::fake_mirror::{Behaviour, Display, FakeMirror};
use crate::airplay::sink::connect_with;
use crate::airplay::timing::ntp_clock;
use crate::media::portal::{fake::Desktop, PortalSource};
use crate::net::rtsp::RtspClient;
use crate::opts::RawVideoSpec;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn var(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
#[ignore = "a measurement, not a check"]
fn soak() {
    if let Some(l) = std::env::var("LOG")
        .ok()
        .and_then(|l| crate::log::Level::from_wire(&l))
    {
        crate::log::to_stderr(l);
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
    let rate = Arc::new(AtomicUsize::new(bytes(mbit)));
    let fake = FakeMirror::start(Behaviour {
        data_rate: Some(rate.clone()),
        no_timing_headers: true,
        display: Display {
            size: (1920, 1080),
            max: (3840, 2160),
            max_fps: 60,
        },
        ..Behaviour::default()
    });
    let (desk, cap) = Desktop::capture(w, h);
    let ctx = Ctx::new(crate::storage::Storage::memory());
    let stop = ctx.stop.clone();
    let mut threads = Vec::new();
    let (video, sound) = (desk.clone(), desk);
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
            let t0 = Instant::now();
            for n in 0u32.. {
                if stop.requested() {
                    return;
                }
                let at = (n as usize * 4 % 480) * row;
                desk.frame(&base[at..at + row * h as usize]);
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
                desk.sound(n as u8, Instant::now() - Duration::from_millis(10));
                std::thread::sleep(
                    (t0 + (Duration::from_millis(10) * n).mul_f64(audio_scale))
                        .saturating_duration_since(Instant::now()),
                );
            }
        }));
    }
    let with_audio = var("AUDIO", 1.) > 0.;
    let audio = with_audio.then(|| RawAudioSpec {
        sample_rate: 44_100,
        channels: 2,
    });
    let hurry = Arc::<AtomicBool>::default();
    let source = PortalSource::new(cap, 60, None, hurry.clone(), stop.clone());
    let opts = PlayOptions {
        size: Some(Size {
            width: 1920,
            height: 1080,
        }),
        fps: Some(Ratio::integer(60)),
        raw_video: Some(RawVideoSpec {
            size: Size {
                width: w,
                height: h,
            },
            fps: Ratio::integer(60),
            pix_fmt: "bgr0".into(),
        }),
        raw_audio: audio,
        no_audio: !with_audio,
        ..crate::Options::new()
            .to(&fake.addr.to_string())
            .play_options(InputSpec::Frames)
    };
    let (addr, secret) = (fake.addr, fake.secret.clone());
    let session = std::thread::spawn(move || {
        let connect = move |_: &Target, m: &MirrorOptions| -> Result<Box<dyn Sink>> {
            Ok(Box::new(connect_with("fake".into(), m, |_| {
                Ok((
                    RtspClient::new(std::net::TcpStream::connect(addr)?),
                    addr,
                    secret.clone(),
                    true,
                ))
            })?))
        };
        let rejoin = Rejoin::system(Duration::ZERO, &ctx);
        play_with(
            opts,
            Frames {
                source: Box::new(source),
                keyframe: hurry,
            },
            &connect,
            &ctx,
            &rejoin,
        )
    });
    let mut seen = (0, 0);
    let fp = |v: i128| (v * 1000 >> 32) as i64;
    let mut last_shown = 0u64;
    for s in 0..secs {
        rate.store(
            bytes(if (from..to).contains(&s) { dip } else { mbit }),
            Ordering::Relaxed,
        );
        std::thread::sleep(Duration::from_secs(1));
        let mut r = fake.rec();
        let v: Vec<_> = r.video[seen.0..].iter().filter(|p| p.kind == 0).collect();
        let head: Vec<i64> = v
            .iter()
            .map(|p| fp(p.ts as i128 - ntp_clock(p.arrived) as i128))
            .collect();
        let on_time = head.iter().filter(|h| **h >= 0).count();
        let gap = v
            .iter()
            .map(|p| {
                let g = p.ts.saturating_sub(last_shown);
                last_shown = p.ts;
                fp(g as i128)
            })
            .max()
            .unwrap_or(0);
        let kbit = v.iter().map(|p| p.payload.len()).sum::<usize>() / 125;
        println!("{s:3}s video {:3} on time {on_time:3} headroom {:5}..{:5} ms, max ts gap {gap:5} ms, {kbit:6} kbit; audio {}", v.len(),
            head.iter().min().unwrap_or(&0), head.iter().max().unwrap_or(&0), r.audio.len() - seen.1);
        seen.1 = r.audio.len();
        r.video.clear();
        seen.0 = 0;
    }
    stop.request();
    println!("{:?}", session.join().unwrap());
    for t in threads {
        t.join().unwrap();
    }
}
