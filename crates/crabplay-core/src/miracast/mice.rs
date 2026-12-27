//! Miracast over Infrastructure: how a receiver on the same network is told
//! to connect to us, instead of being found and joined by Wi-Fi Direct. It
//! listens on TCP port 7250, where we say on which port we wait for it.
//!
//! Sources: \[MS-MICE\] v20240423, §2.2 (messages) and §3.2 (the sender's
//! side); Miracast Specification 2.3, §4.5.4 and §5.3, which has another
//! message for the same.

use std::io::{ErrorKind as IoError, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::channel;
use std::time::Duration;

use crate::crypto::ring::random_array;
use crate::error::{Error, Result};
use crate::net::target::UNREACHABLE;
use crate::util::stop::Stop;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);

const VERSION: u8 = 1;
const SOURCE_READY: u8 = 1;
const STOP_PROJECTION: u8 = 2;

const FRIENDLY_NAME: u8 = 0;
const RTSP_PORT: u8 = 2;
const SOURCE_ID: u8 = 3;

/// Our name, which the receiver may show.
const NAME: &str = "CrabPlay";

/// The language of the first message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// Of Windows, Roku and all others that are known.
    Microsoft,
    /// Of the Miracast specification.
    Alliance,
}

/// What became of the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Open,
    /// The receiver ended the projection.
    Stopped,
    /// It closed the connection.
    Closed,
}

/// The connection to a receiver that we want to connect to us. Dropping it
/// ends the projection: some receivers show the last picture until then.
pub struct Invitation {
    socket: TcpStream,
    dialect: Dialect,
    /// What the receiver tells sessions apart by.
    id: [u8; 16],
    /// Received, but not a whole message yet.
    buffer: Vec<u8>,
}

/// Connects to a receiver; gives up as soon as the session is stopped.
pub fn reach(addr: SocketAddr, stop: &Stop) -> Result<TcpStream> {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("miracast-connect".into())
        .spawn(move || tx.send(TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)))
        .map_err(|e| Error::io("miracast: spawn", e))?;
    while !stop.requested() {
        if let Ok(connected) = rx.recv_timeout(POLL) {
            let what = format!("miracast: connect to {addr}");
            return connected.map_err(|e| Error::io(what, e).with_code(UNREACHABLE));
        }
    }
    Err(super::stopped())
}

impl Invitation {
    /// Tells the receiver behind `socket` to connect to us at `port`.
    pub fn send(mut socket: TcpStream, port: u16, dialect: Dialect) -> Result<Invitation> {
        let id = random_array()?;
        let message = match dialect {
            Dialect::Microsoft => source_ready(port, &id),
            Dialect::Alliance => {
                let [high, low] = port.to_be_bytes();
                vec![0, 2, high, low]
            }
        };
        socket
            .set_nodelay(true)
            .and_then(|()| socket.write_all(&message))
            .and_then(|()| socket.set_nonblocking(true))
            .map_err(|e| Error::io("miracast: invite the receiver", e))?;
        Ok(Invitation {
            socket,
            dialect,
            id,
            buffer: Vec::new(),
        })
    }

    /// How it stands; does not wait.
    pub fn status(&mut self) -> Status {
        let mut chunk = [0; 1024];
        match self.socket.read(&mut chunk) {
            Ok(0) => return Status::Closed,
            Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), IoError::WouldBlock | IoError::Interrupted) => {}
            Err(_) => return Status::Closed,
        }
        // All but the end does not matter. The length counts the whole
        // message.
        while let [high, low, _, command, ..] = self.buffer[..] {
            if command == STOP_PROJECTION {
                return Status::Stopped;
            }
            let len = usize::from(u16::from_be_bytes([high, low])).max(4);
            if self.buffer.len() < len {
                break;
            }
            self.buffer.drain(..len);
        }
        Status::Open
    }
}

