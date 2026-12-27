//! The control connection to a receiver: TLS, with a heartbeat.
//!
//! A thread reads it, answers the receiver's PINGs, sends our own, and hands
//! everything else to whoever holds the [`Channel`].
//!
//! Sources: openscreen (BSD-3-Clause) `cast/protocol/`; Chromium
//! (BSD-3-Clause) `components/media_router/common/providers/cast/channel/`.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
use serde_json::{json, Value};

use super::proto::{namespace, Framer, Message};
use crate::crypto::ring::random_array;
use crate::error::{Error, Result};
use crate::net::target::UNREACHABLE;
use crate::util::stop::Stop;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the receiver may take to make room for a message.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the reader looks at the time when nothing arrives.
const TICK: Duration = Duration::from_millis(500);
/// When to send a PING, and after how much silence the receiver is gone. Old
/// ones hang up when no PING comes.
const PING: Duration = Duration::from_secs(5);
const SILENCE: Duration = Duration::from_secs(10);
/// Messages that wait to be received; then the receiver has to wait.
const MAX_WAITING: usize = 64;

/// A connection to a receiver. Dropping it closes it.
pub struct Channel {
    shared: Arc<Shared>,
    /// What arrives; an error ends it.
    arriving: mpsc::Receiver<Result<Message>>,
}

struct Shared {
    socket: TcpStream,
    tls: Mutex<ClientConnection>,
    /// The name of this end.
    source: String,
    closed: Stop,
}

impl Channel {
    /// Connects to `addr`. That the TLS handshake succeeds shows only with
    /// the first answer.
    pub fn connect(addr: SocketAddr) -> Result<Channel> {
        let failed = |e| Error::io(format!("cast: connect to {addr}"), e);
        let socket = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
            .map_err(|e| failed(e).with_code(UNREACHABLE))?;
        socket
            .set_nodelay(true)
            .and_then(|()| socket.set_read_timeout(Some(TICK)))
            .and_then(|()| socket.set_write_timeout(Some(WRITE_TIMEOUT)))
            .map_err(failed)?;
        let tls =
            ClientConnection::new(config()?, ServerName::from(addr.ip())).map_err(tls_error)?;
        let shared = Arc::new(Shared {
            socket,
            tls: Mutex::new(tls),
            source: format!("sender-{}", u32::from_be_bytes(random_array()?)),
            closed: Stop::new(),
        });
        let (arrived, arriving) = mpsc::sync_channel(MAX_WAITING);
        let reader = shared.clone();
        std::thread::Builder::new()
            .name("cast-channel".into())
            .spawn(move || {
                if let Err(e) = reader.read(&arrived) {
                    let _ = arrived.send(Err(e));
                }
            })
            .map_err(failed)?;
        Ok(Channel { shared, arriving })
    }

    pub fn send(&self, destination: &str, namespace: &str, payload: &Value) -> Result<()> {
        self.shared.send(destination, namespace, payload)
    }

    /// The next message, if one arrives within `wait`.
    pub fn receive(&self, wait: Duration) -> Result<Option<Message>> {
        match self.arriving.recv_timeout(wait) {
            Ok(message) => message.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(Error::closed("cast: not connected")),
        }
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        // On Windows, the reader notices only at its next tick.
        self.shared.closed.request();
        let mut tls = self.shared.tls();
        tls.send_close_notify();
        let _ = self.shared.flush(&mut tls);
        let _ = self.shared.socket.shutdown(Shutdown::Both);
    }
}

impl Shared {
    fn tls(&self) -> MutexGuard<'_, ClientConnection> {
        self.tls.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send(&self, destination: &str, namespace: &str, payload: &Value) -> Result<()> {
        if namespace != namespace::HEARTBEAT {
            debug!("cast: to {destination}: {payload}");
        }
        let message = Message {
            source: self.source.clone(),
            destination: destination.into(),
            namespace: namespace.into(),
            payload: payload.to_string(),
        };
        let mut tls = self.tls();
        // During the handshake, it waits in there.
        tls.writer()
            .write_all(&message.to_bytes()?)
            .and_then(|()| self.flush(&mut tls))
            .map_err(|e| Error::io("cast: send", e))
    }

    fn flush(&self, tls: &mut ClientConnection) -> io::Result<()> {
        while tls.wants_write() {
            tls.write_tls(&mut &self.socket)?;
        }
        Ok(())
    }

    /// Passes on what arrives until the connection ends.
    fn read(&self, arrived: &mpsc::SyncSender<Result<Message>>) -> Result<()> {
        let mut buf = vec![0; 16 * 1024];
        let mut framer = Framer::default();
        let mut heard = Instant::now();
        let mut pinged = Instant::now();
        while !self.closed.requested() {
            match (&self.socket).read(&mut buf) {
                Ok(0) => return Err(Error::closed("cast: the receiver hung up")),
                Ok(n) => {
                    heard = Instant::now();
                    self.decrypt(&buf[..n], &mut framer)?;
                }
                Err(e) if is_timeout(&e) => {}
                Err(e) => return Err(Error::io("cast: receive", e)),
            }
            while let Some(message) = framer.next()? {
                if message.namespace != namespace::HEARTBEAT {
                    if arrived.send(Ok(message)).is_err() {
                        return Ok(());
                    }
                } else if message.payload.contains("PING") {
                    let pong = json!({"type": "PONG"});
                    self.send(&message.source, namespace::HEARTBEAT, &pong)?;
                }
            }
            if heard.elapsed() > SILENCE {
                return Err(Error::timeout("cast: the receiver is silent"));
            }
            if pinged.elapsed() > PING {
                pinged = Instant::now();
                let ping = json!({"type": "PING"});
                self.send("receiver-0", namespace::HEARTBEAT, &ping)?;
            }
        }
        Ok(())
    }

    /// Adds the text in `data` to `framer`, and answers what TLS itself wants
    /// answered.
    fn decrypt(&self, mut data: &[u8], framer: &mut Framer) -> Result<()> {
        let mut tls = self.tls();
        let mut text = Vec::new();
        while !data.is_empty() {
            let read = tls.read_tls(&mut data);
            if read.map_err(|e| Error::io("cast: receive", e))? == 0 {
                // The receiver said that it is done.
                break;
            }
            let arrived = tls.process_new_packets();
            // Its answer may be why that failed.
            let sent = self.flush(&mut tls);
            let arrived = arrived.map_err(tls_error)?;
            sent.map_err(|e| Error::io("cast: send", e))?;
            text.resize(arrived.plaintext_bytes_to_read(), 0);
            tls.reader()
                .read_exact(&mut text)
                .map_err(|e| Error::io("cast: receive", e))?;
            framer.push(&text);
        }
        Ok(())
    }
}

pub fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

fn tls_error(e: rustls::Error) -> Error {
    Error::protocol("cast: TLS").with_source(e)
}

fn config() -> Result<Arc<ClientConfig>> {
    #[expect(
        deprecated,
        reason = "it lacks post-quantum algorithms, as receivers do"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(tls_error)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Takes the certificate of any receiver: each signs its own, and makes a new
/// one every few days, so there is nothing to check it against. Whoever is on
/// the network could pose as a receiver, as with the other protocols. The
/// signatures are still checked: the other end has the key.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
