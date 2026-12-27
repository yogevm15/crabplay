//! What the tests of the encoders and muxers share: something to encode, and
//! ffmpeg to tell what came out.

#[cfg(feature = "ffmpeg")]
use crate::media::{
    ffmpeg::{command, locate_sibling, tests::real_ffmpeg},
    h264::AvcConfig,
    mkv,
};

/// A stereo chord that swells and fades, different on both sides.
pub fn chord(rate: u32, samples: usize) -> Vec<i16> {
    let wave = |i: usize, hz: f64| (i as f64 * hz * std::f64::consts::TAU / f64::from(rate)).sin();
    (0..samples)
        .flat_map(|i| {
            let level = 0.6 + 0.4 * wave(i, 3.0);
            let left = wave(i, 440.0) * 6000.0 + wave(i, 3000.0) * 2500.0;
            let right = wave(i, 660.0) * 6000.0 + wave(i, 9000.0) * 1500.0;
            [left, right].map(|s| (s * level) as i16)
        })
        .collect()
}

/// How close `decoded` is to the beginning of `original`, in dB: signal to
/// noise. A shift by one sample shows.
pub fn snr(original: &[i16], decoded: &[i16]) -> f64 {
    assert!(decoded.len() <= original.len());
    let (mut signal, mut noise) = (0.0, 0.0);
    for (a, b) in original.iter().zip(decoded) {
        signal += f64::from(*a).powi(2);
        noise += (f64::from(*a) - f64::from(*b)).powi(2);
    }
    10.0 * (signal / noise).log10()
}

/// A moving picture as ffmpeg encodes it with these options: 100 frames.
#[cfg(feature = "ffmpeg")]
pub fn h264(options: &[&str]) -> Option<(AvcConfig, Vec<mkv::Frame>)> {
    let (bin, _) = real_ffmpeg()?;
    let out = command(&bin)
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .args(["testsrc2=s=640x360:r=25:d=4", "-c:v", "libx264"])
        .args(options)
        .args(["-f", "matroska", "-"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let mut demuxer = mkv::Demuxer::new(&out.stdout[..]).unwrap();
    let config = AvcConfig::parse(&demuxer.tracks()[0].codec_private).unwrap();
    let mut frames = Vec::new();
    while let Some(frame) = demuxer.next_frame().unwrap() {
        frames.push(frame);
    }
    assert_eq!(frames.len(), 100);
    Some((config, frames))
}

/// What ffmpeg or ffprobe (`program`) writes with these options about a file
/// of `data`. It must not complain about anything.
#[cfg(feature = "ffmpeg")]
pub fn read_back(program: &str, data: &[u8], options: &str) -> Vec<u8> {
    use std::io::Write;
    use std::process::Stdio;
    let program = locate_sibling(&real_ffmpeg().unwrap().0, program).unwrap();
    let mut child = command(&program)
        .args(["-v", "warning", "-i", "pipe:0"])
        .args(options.split(' '))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let out = std::thread::scope(|s| {
        s.spawn(move || stdin.write_all(data));
        child.wait_with_output().unwrap()
    });
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert!(out.status.success());
    out.stdout
}

/// The packets that ffprobe finds, sorted: stream, timestamp, and whether it
/// is a keyframe.
#[cfg(feature = "ffmpeg")]
pub fn packets(data: &[u8]) -> Vec<(usize, u64, bool)> {
    let show = "-show_entries packet=stream_index,pts,flags -of csv=p=0";
    let mut packets: Vec<_> = String::from_utf8(read_back("ffprobe", data, show))
        .unwrap()
        .lines()
        .map(|line| {
            let mut fields = line.split(',');
            let mut number = || fields.next().unwrap().parse().unwrap();
            let (stream, pts) = (number() as usize, number());
            (stream, pts, fields.next().unwrap().starts_with('K'))
        })
        .collect();
    packets.sort_unstable();
    packets
}