impl Drop for Invitation {
    fn drop(&mut self) {
        if self.dialect == Dialect::Microsoft {
            // It may have gone already.
            let _ = self.socket.write_all(&stop_projection(&self.id));
        }
    }
}

/// `size:u16 version:u8 command:u8`, then the fields.
fn message(command: u8, fields: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = vec![0, 0, VERSION, command];
    for (kind, value) in fields {
        out.push(*kind);
        out.extend((value.len() as u16).to_be_bytes());
        out.extend_from_slice(value);
    }
    let len = (out.len() as u16).to_be_bytes();
    out[..2].copy_from_slice(&len);
    out
}

/// Little-endian, unlike the numbers, and without a byte order mark, which a
/// Roku shows as a box.
fn name() -> Vec<u8> {
    NAME.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn source_ready(port: u16, id: &[u8; 16]) -> Vec<u8> {
    let fields: [(u8, &[u8]); 3] = [
        (FRIENDLY_NAME, &name()),
        (RTSP_PORT, &port.to_be_bytes()),
        (SOURCE_ID, id),
    ];
    message(SOURCE_READY, &fields)
}

fn stop_projection(id: &[u8; 16]) -> Vec<u8> {
    message(
        STOP_PROJECTION,
        &[(FRIENDLY_NAME, &name()), (SOURCE_ID, id)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::hex;
    use std::net::TcpListener;

    /// The layout of the examples in \[MS-MICE\] §4.2 and §4.3.
    #[test]
    fn messages() {
        let id: [u8; 16] = hex::decode("91f4abe9eff5464aaee269722aed11b5")
            .unwrap()
            .try_into()
            .unwrap();
        let name = "00001043007200610062005000 6c0061007900".replace(' ', "");
        let ready = format!("002f0101{name}0200021c44030010{}", hex::encode(&id));
        assert_eq!(hex::encode(&source_ready(7236, &id)), ready);
        let stop = format!("002a0102{name}030010{}", hex::encode(&id));
        assert_eq!(hex::encode(&stop_projection(&id)), stop);
    }

    #[test]
    fn notices_that_it_is_over() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let open = |dialect| {
            let addr = listener.local_addr().unwrap();
            let socket = reach(addr, &Stop::new()).unwrap();
            let invitation = Invitation::send(socket, 7236, dialect).unwrap();
            (invitation, listener.accept().unwrap().0)
        };
        let wait = |invitation: &mut Invitation| {
            let status = std::iter::repeat_with(|| {
                std::thread::sleep(Duration::from_millis(5));
                invitation.status()
            });
            status.take(200).find(|s| *s != Status::Open)
        };
        let read = |mut socket: TcpStream| {
            let mut out = Vec::new();
            socket.read_to_end(&mut out).unwrap();
            out
        };

        // Something that we do not know comes first, and in pieces.
        let (mut invitation, mut receiver) = open(Dialect::Microsoft);
        assert_eq!(invitation.status(), Status::Open);
        receiver.write_all(&[0, 6, 1, 9, 2]).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(invitation.status(), Status::Open);
        let stop = stop_projection(&[1; 16]);
        receiver.write_all(&[&[2][..], &stop].concat()).unwrap();
        assert_eq!(wait(&mut invitation), Some(Status::Stopped));
        // We say so as well.
        let id = invitation.id;
        drop(invitation);
        let sent = [source_ready(7236, &id), stop_projection(&id)].concat();
        assert_eq!(read(receiver), sent);

        let (mut invitation, receiver) = open(Dialect::Alliance);
        receiver.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(wait(&mut invitation), Some(Status::Closed));
        drop(invitation);
        assert_eq!(read(receiver), [0, 2, 0x1c, 0x44]);
    }

    #[test]
    fn a_stop_ends_the_wait_for_a_connection() {
        let stop = Stop::new();
        stop.request();
        // Nobody answers at this address (RFC 5737).
        let e = reach(([192, 0, 2, 1], 7250).into(), &stop).unwrap_err();
        assert_eq!(e.code(), Some("stopped"));
    }
}
