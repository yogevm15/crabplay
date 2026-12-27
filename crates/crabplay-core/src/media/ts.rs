//! MPEG-TS muxer for a live H.264 stream with sound or without, for
//! Miracast (in RTP) and DLNA (over HTTP).
//!
//! It keeps nothing back: an access unit in, its packets out.
//!
//! All times are in 90 kHz ticks on one clock of the caller's. `now` is
//! that clock when the packets leave and becomes the PCR, by which the
//! receiver sets its own; a timestamp has to be later, by as much as
//! capturing, encoding and sending may take.
//!
//! Sources: ISO/IEC 13818-1 §2.4.3 (packets, adaptation field, PES),
//! §2.4.4 (PAT, PMT), §2.6.64 and §2.6.66 (AVC descriptors), Annex A (CRC);
//! Miracast Specification 2.3, Annexes B and D (PIDs, LPCM).

use crate::error::Result;
use crate::media::h264::{self, nal_type, AvcConfig};

/// The size of a packet. RTP carries seven at a time.
pub const PACKET: usize = 188;

/// The PIDs that Miracast prescribes, and several TVs insist on; DLNA leaves
/// them open.
const PAT: u16 = 0x0000;
const PMT: u16 = 0x0100;
const PCR: u16 = 0x1000;
const VIDEO: u16 = 0x1011;
const SOUND: u16 = 0x1100;

/// Tables and PCR come again after this time. They wait for the next frame,
/// and no more than 100 ms may pass.
const REPEAT: u64 = 90 * 50;

const TIME_MASK: u64 = (1 << 33) - 1;

/// What a sound frame is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sound {
    /// An AAC-LC frame with its ADTS header.
    Aac,
    /// Miracast's LPCM: 480 stereo samples at 48 kHz, 16 bits, big-endian.
    #[cfg_attr(not(test), expect(dead_code, reason = "Miracast is not there yet"))]
    Lpcm,
}

/// Where the PCR goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pcr {
    /// Into the first packet of each picture, as most streams have it.
    WithVideo,
    /// Into packets of its own, as Miracast wants it.
    #[cfg_attr(not(test), expect(dead_code, reason = "Miracast is not there yet"))]
    Alone,
}

/// A PID and its continuity counter.
#[derive(Debug)]
struct Pid {
    id: u16,
    next: u8,
}

pub struct Muxer {
    /// Profile and level for the PMT, and the parameter sets.
    config: AvcConfig,
    sound: Option<Sound>,
    pcr: Pcr,
    pat: Pid,
    pmt: Pid,
    video: Pid,
    audio: Pid,
    /// The latest `now`: the PCR never goes back.
    clock: u64,
    /// When the tables and the PCR were last written.
    tables_at: Option<u64>,
    pcr_at: Option<u64>,
}

impl Muxer {
    /// `config` is the stream's `avcC` record. `sound` is announced from the
    /// first packet on and cannot change: receivers do not expect new tables.
    pub fn new(config: AvcConfig, sound: Option<Sound>, pcr: Pcr) -> Muxer {
        let pid = |id| Pid { id, next: 0 };
        Muxer {
            config,
            sound,
            pcr,
            pat: pid(PAT),
            pmt: pid(PMT),
            video: pid(VIDEO),
            audio: pid(SOUND),
            clock: 0,
            tables_at: None,
            pcr_at: None,
        }
    }

    /// Appends an access unit with 4-byte NAL lengths and no B-frames.
    pub fn video(&mut self, au: &[u8], pts: u64, now: u64, out: &mut Vec<u8>) -> Result<()> {
        let mut pes = pes_header(0xe0, true, pts, 0);
        let keyframe = annex_b(au, &self.config, &mut pes)?;
        set_pes_length(&mut pes);
        self.clock = self.clock.max(now);
        // Receivers start at a keyframe and need the tables for it.
        if keyframe || self.is_due(self.tables_at) {
            self.write_tables(out);
        }
        let mut pcr = None;
        match self.pcr {
            Pcr::WithVideo => {
                pcr = Some(self.clock);
                self.pcr_at = pcr;
            }
            Pcr::Alone if self.is_due(self.pcr_at) => self.write_pcr(out),
            Pcr::Alone => {}
        }
        self.video.write(&pes, keyframe, pcr, out);
        Ok(())
    }

