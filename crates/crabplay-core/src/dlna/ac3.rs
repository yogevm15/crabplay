//! AC-3 instead of AAC, which some TVs and players from before 2013 do not
//! know in a transport stream. ffmpeg makes it of the finished stream, in a
//! twentieth of a second, and leaves the pictures and all times as they are.

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ChildStdout;

use crate::error::{Error, Result};
use crate::log::Level;
use crate::media::ffmpeg::{self, Process};
use crate::net::serve::Body;

/// From standard input to standard output, each frame at once.
const ARGS: &str = "-hide_banner -nostats -loglevel warning -probesize 32 -analyzeduration 0 \
     -f mpegts -i pipe:0 -map 0 -c:v copy -c:a ac3 -b:a 192k -copyts -muxdelay 0.3 \
     -muxpreload 0 -pes_payload_size 0 -flush_packets 1 -f mpegts pipe:1";

/// Whether there is an ffmpeg to do that.
pub fn is_available() -> bool {
    ffmpeg::locate(None).is_ok()
}

/// A transport stream with AAC that is sent with AC-3.
pub struct WithAc3<B> {
    ffmpeg: PathBuf,
    stream: B,
}

impl<B: Body> WithAc3<B> {
    pub fn new(stream: B) -> Result<WithAc3<B>> {
        let ffmpeg = ffmpeg::locate(None)?;
        Ok(WithAc3 { ffmpeg, stream })
    }
}

impl<B: Body> Body for WithAc3<B> {
    fn size(&self) -> Option<u64> {
        None
    }

    fn open(&self, from: u64) -> Result<Box<dyn Read + Send>> {
        let mut stream = self.stream.open(from)?;
        let args: Vec<OsString> = ARGS.split_whitespace().map(OsString::from).collect();
        let (mut process, mut input) = Process::spawn_fed(&self.ffmpeg, &args, Level::Debug)?;
        let out = process
            .take_stdout()
            .ok_or_else(|| Error::process("ffmpeg stdout not piped"))?;
        // It ends with the stream, or when ffmpeg is gone.
        std::thread::Builder::new()
            .name("dlna-ac3".into())
            .spawn(move || io::copy(&mut stream, &mut input))
            .map_err(|e| Error::io("feed ffmpeg", e))?;
        Ok(Box::new(Output {
            out,
            _process: process,
        }))
    }
}

/// What ffmpeg writes. Dropping it ends ffmpeg.
struct Output {
    // Dropped first: ffmpeg cannot be stuck writing.
    out: ChildStdout,
    _process: Process,
}

impl Read for Output {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.out.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::super::formats::{live_forms, Formats};
    use super::super::live::{Kind, Stream};
    use super::*;
    use crate::media::ffmpeg::tests::real_ffmpeg;
    use crate::session::contract::{picture, video, FPS};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// The pictures come through at once, and with sound that is made of
    /// silence here.
    #[test]
    fn a_stream_with_ac3() {
        if real_ffmpeg().is_none() {
            return;
        }
        let stream = Arc::new(Stream::new());
        let form = live_forms(&Formats::default(), true, true)[3];
        let offer = stream.offer(form, &video(), Arc::default()).unwrap();
        let mut reader = WithAc3::new(offer).unwrap().open(0).unwrap();
        let source = stream.clone();
        std::thread::spawn(move || {
            let silence = super::super::screen::silence().unwrap();
            let start = 900_000;
            for n in 0..2 * FPS {
                let keyframe = n % 15 == 0;
                let data = picture(n, keyframe, 100).data;
                let now = Instant::now();
                source.push(
                    now,
                    Kind::Picture { keyframe },
                    start + u64::from(n * 3000),
                    data,
                );
                for part in 0..2 {
                    let at = start + u64::from(n * 3000) + part * 1500;
                    source.push(now, Kind::Sound, at, silence.clone().into());
                }
            }
            // It ends the connections at once.
            std::thread::sleep(Duration::from_millis(500));
            source.close();
        });
        let mut data = Vec::new();
        reader.read_to_end(&mut data).unwrap();
        let starts = |id: [u8; 4]| data.windows(4).filter(|w| *w == id).count();
        // PES packets of pictures, and AC-3 with its sync word.
        assert_eq!(starts([0, 0, 1, 0xe0]), 2 * FPS as usize);
        let ac3 = data.windows(5).filter(|w| w[..2] == [0x0b, 0x77]).count();
        assert!(ac3 > 30, "{ac3}");
    }
}
