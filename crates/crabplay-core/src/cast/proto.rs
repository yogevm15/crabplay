//! The messages of CASTV2, the control protocol of Google Cast: a length in
//! 4 bytes, then a protocol buffer that says who sends which text to whom.
//! There is only this one, so it is written and read by hand.
//!
//! Sources: openscreen (BSD-3-Clause) `cast/common/channel/proto/
//! cast_channel.proto`, `message_framer.cc`; the protocol buffers' encoding
//! guide.

use crate::error::{Error, Result};
use crate::util::bytes::{Reader, Writer};

/// The longest protocol buffer that either side may send.
const MAX_LEN: usize = 64 * 1024;

/// What a message is about.
pub mod namespace {
    pub const CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
    pub const HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
    pub const RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
    pub const MEDIA: &str = "urn:x-cast:com.google.cast.media";
    /// What the receiver is.
    pub const DISCOVERY: &str = "urn:x-cast:com.google.cast.receiver.discovery";
    /// The mirroring app's.
    pub const WEBRTC: &str = "urn:x-cast:com.google.cast.webrtc";
}

/// The fields of the protocol buffer, and how they are encoded.
mod field {
    pub const VERSION: u64 = 1;
    pub const SOURCE: u64 = 2;
    pub const DESTINATION: u64 = 3;
    pub const NAMESPACE: u64 = 4;
    pub const PAYLOAD_TYPE: u64 = 5;
    pub const TEXT: u64 = 6;

    pub const VARINT: u64 = 0;
    pub const FIXED_64: u64 = 1;
    pub const BYTES: u64 = 2;
    pub const FIXED_32: u64 = 5;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    pub source: String,
    pub destination: String,
    pub namespace: String,
    /// JSON. Empty when the message is not a text: only device
    /// authentication sends such, and nobody asks for that here.
    pub payload: String,
}

impl Message {
    /// The message as it goes over the connection.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        w.u32_be(0);
        // The version (CASTV2_1_0) and the type (a text) are 0, and required.
        put_varint(&mut w, field::VERSION << 3 | field::VARINT);
        put_varint(&mut w, 0);
        put_text(&mut w, field::SOURCE, &self.source);
        put_text(&mut w, field::DESTINATION, &self.destination);
        put_text(&mut w, field::NAMESPACE, &self.namespace);
        put_varint(&mut w, field::PAYLOAD_TYPE << 3 | field::VARINT);
        put_varint(&mut w, 0);
        put_text(&mut w, field::TEXT, &self.payload);
        let len = w.len() - 4;
        if len > MAX_LEN {
            return Err(Error::usage("cast: the message is too long"));
        }
        w.patch(0, &(len as u32).to_be_bytes());
        Ok(w.into_vec())
    }

    fn parse(data: &[u8]) -> Result<Message> {
        let mut r = Reader::new(data, "cast message");
        let mut message = Message::default();
        while !r.is_at_end() {
            let key = varint(&mut r)?;
            match key & 7 {
                field::VARINT => {
                    varint(&mut r)?;
                }
                field::FIXED_64 => r.skip(8)?,
                field::FIXED_32 => r.skip(4)?,
                field::BYTES => {
                    let len = varint(&mut r)?;
                    let len = usize::try_from(len).map_err(|_| r.error("field too long"))?;
                    let data = r.bytes(len)?;
                    let text = match key >> 3 {
                        field::SOURCE => &mut message.source,
                        field::DESTINATION => &mut message.destination,
                        field::NAMESPACE => &mut message.namespace,
                        field::TEXT => &mut message.payload,
                        _ => continue,
                    };
                    let data = std::str::from_utf8(data).map_err(|_| r.error("invalid UTF-8"))?;
                    data.clone_into(text);
                }
                _ => return Err(r.error("unknown wire type")),
            }
        }
        Ok(message)
    }
}