    /// Appends one frame of the kind announced.
    pub fn audio(&mut self, frame: &[u8], pts: u64, now: u64, out: &mut Vec<u8>) {
        let Some(sound) = self.sound else { return };
        self.tick(now, out);
        let mut pes = match sound {
            Sound::Aac => pes_header(0xc0, true, pts, 0),
            Sound::Lpcm => {
                let mut pes = pes_header(0xbd, false, pts, 2);
                // The sub-stream, the number of access units (80 samples
                // each), no emphasis, then: 16 bits, 48 kHz, stereo.
                pes.extend([0xa0, (frame.len() / 320) as u8, 0x00, 0x11]);
                pes
            }
        };
        pes.extend_from_slice(frame);
        set_pes_length(&mut pes);
        self.audio.write(&pes, false, None, out);
    }

    /// Appends the tables and the PCR if it is time for them. To be called
    /// every 50 ms while there is nothing else to send.
    pub fn tick(&mut self, now: u64, out: &mut Vec<u8>) {
        self.clock = self.clock.max(now);
        if self.is_due(self.tables_at) {
            self.write_tables(out);
        }
        if self.is_due(self.pcr_at) {
            self.write_pcr(out);
        }
    }

    fn is_due(&self, last: Option<u64>) -> bool {
        last.is_none_or(|at| self.clock - at >= REPEAT)
    }

    fn write_tables(&mut self, out: &mut Vec<u8>) {
        // Transport stream 1, version 0, section 0 of 0; program 1.
        let mut pat = vec![0x00, 0, 0, 0x00, 0x01, 0xc1, 0, 0, 0x00, 0x01];
        pat.extend(reserved_pid(PMT));
        self.pat.write_section(pat, out);

        let mut pmt = vec![0x02, 0, 0, 0x00, 0x01, 0xc1, 0, 0];
        pmt.extend(reserved_pid(match self.pcr {
            Pcr::WithVideo => VIDEO,
            Pcr::Alone => PCR,
        }));
        pmt.extend([0xf0, 0]);
        // The AVC video descriptor, and the timing and HRD descriptor, which
        // Miracast demands.
        let c = &self.config;
        let level = [c.profile_idc, c.profile_compatibility, c.level_idc];
        let avc = [&[0x28, 4], &level[..], &[0x3f, 0x2a, 2, 0x7e, 0x1f]].concat();
        put_stream(&mut pmt, 0x1b, VIDEO, &avc);
        match self.sound {
            Some(Sound::Aac) => put_stream(&mut pmt, 0x0f, SOUND, &[]),
            // 48 kHz and 16 bits, stereo.
            Some(Sound::Lpcm) => put_stream(&mut pmt, 0x83, SOUND, &[0x83, 2, 0x46, 0x2f]),
            None => {}
        }
        self.pmt.write_section(pmt, out);
        self.tables_at = Some(self.clock);
    }

    /// A packet with nothing but the PCR.
    fn write_pcr(&mut self, out: &mut Vec<u8>) {
        // The counter stays where it is in packets without payload.
        let (pid, counter) = match self.pcr {
            Pcr::WithVideo => (VIDEO, self.video.next.wrapping_sub(1) & 0x0f),
            Pcr::Alone => (PCR, 0),
        };
        let start = out.len();
        out.extend([0x47, (pid >> 8) as u8, pid as u8, 0x20 | counter, 183, 0x10]);
        out.extend(pcr_field(self.clock));
        out.resize(start + PACKET, 0xff);
        self.pcr_at = Some(self.clock);
    }
}

