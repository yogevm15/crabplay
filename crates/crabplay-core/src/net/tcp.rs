//! Connecting to a receiver, which may not be there.

use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::net::target::UNREACHABLE;
use crate::util::stop::Stop;
use crate::util::thread::unless_stopped;

const TIMEOUT: Duration = Duration::from_secs(5);

/// Connects to `addr`; gives up as soon as the session is stopped.
pub fn connect(addr: SocketAddr, stop: &Stop) -> Result<TcpStream> {
    unless_stopped("connect", stop, move || {
        TcpStream::connect_timeout(&addr, TIMEOUT)
            .map_err(|e| Error::io(format!("connect to {addr}"), e).with_code(UNREACHABLE))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_ends_the_wait_for_a_connection() {
        let stop = Stop::new();
        stop.request();
        // Nobody answers at this address (RFC 5737).
        let e = connect(([192, 0, 2, 1], 7250).into(), &stop).unwrap_err();
        assert_eq!(e.code(), Some("stopped"));
    }
}
