//! A reader for the raw frames ffmpeg writes as NUT: one video stream
//! whose frames all have the same size.
//!
//! NUT gives every frame's timestamp and, unlike Matroska, comes out of
//! ffmpeg as soon as the frame is there, not with the next one.
//!
//! Source: the NUT Open Container Format, version 3
//! (<https://ffmpeg.org/~michael/nut.txt>).

use std::io::Read;

use crate::error::{Error, Result};

const FILE_ID: &[u8] = b"nut/multimedia container\0";
const MAIN: u64 = 0x4e4d_7a56_1f5f_04ad;
const STREAM: u64 = 0x4e53_1140_5bf2_f9db;
const SYNCPOINT: u64 = 0x4e4b_e4ad_eeca_4569;
/// Longer than any header of ffmpeg's.
const MAX_PACKET: u64 = 1 << 20;

// Frame flags.
const CODED_PTS: u64 = 8;
const STREAM_ID: u64 = 16;
const SIZE_MSB: u64 = 32;
const CHECKSUM: u64 = 64;
const CODED: u64 = 4096;
const INVALID: u64 = 8192;
const HEADER: u64 = 1024;
/// Those that ffmpeg does not use in version 3: reserved fields, side data
/// and match times.
const UNEXPECTED: u64 = 128 | 256 | 2048 | INVALID;

/// What a frame's first byte stands for.
#[derive(Clone, Copy, Default)]
struct Code {
    flags: u64,
    pts_delta: i64,
    size_mul: u64,
    size_lsb: u64,
}

pub struct NutReader<R> {
    input: R,
    codes: Vec<Code>,
    /// A tick is `num / den` seconds.
    time_base: (u64, u64),
    time_base_count: u64,
    /// How many low bits of a timestamp are written.
    pts_shift: u32,
    last_pts: i64,
}

impl<R: Read> NutReader<R> {
    /// Reads up to the first frame's header.
    pub fn new(mut input: R) -> Result<NutReader<R>> {
        let mut id = [0; FILE_ID.len()];
        read(&mut input, &mut id)?;
        if id != FILE_ID {
            return Err(Error::malformed("ffmpeg wrote no NUT"));
        }
        Ok(NutReader {
            input,
            codes: Vec::new(),
            time_base: (0, 1),
            time_base_count: 1,
            pts_shift: 0,
            last_pts: 0,
        })
    }

    /// Reads the next frame's header: its timestamp in microseconds and its
    /// size. `None` at the end.
    pub fn next(&mut self) -> Result<Option<(u64, usize)>> {
        loop {
            let mut code = [0];
            if self.input.read(&mut code).map_err(read_error)? == 0 {
                return Ok(None);
            }
            if code[0] == b'N' {
                self.packet()?;
                continue;
            }
            let malformed = || Error::malformed("nut: unexpected frame");
            let code = *self.codes.get(usize::from(code[0])).ok_or_else(malformed)?;
            let input = &mut self.input;
            let mut flags = code.flags;
            if flags & CODED != 0 {
                flags ^= varint(input)?;
            }
            if flags & UNEXPECTED != 0 || (flags & STREAM_ID != 0 && varint(input)? != 0) {
                return Err(malformed());
            }
            self.last_pts = if flags & CODED_PTS != 0 {
                let coded = varint(input)? as i64;
                self.full_pts(coded)
            } else {
                self.last_pts.saturating_add(code.pts_delta)
            };
            let input = &mut self.input;
            let msb = match flags & SIZE_MSB {
                0 => 0,
                _ => varint(input)?,
            };
            // Only frames up to 4096 bytes have a header that is left out.
            if flags & HEADER != 0 && varint(input)? != 0 {
                return Err(malformed());
            }
            if flags & CHECKSUM != 0 {
                read(input, &mut [0; 4])?;
            }
            let size = code.size_mul.saturating_mul(msb) + code.size_lsb;
            let (num, den) = self.time_base;
            let us = self.last_pts.max(0) as u128 * u128::from(num) * 1_000_000 / u128::from(den);
            return Ok(Some((us as u64, size as usize)));
        }
    }

    /// Reads the data of the frame whose header [`next`](Self::next) read.
    pub fn read_frame(&mut self, frame: &mut [u8]) -> Result<()> {
        read(&mut self.input, frame)
    }

    /// The timestamp near the last one whose low bits are `coded`, or, when
    /// it is far from it, all of it above them.
    fn full_pts(&self, coded: i64) -> i64 {
        let range = 1i64 << self.pts_shift;
        if coded >= range {
            return coded - range;
        }
        let delta = self.last_pts - (range - 1) / 2;
        ((coded - delta) & (range - 1)) + delta
    }