impl Pid {
    /// Writes the start of a packet with payload; the adaptation field
    /// follows if there is one.
    fn write_header(&mut self, first: bool, adaptation: bool, out: &mut Vec<u8>) {
        out.extend([
            0x47,
            u8::from(first) << 6 | (self.id >> 8) as u8,
            self.id as u8,
            u8::from(adaptation) << 5 | 0x10 | self.next,
        ]);
        self.next = (self.next + 1) & 0x0f;
    }

    /// A table that fits into one packet. Its length is filled in.
    fn write_section(&mut self, mut section: Vec<u8>, out: &mut Vec<u8>) {
        let len = section.len() - 3 + 4;
        section[1] = 0xb0 | (len >> 8) as u8;
        section[2] = len as u8;
        section.extend(crc32(&section).to_be_bytes());
        let start = out.len();
        self.write_header(true, false, out);
        out.push(0);
        out.extend_from_slice(&section);
        debug_assert!(out.len() <= start + PACKET);
        out.resize(start + PACKET, 0xff);
    }

    /// Cuts a PES packet into transport packets. The last one is filled up
    /// by its adaptation field.
    fn write(&mut self, pes: &[u8], random_access: bool, pcr: Option<u64>, out: &mut Vec<u8>) {
        // The first packet's adaptation field, without its length.
        let mut field = Vec::new();
        if random_access || pcr.is_some() {
            field.push(u8::from(random_access) << 6 | u8::from(pcr.is_some()) << 4);
            field.extend(pcr.map(pcr_field).into_iter().flatten());
        }
        let mut rest = pes;
        while !rest.is_empty() {
            let start = out.len();
            let needed = field.len() + usize::from(!field.is_empty());
            let (payload, after) = rest.split_at(rest.len().min(PACKET - 4 - needed));
            let adaptation = PACKET - 4 - payload.len();
            self.write_header(rest.len() == pes.len(), adaptation > 0, out);
            if adaptation > 0 {
                out.push(adaptation as u8 - 1);
            }
            if adaptation > 1 && field.is_empty() {
                field.push(0);
            }
            out.append(&mut field);
            out.resize(start + 4 + adaptation, 0xff);
            out.extend_from_slice(payload);
            rest = after;
        }
    }
}

/// A PID after three reserved bits.
fn reserved_pid(pid: u16) -> [u8; 2] {
    (0xe000 | pid).to_be_bytes()
}

fn put_stream(pmt: &mut Vec<u8>, stream_type: u8, pid: u16, descriptors: &[u8]) {
    pmt.push(stream_type);
    pmt.extend(reserved_pid(pid));
    pmt.extend([0xf0, descriptors.len() as u8]);
    pmt.extend_from_slice(descriptors);
}

/// The PCR: 33 bits at 90 kHz, 6 reserved ones, 9 bits for the 27 MHz part.
fn pcr_field(time: u64) -> [u8; 6] {
    let bits = (time & TIME_MASK) << 15 | 0x3f << 9;
    let mut field = [0; 6];
    field.copy_from_slice(&bits.to_be_bytes()[2..]);
    field
}

/// A PES header with a PTS; its length is still missing. `aligned`: the data
/// begins with an access unit. `stuffing` bytes fill it up.
fn pes_header(stream_id: u8, aligned: bool, pts: u64, stuffing: u8) -> Vec<u8> {
    let pts = pts & TIME_MASK;
    let mut header = vec![0, 0, 1, stream_id, 0, 0];
    header.extend([0x80 | u8::from(aligned) << 2, 0x80, 5 + stuffing]);
    header.push(0x21 | (pts >> 30 << 1) as u8);
    header.extend((((pts >> 15 & 0x7fff) << 1 | 1) as u16).to_be_bytes());
    header.extend((((pts & 0x7fff) << 1 | 1) as u16).to_be_bytes());
    header.resize(header.len() + usize::from(stuffing), 0xff);
    header
}

