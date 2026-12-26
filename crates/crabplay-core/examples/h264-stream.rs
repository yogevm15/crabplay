//! Streams pre-encoded H.264 (and PCM) through [`crabplay_core::stream`], the
//! way the Android client does with MediaCodec: ffmpeg encodes a test
//! pattern to an Annex B elementary stream (no B-frames), this program
//! splits it into access units and writes them with their pts. (It cannot
//! make keyframes on demand like MediaCodec; there is one every second.)
//!
//! ```text
//! cargo run --release --example h264-stream -- "Living Room" [seconds]
//! ```

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crabplay_core::{ConfigFormat, Options, Stream, Written, H264};

const W: u32 = 1280;
const H: u32 = 720;
const FPS: u32 = 30;

fn main() -> crabplay_core::Result<()> {
    let mut args = std::env::args().skip(1);
    let to = args.next().expect("usage: h264-stream RECEIVER [seconds]");
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(10);

    let mut s = crabplay_core::stream(Options::new().to(to).h264(W, H, FPS).audio(44_100, 2))?;
    let audio = s.audio_writer();
    // A 440 Hz tone, 10 ms at a time, on its own thread (as AudioRecord).
    let tone = std::thread::spawn(move || {
        let t0 = Instant::now();
        let mut phase = 0.0f32;
        let mut n = 0u64;
        while t0.elapsed() < Duration::from_secs(secs) {
            let mut pcm = Vec::with_capacity(882);
            for _ in 0..441 {
                let v = (phase.sin() * 6000.0) as i16;
                pcm.push(v);
                pcm.push(v);
                phase += 2.0 * std::f32::consts::PI * 440.0 / 44_100.0;
            }
            audio.write(&pcm);
            n += 1;
            let due = t0 + Duration::from_millis(n * 10);
            if let Some(w) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(w);
            }
        }
    });

    // Encodes in real time, so only once the receiver is connected.
    let mut ffmpeg = Command::new("ffmpeg")
        .args("-hide_banner -loglevel error -re -f lavfi -i".split(' '))
        .arg(format!("testsrc2=size={W}x{H}:rate={FPS}:duration={secs}"))
        .args("-c:v libx264 -preset veryfast -tune zerolatency -bf 0".split(' '))
        .args(["-g", &FPS.to_string(), "-f", "h264", "pipe:1"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("ffmpeg");
    let sent = send(ffmpeg.stdout.take().expect("stdout"), &mut s);
    let _ = tone.join();
    let _ = ffmpeg.wait();
    eprintln!("sent {} access units", sent?);
    eprintln!("{:?}", s.finish()?);
    Ok(())
}

/// Writes the elementary stream `h264` to `s` until it ends; returns how
/// many access units it took.
fn send(mut h264: impl Read, s: &mut Stream) -> crabplay_core::Result<u64> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    let (mut frames, mut config_sent) = (0u64, false);
    loop {
        let n = h264.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            return Ok(frames);
        }
        buf.extend_from_slice(&chunk[..n]);
        // Access units end where the next one's first slice or SPS begins.
        while let Some((au, rest)) = split_au(&buf) {
            let (has_sps, idr) = nal_kinds(&au);
            if has_sps && !config_sent {
                s.write_h264_config(&au, ConfigFormat::AnnexB)?;
                config_sent = true;
            }
            // The clock of the audio writer.
            let pts = s.elapsed();
            if s.write_h264(&au, H264::new(pts, idr, true))? == Written::Queued {
                frames += 1;
            }
            buf = rest;
        }
    }
}

/// Start codes (offset of the NAL header) in `b`.
fn nal_starts(b: &[u8]) -> Vec<usize> {
    let mut v = Vec::new();
    let mut i = 0;
    while i + 3 < b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            v.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    v
}

/// The first complete access unit of `b` and the rest.
fn split_au(b: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let starts = nal_starts(b);
    let mut seen_slice = false;
    for &s in &starts {
        let t = b[s] & 0x1f;
        let first_mb_zero = b.get(s + 1).is_some_and(|x| x & 0x80 != 0);
        let begins_au = matches!(t, 7..=9) || ((t == 1 || t == 5) && first_mb_zero);
        if begins_au && seen_slice {
            let cut = s - 3 - usize::from(s >= 4 && b[s - 4] == 0);
            return Some((b[..cut].to_vec(), b[cut..].to_vec()));
        }
        if t == 1 || t == 5 {
            seen_slice = true;
        }
    }
    None
}

/// (has an SPS, has an IDR slice).
fn nal_kinds(au: &[u8]) -> (bool, bool) {
    let mut sps = false;
    let mut idr = false;
    for s in nal_starts(au) {
        match au[s] & 0x1f {
            7 => sps = true,
            5 => idr = true,
            _ => {}
        }
    }
    (sps, idr)
}