    /// Reads a packet that is no frame, after its first byte.
    fn packet(&mut self) -> Result<()> {
        let mut code = *b"N\0\0\0\0\0\0\0";
        read(&mut self.input, &mut code[1..])?;
        let size = varint(&mut self.input)?;
        if size > MAX_PACKET {
            return Err(Error::malformed("nut: oversized packet"));
        }
        if size > 4096 {
            read(&mut self.input, &mut [0; 4])?;
        }
        let mut data = vec![0; size as usize];
        read(&mut self.input, &mut data)?;
        let data = &mut &data[..];
        match u64::from_be_bytes(code) {
            MAIN => self.main_header(data),
            STREAM => self.stream_header(data),
            SYNCPOINT => {
                self.last_pts = (varint(data)? / self.time_base_count) as i64;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn main_header(&mut self, data: &mut &[u8]) -> Result<()> {
        let version = varint(data)?;
        let streams = varint(data)?;
        if version != 3 || streams != 1 {
            return Err(Error::unsupported(format!(
                "nut: version {version} with {streams} streams"
            )));
        }
        let _max_distance = varint(data)?;
        self.time_base_count = varint(data)?;
        for i in 0..self.time_base_count {
            let time_base = (varint(data)?, varint(data)?);
            if i == 0 {
                self.time_base = time_base;
            }
        }
        if self.time_base_count == 0 || self.time_base.1 == 0 {
            return Err(Error::malformed("nut: no time base"));
        }
        self.codes.clear();
        let mut code = Code {
            size_mul: 1,
            ..Code::default()
        };
        // Fields that are not there keep their value, but for these three.
        while self.codes.len() < 256 {
            code.flags = varint(data)?;
            let fields = varint(data)?;
            if fields > 0 {
                code.pts_delta = signed(varint(data)?);
            }
            if fields > 1 {
                code.size_mul = varint(data)?;
            }
            if fields > 2 {
                let _stream = varint(data)?;
            }
            code.size_lsb = if fields > 3 { varint(data)? } else { 0 };
            if fields > 4 {
                let _reserved = varint(data)?;
            }
            let count = match fields {
                6.. => varint(data)?,
                _ => code.size_mul.saturating_sub(code.size_lsb),
            };
            for _ in 6..fields {
                let _match_time_or_header = varint(data)?;
            }
            if count == 0 || count > 256 {
                return Err(Error::malformed("nut: bad frame codes"));
            }
            for i in 0..count {
                // Packets start with it.
                if self.codes.len() == usize::from(b'N') {
                    self.codes.push(Code {
                        flags: INVALID,
                        ..Code::default()
                    });
                }
                self.codes.push(Code {
                    size_lsb: code.size_lsb + i,
                    ..code
                });
            }
        }
        Ok(())
    }

    fn stream_header(&mut self, data: &mut &[u8]) -> Result<()> {
        let (_id, _class) = (varint(data)?, varint(data)?);
        let codec = varint(data)?;
        read(data, &mut vec![0; codec.min(16) as usize])?;
        let _time_base = varint(data)?;
        self.pts_shift = varint(data)?.min(32) as u32;
        Ok(())
    }
}

fn read_error(e: std::io::Error) -> Error {
    Error::io("read from ffmpeg", e)
}

fn read(input: &mut impl Read, buf: &mut [u8]) -> Result<()> {
    input.read_exact(buf).map_err(read_error)
}

fn varint(input: &mut impl Read) -> Result<u64> {
    let mut value = 0u64;
    // As many as a u64 can have.
    for _ in 0..10 {
        let mut byte = [0];
        read(input, &mut byte)?;
        value = value << 7 | u64::from(byte[0] & 0x7f);
        if byte[0] & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(Error::malformed("nut: bad number"))
}

fn signed(v: u64) -> i64 {
    let v = v.wrapping_add(1);
    let half = (v >> 1) as i64;
    if v & 1 == 1 {
        -half
    } else {
        half
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::ffmpeg::{command, tests::real_ffmpeg};

    /// What ffmpeg writes for frames at these times (in seconds).
    fn frames(expr: &str, count: usize) -> Option<Vec<u64>> {
        let (bin, _) = real_ffmpeg()?;
        let source = format!("testsrc2=s=160x90:r=1,settb=1/90000,setpts='{expr}'");
        let out = command(&bin)
            .args(["-v", "error", "-f", "lavfi", "-i", &source])
            .args(["-frames:v", &count.to_string(), "-fps_mode", "passthrough"])
            .args(["-enc_time_base", "1/90000", "-c:v", "rawvideo"])
            .args(["-pix_fmt", "bgr0", "-f", "nut", "pipe:1"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let mut reader = NutReader::new(&out.stdout[..]).unwrap();
        let (mut times, mut frame) = (Vec::new(), vec![0; 160 * 90 * 4]);
        while let Some((us, size)) = reader.next().unwrap() {
            assert_eq!(size, frame.len());
            reader.read_frame(&mut frame).unwrap();
            // Opaque pixels: it starts at the right byte.
            assert!(frame.chunks(4).all(|p| p[3] == 255));
            times.push(us);
        }
        // Cut short, it is an error and not a frame.
        let cut = &out.stdout[..out.stdout.len() / 2];
        let mut reader = NutReader::new(cut).unwrap();
        while let Ok(Some(_)) = reader.next() {
            if reader.read_frame(&mut frame).is_err() {
                return Some(times);
            }
        }
        panic!("the end is missing");
    }

    #[test]
    fn times_and_frames() {
        // At 60 fps, and with longer and longer pauses.
        if let Some(times) = frames("N*1500", 100) {
            let wanted: Vec<u64> = (0..100).map(|n| n * 1_000_000 / 60).collect();
            assert_eq!(times, wanted);
        }
        if let Some(times) = frames("N*N*N*9000", 20) {
            let wanted: Vec<u64> = (0..20).map(|n| n * n * n * 100_000).collect();
            assert_eq!(times, wanted);
        }
    }

    #[test]
    fn numbers() {
        assert_eq!(varint(&mut &[0x81, 0x00][..]).unwrap(), 128);
        assert!(varint(&mut &[0xff; 20][..]).is_err());
        assert!(varint(&mut &[][..]).is_err());
        assert_eq!([0, 1, 2, 3, 4].map(signed), [0, 1, -1, 2, -2]);
        assert!(NutReader::new(&[0; 100][..]).is_err());
    }
}