/// Zero, which only video may have, means "up to the next one".
fn set_pes_length(pes: &mut [u8]) {
    let len = u16::try_from(pes.len() - 6).unwrap_or(0);
    pes[4..6].copy_from_slice(&len.to_be_bytes());
}

/// Appends an access unit with start codes, an access unit delimiter in
/// front, and the parameter sets of `config` if it is a keyframe that brings
/// none. Returns whether it is a keyframe.
pub fn annex_b(au: &[u8], config: &AvcConfig, out: &mut Vec<u8>) -> Result<bool> {
    let (mut keyframe, mut has_sps) = (false, false);
    for nal in h264::avcc_nals(au, 4) {
        let kind = h264::nal_unit_type(nal?);
        keyframe |= kind == Some(nal_type::IDR);
        has_sps |= kind == Some(nal_type::SPS);
    }
    let mut put = |nal: &[u8]| {
        out.extend([0, 0, 0, 1]);
        out.extend_from_slice(nal);
    };
    put(&[nal_type::AUD, 0xf0]);
    if keyframe && !has_sps {
        config
            .sps
            .iter()
            .chain(&config.pps)
            .for_each(|nal| put(nal));
    }
    h264::avcc_nals(au, 4)
        .flatten()
        .filter(|nal| h264::nal_unit_type(nal) != Some(nal_type::AUD))
        .for_each(put);
    Ok(keyframe)
}

