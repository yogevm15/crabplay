//! The packets of a mirroring session: every frame, a picture or 10 ms of
//! sound, is encrypted as a whole and cut into RTP packets, whose header says
//! which part of which frame they are.
//!
//! Sources: openscreen (BSD-3-Clause) `cast/streaming/impl/
//! rtp_packetizer.cc`, `frame_crypto.cc`, `rtp_defines.h`.

use super::offer::Stream;
use crate::crypto::modes::Ctr;
use crate::util::bytes::Writer;

/// The longest packet, headers of IP and UDP included, that every home
/// network carries in one piece.
const MTU: usize = 1500;
/// The headers of IP (version 4 and 6) and UDP.
const IPV4: usize = 28;
const IPV6: usize = 48;
/// RTP's header and the one of Cast.
const HEADER: usize = 19;
/// A number that means all packets of a frame, so none has it.
pub const ALL: u16 = 0xffff;

/// Applies the stream's key to frame number `id`: encrypts or decrypts it.
pub fn crypt(stream: &Stream, id: u32, data: &mut [u8]) {
    let mut iv = stream.iv_mask;
    for (byte, id) in iv[8..12].iter_mut().zip(id.to_be_bytes()) {
        *byte ^= id;
    }
    Ctr::new(&stream.key, &iv).apply(data);
}

/// Cuts the frames of one stream into packets.
pub struct Packetizer {
    stream: Stream,
    /// How much of a frame fits into a packet.
    room: usize,
    /// The number of the next packet.
    sequence: u16,
}

impl Packetizer {
    /// `sequence`: any number to begin with.
    pub fn new(stream: Stream, ipv6: bool, sequence: u16) -> Packetizer {
        let headers = HEADER + if ipv6 { IPV6 } else { IPV4 };
        Packetizer {
            stream,
            room: MTU - headers,
            sequence,
        }
    }

    pub fn stream(&self) -> &Stream {
        &self.stream
    }

    /// The packets of frame number `id`, which is far shorter than the 90 MB
    /// that they could carry. All but key frames build on the frame before.
    pub fn packets(
        &mut self,
        id: u32,
        keyframe: bool,
        timestamp: u32,
        mut data: Vec<u8>,
    ) -> Vec<Vec<u8>> {
        let last = (data.len().max(1).div_ceil(self.room) - 1) as u16;
        crypt(&self.stream, id, &mut data);
        let (key_bit, reference) = match keyframe {
            true => (0x80, id),
            false => (0, id.wrapping_sub(1)),
        };
        let packet = |number: u16| {
            let from = usize::from(number) * self.room;
            let to = data.len().min(from + self.room);
            let end_bit = if number == last { 0x80 } else { 0 };
            let mut w = Writer::with_capacity(HEADER + to - from);
            w.u8(0x80).u8(end_bit | self.stream.payload_type());
            w.u16_be(self.sequence.wrapping_add(number));
            w.u32_be(timestamp).u32_be(self.stream.ssrc);
            // It says what it builds on, and has no extensions.
            w.u8(key_bit | 0x40).u8(id as u8);
            w.u16_be(number).u16_be(last).u8(reference as u8);
            w.bytes(&data[from..to]);
            w.into_vec()
        };
        let packets = (0..=last).map(packet).collect();
        self.sequence = self.sequence.wrapping_add(last).wrapping_add(1);
        packets
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TrackKind;
    use crate::util::hex;

    fn stream() -> Stream {
        Stream {
            key: std::array::from_fn(|i| i as u8),
            iv_mask: std::array::from_fn(|i| 0xf0 + i as u8),
            ..Stream::new(TrackKind::Video).unwrap()
        }
    }

    /// Checked against openscreen's receiver.
    #[test]
    fn frames_are_encrypted_with_their_number() {
        for (id, expected) in [
            (0, "05c6b49c1421453af230b36e5d718dcbc0e0ba65"),
            (1, "d6ddd19cb2434bb9b55c78f698df387d983a4f97"),
            (0x1234_5678, "272bcce95f8650c0439b33b11368cba36d779dc6"),
        ] {
            let mut data = b"cast streaming frame".to_vec();
            crypt(&stream(), id, &mut data);
            assert_eq!(hex::encode(&data), expected);
        }
    }

    #[test]
    fn a_frame_is_cut_into_packets() {
        let mut packetizer = Packetizer::new(stream(), false, 0xffff);
        let ssrc = packetizer.stream().ssrc;
        let data: Vec<u8> = (0..3000).map(|i| i as u8).collect();
        let packets = packetizer.packets(256, true, 0x0102_0304, data.clone());
        let lengths: Vec<usize> = packets.iter().map(Vec::len).collect();
        assert_eq!(lengths, [1472, 1472, 19 + 3000 - 2 * 1453]);
        let mut whole = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            let mut header = vec![0x80, if i == 2 { 0xe0 } else { 0x60 }];
            // It wraps around.
            header.extend((i as u16).wrapping_sub(1).to_be_bytes());
            header.extend([1, 2, 3, 4]);
            header.extend(ssrc.to_be_bytes());
            header.extend([0xc0, 0, 0, i as u8, 0, 2, 0]);
            assert_eq!(packet[..HEADER], header);
            whole.extend(&packet[HEADER..]);
        }
        crypt(&stream(), 256, &mut whole);
        assert_eq!(whole, data);

        // Even nothing takes a packet, and what is no key frame says so.
        let packets = packetizer.packets(257, false, 0, Vec::new());
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0][2..4], [0, 2]);
        assert_eq!(packets[0][12..], [0x40, 1, 0, 0, 0, 0, 0]);
        let mut ipv6 = Packetizer::new(stream(), true, 0);
        let packets = ipv6.packets(0, true, 0, vec![0; 3000]);
        assert_eq!(packets[0].len(), 1452);
    }
}