fn put_varint(w: &mut Writer, mut v: u64) {
    while v >= 0x80 {
        w.u8(v as u8 | 0x80);
        v >>= 7;
    }
    w.u8(v as u8);
}

fn put_text(w: &mut Writer, field: u64, text: &str) {
    put_varint(w, field << 3 | field::BYTES);
    put_varint(w, text.len() as u64);
    w.bytes(text.as_bytes());
}

fn varint(r: &mut Reader<'_>) -> Result<u64> {
    let mut v = 0;
    for shift in (0..64).step_by(7) {
        let b = r.u8()?;
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err(r.error("number too long"))
}

/// Cuts what arrives into messages.
#[derive(Debug, Default)]
pub struct Framer(Vec<u8>);

impl Framer {
    pub fn push(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
    }

    /// The next message, if all of it is there.
    pub fn next(&mut self) -> Result<Option<Message>> {
        let Some((len, rest)) = self.0.split_first_chunk() else {
            return Ok(None);
        };
        let len = u32::from_be_bytes(*len) as usize;
        if len > MAX_LEN {
            return Err(Error::malformed("cast: message too long"));
        }
        let Some(data) = rest.get(..len) else {
            return Ok(None);
        };
        let message = Message::parse(data)?;
        self.0.drain(..4 + len);
        Ok(Some(message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::fuzz::Rng;

    fn ping() -> Message {
        Message {
            source: "sender-0".into(),
            destination: "receiver-0".into(),
            namespace: namespace::HEARTBEAT.into(),
            payload: r#"{"type":"PING"}"#.into(),
        }
    }

    /// As Google's protobuf library writes it.
    #[test]
    fn a_message_is_a_protocol_buffer() {
        let mut expected = vec![0, 0, 0, 84, 0x08, 0, 0x12, 8];
        expected.extend(b"sender-0\x1a\x0areceiver-0\x22\x27");
        expected.extend(namespace::HEARTBEAT.as_bytes());
        expected.extend(b"\x28\0\x32\x0f{\"type\":\"PING\"}");
        assert_eq!(ping().to_bytes().unwrap(), expected);
    }

    #[test]
    fn messages_come_in_pieces_and_together() {
        let long = Message {
            payload: "x".repeat(60_000),
            ..ping()
        };
        let all = [ping(), long, ping()];
        let bytes: Vec<u8> = all.iter().flat_map(|m| m.to_bytes().unwrap()).collect();
        for step in [1, 1000, bytes.len()] {
            let mut framer = Framer::default();
            let mut got = Vec::new();
            for piece in bytes.chunks(step) {
                framer.push(piece);
                while let Some(message) = framer.next().unwrap() {
                    got.push(message);
                }
            }
            assert_eq!(got, all);
        }
    }

    #[test]
    fn fields_of_later_versions_are_skipped() {
        let mut w = Writer::new();
        w.u32_be(0);
        // Numbers of 1, 8 and 4 bytes, and the binary payload.
        w.bytes(&[0x48, 5, 0x51]).zeros(8).u8(0x5d).zeros(4);
        w.bytes(b"\x3a\x02\xff\xff");
        w.bytes(&ping().to_bytes().unwrap()[4..]);
        let len = w.len() as u32 - 4;
        w.patch(0, &len.to_be_bytes());
        let mut framer = Framer::default();
        framer.push(w.as_slice());
        assert_eq!(framer.next().unwrap(), Some(ping()));
    }

    #[test]
    fn lengths_are_limited() {
        let mut framer = Framer::default();
        framer.push(&[0, 1, 0, 1]);
        assert!(framer.next().is_err());
        let long = Message {
            payload: "x".repeat(MAX_LEN),
            ..ping()
        };
        assert!(long.to_bytes().is_err());
    }

    #[test]
    fn garbage_is_an_error() {
        let mut rng = Rng::new(9);
        let seed = ping().to_bytes().unwrap()[4..].to_vec();
        for _ in 0..20_000 {
            let _ = Message::parse(&rng.mutate(&seed));
        }
    }
}