fn crc32(data: &[u8]) -> u32 {
    data.iter().fold(!0, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte) << 24, |crc, _| {
            (crc << 1) ^ ((crc >> 31) * 0x04c1_1db7)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::fuzz::Rng;

    fn config() -> AvcConfig {
        AvcConfig {
            profile_idc: 0x4d,
            profile_compatibility: 0x40,
            level_idc: 0x1f,
            length_size: 4,
            sps: vec![vec![0x67, 0x4d, 0x40, 0x1f]],
            pps: vec![vec![0x68, 0xee]],
            ext: None,
        }
    }

    fn au(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|n| [&(n.len() as u32).to_be_bytes(), *n].concat())
            .collect()
    }

    /// What a receiver makes of a stream. Checks each packet's form and
    /// that the counters show no loss.
    #[derive(Default)]
    struct Received {
        /// PID, random access flag, and the packet's own data, per PES
        /// packet or section.
        units: Vec<(u16, bool, Vec<u8>)>,
        pcrs: Vec<(u16, u64)>,
    }

    fn receive(ts: &[u8]) -> Received {
        let mut received = Received::default();
        let mut counters = std::collections::HashMap::new();
        assert!(ts.len().is_multiple_of(PACKET));
        for p in ts.chunks(PACKET) {
            assert_eq!(p[0], 0x47);
            let pid = u16::from_be_bytes([p[1], p[2]]) & 0x1fff;
            let (field, payload) = match p[3] >> 4 {
                1 => (&[][..], &p[4..]),
                2 | 3 => p[5..].split_at(usize::from(p[4])),
                other => panic!("adaptation field control {other}"),
            };
            let flags = field.first().copied().unwrap_or(0);
            if flags & 0x10 != 0 {
                let f = &field[1..7];
                let base = u32::from_be_bytes([f[0], f[1], f[2], f[3]]);
                let pcr = u64::from(base) << 1 | u64::from(f[4] >> 7);
                received.pcrs.push((pid, pcr));
            }
            let used = if flags & 0x10 != 0 { 7 } else { 1 };
            assert!(field.iter().skip(used).all(|b| *b == 0xff), "{field:?}");
            let has_payload = p[3] & 0x10 != 0;
            assert_eq!(has_payload, !payload.is_empty());
            if !has_payload {
                continue;
            }
            let expected = counters.insert(pid, (p[3] + 1) & 0x0f);
            let in_order = expected.is_none_or(|e| e == p[3] & 0x0f);
            assert!(in_order, "counter of {pid:#x}");
            if p[1] & 0x40 != 0 {
                let unit = (pid, flags & 0x40 != 0, Vec::new());
                received.units.push(unit);
            }
            let unit = received.units.iter_mut().rfind(|u| u.0 == pid);
            unit.unwrap().2.extend_from_slice(payload);
        }
        received
    }

    /// The PTS and the data of a PES packet, whose length has to fit.
    fn pes(unit: &[u8]) -> (u64, &[u8]) {
        assert_eq!(unit[..3], [0, 0, 1]);
        let len = usize::from(u16::from_be_bytes([unit[4], unit[5]]));
        assert!(len == unit.len() - 6 || len == 0 && unit.len() - 6 > 0xffff);
        let t = &unit[9..14];
        let pts = u64::from(t[0] >> 1 & 7) << 30
            | u64::from(u16::from_be_bytes([t[1], t[2]]) >> 1) << 15
            | u64::from(u16::from_be_bytes([t[3], t[4]]) >> 1);
        assert_eq!((t[0] & 0xf1, t[2] & 1, t[4] & 1), (0x21, 1, 1));
        (pts, &unit[9 + usize::from(unit[8])..])
    }

    fn hex(s: &str) -> Vec<u8> {
        crate::util::hex::decode(&s.replace([' ', '|'], "")).unwrap()
    }

    /// Byte for byte what the specifications ask for.
    #[test]
    fn golden_packets() {
        let mut out = Vec::new();
        let mut m = Muxer::new(config(), Some(Sound::Aac), Pcr::WithVideo);
        let idr = au(&[&[0x65, 1, 2, 3]]);
        m.video(&idr, 99_000, 90_000, &mut out).unwrap();
        let begins = |packet: usize, bytes: &str| {
            let (bytes, packet) = (hex(bytes), &out[packet * PACKET..][..PACKET]);
            assert_eq!(&packet[..bytes.len()], bytes);
            bytes.len()
        };
        let n = begins(
            0,
            "47 40 00 10 00 | 00 B0 0D 00 01 C1 00 00 00 01 E1 00 | E8 F9 5E 7D",
        );
        assert!(out[n..PACKET].iter().all(|b| *b == 0xff));
        begins(
            1,
            "47 41 00 10 00 | 02 B0 21 00 01 C1 00 00 F0 11 F0 00 \
             | 1B F0 11 F0 0A 28 04 4D 40 1F 3F 2A 02 7E 1F | 0F F1 00 F0 00 | B5 6B 78 B4 | FF",
        );
        // The adaptation field fills the packet; PCR 90000.
        begins(2, "47 50 11 30 8D 50 00 00 AF C8 7E 00 FF");
        let tail = "00 00 01 E0 00 24 84 80 05 21 00 07 05 71 | 00 00 00 01 09 F0 \
             | 00 00 00 01 67 4D 40 1F | 00 00 00 01 68 EE | 00 00 00 01 65 01 02 03";
        assert!(out.ends_with(&hex(tail)));

        let mut out = Vec::new();
        let mut m = Muxer::new(config(), Some(Sound::Lpcm), Pcr::Alone);
        m.audio(&[7; 1920], 0, 0, &mut out);
        let packets: Vec<&[u8]> = out.chunks(PACKET).collect();
        assert_eq!(packets.len(), 3 + 11);
        // The PMT has the PCR's PID, and the LPCM with its descriptor.
        assert_eq!(packets[1][13..17], hex("F0 00 F0 00"));
        assert_eq!(packets[1][32..41], hex("83 F1 00 F0 04 83 02 46 2F"));
        assert!(packets[2].starts_with(&hex("47 10 00 20 B7 10 00 00 00 00 7E 00 FF")));
        assert!(packets[3].starts_with(&hex(
            "47 51 00 10 | 00 00 01 BD 07 8E 80 80 07 21 00 01 00 01 FF FF | A0 06 00 11 | 07"
        )));
    }

    #[test]
    fn frames_of_any_size_come_back() {
        let mut rng = Rng::new(1);
        let mut m = Muxer::new(config(), Some(Sound::Aac), Pcr::WithVideo);
        let (mut out, mut sent) = (Vec::new(), Vec::new());
        // Sizes around the end of the first packet, of the later ones, and
        // of what the length field holds; times beyond 33 bits.
        let sizes = (1..600).chain(65_480..65_560).chain([200_000]);
        for (i, size) in sizes.enumerate() {
            let frame: Vec<u8> = (0..size).map(|_| rng.byte() | 1).collect();
            let pts = (1 << 33) - 300 * 3000 + i as u64 * 3000;
            let video = [&[0x61][..], &frame].concat();
            m.video(&au(&[&video]), pts, pts - 9000, &mut out).unwrap();
            sent.push((VIDEO, pts & TIME_MASK, [&[0, 0, 0, 1][..], &video].concat()));
            if size < 8192 {
                m.audio(&frame, pts + 7, pts - 9000, &mut out);
                sent.push((SOUND, (pts + 7) & TIME_MASK, frame));
            }
        }
        let received = receive(&out);
        let units = received.units.iter().filter(|u| u.0 >= VIDEO);
        assert_eq!(units.clone().count(), sent.len());
        for ((pid, _, unit), (sent_pid, sent_pts, data)) in units.zip(&sent) {
            let (pts, body) = pes(unit);
            assert_eq!((pid, pts), (sent_pid, *sent_pts));
            let body = match *pid {
                VIDEO => body.strip_prefix(&[0, 0, 0, 1, 9, 0xf0]).unwrap(),
                _ => body,
            };
            assert!(body == data, "a frame of {} bytes", data.len());
        }
        assert_eq!(
            received.pcrs.last(),
            received.pcrs.iter().rfind(|p| p.0 == VIDEO)
        );
    }

    #[test]
    fn keyframes_can_be_joined_at() {
        let slices: &[&[u8]] = &[&[0x65, 1], &[0x65, 2]];
        let sets: &[&[u8]] = &[&[0x67, 9], &[0x68, 9]];
        let own = [&[&[9, 0x10][..]], sets, slices].concat();
        let mut m = Muxer::new(config(), None, Pcr::Alone);
        let mut out = Vec::new();
        for (i, nals) in [slices, &[&[0x41, 3]], &own].into_iter().enumerate() {
            m.video(&au(nals), 100 + i as u64, i as u64, &mut out)
                .unwrap();
        }
        let received = receive(&out);
        let units: Vec<(u16, bool)> = received.units.iter().map(|u| (u.0, u.1)).collect();
        let key = [(PAT, false), (PMT, false), (VIDEO, true)];
        assert_eq!(units, [&key[..], &[(VIDEO, false)], &key].concat());
        let nals = |unit: usize| -> Vec<&[u8]> {
            h264::annexb_nals(pes(&received.units[unit].2).1).collect()
        };
        // With the parameter sets of the stream, or their own newer ones.
        let aud = &[9, 0xf0][..];
        assert_eq!(
            nals(2),
            [
                aud,
                &config().sps[0],
                &config().pps[0],
                slices[0],
                slices[1]
            ]
        );
        assert_eq!(nals(3), [aud, &[0x41, 3]]);
        assert_eq!(nals(6), [&[aud], sets, slices].concat());
        // The tables did not change.
        assert_eq!(received.units[0].2, received.units[4].2);
        assert_eq!(received.units[1].2, received.units[5].2);
        let broken = m.video(&[0, 0, 0, 9, 1], 200, 100, &mut out);
        assert!(broken.is_err());
    }

    /// Tables and PCR are never more than 100 ms apart, whatever comes.
    #[test]
    fn tables_and_clock_come_often_enough() {
        const MS: u64 = 90;
        let picture = au(&[&[0x41, 1]]);
        for pcr in [Pcr::WithVideo, Pcr::Alone] {
            // Milliseconds between pictures, and between sound frames.
            for (video, sound) in [(16, None), (33, None), (40, Some(21)), (200, Some(10))] {
                let mut m = Muxer::new(config(), sound.map(|_| Sound::Aac), pcr);
                let (mut tables, mut clocks) = (Vec::new(), Vec::new());
                for ms in 0..3000 {
                    let (now, mut out) = (ms * MS, Vec::new());
                    if ms % video == 0 {
                        m.video(&picture, now + 100 * MS, now, &mut out).unwrap();
                    }
                    if sound.is_some_and(|s| ms % s == 0) {
                        // Told late: the PCR must not go back.
                        m.audio(&[1; 100], now, now.saturating_sub(5 * MS), &mut out);
                    }
                    let received = receive(&out);
                    let has_tables = received.units.iter().any(|u| u.0 == PMT);
                    tables.extend(has_tables.then_some(now));
                    clocks.extend(received.pcrs.iter().map(|p| p.1));
                }
                for times in [&tables, &clocks] {
                    let gaps = || times.windows(2).map(|w| w[1] - w[0]);
                    assert!(gaps().max() <= Some(100 * MS), "{pcr:?} {video} {sound:?}");
                    assert!(times.len() > 25);
                }
            }
        }
        // Nothing to send: the caller's timer keeps it going.
        let mut m = Muxer::new(config(), None, Pcr::Alone);
        let mut out = Vec::new();
        (0..=20).for_each(|i| m.tick(i * 25 * MS, &mut out));
        assert_eq!(out.len(), 11 * 3 * PACKET);
    }

    /// ffmpeg finds every frame at its time and decodes them all.
    #[test]
    #[cfg(feature = "ffmpeg")]
    fn ffmpeg_reads_it() {
        use crate::media::{aac, oracle};
        use crate::types::VIDEO_CLOCK_RATE;
        use crate::util::time::rescale;
        let Some((config, frames)) = oracle::h264(&["-tune", "zerolatency", "-g", "10"]) else {
            return;
        };
        let mut m = Muxer::new(config.clone(), Some(Sound::Aac), Pcr::WithVideo);
        let (mut ts, mut expected, mut plain) = (Vec::new(), Vec::new(), Vec::new());
        let pcm = oracle::chord(48_000, 188 * aac::FRAME);
        let mut pcm = (48_000u64..)
            .step_by(aac::FRAME)
            .zip(pcm.chunks(2 * aac::FRAME));
        let mut encoder = aac::Encoder::new(48_000).unwrap();
        for (i, frame) in frames.iter().enumerate() {
            // Captured at uneven times.
            let pts = 90_000 + i as u64 * 3600 + (i as u64 * 7919) % 1801;
            m.video(&frame.data, pts, pts - 9000, &mut ts).unwrap();
            expected.push((0, pts, frame.keyframe));
            annex_b(&frame.data, &config, &mut plain).unwrap();
            for (at, pcm) in pcm.by_ref().take(2) {
                let Some((at, frame)) = encoder.encode(at, pcm).unwrap() else {
                    continue;
                };
                let at = rescale(at, 48_000, VIDEO_CLOCK_RATE);
                m.audio(&frame, at, pts - 9000, &mut ts);
                expected.push((1, at, true));
            }
        }
        expected.sort_unstable();
        assert_eq!(oracle::packets(&ts), expected);

        // The same pictures as without the muxer, and all of the sound.
        let pictures = "-map 0:v -fps_mode passthrough -f rawvideo -";
        let decoded = oracle::read_back("ffmpeg", &ts, pictures);
        assert_eq!(decoded.len(), 100 * 640 * 360 * 3 / 2);
        assert!(decoded == oracle::read_back("ffmpeg", &plain, pictures));
        let sound = oracle::read_back("ffmpeg", &ts, "-map 0:a -f s16le -");
        let frames = expected.iter().filter(|packet| packet.0 == 1).count();
        assert_eq!(sound.len() / 4, frames * aac::FRAME);
    }
}
