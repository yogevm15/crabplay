//! The commands to a renderer: what its own remote control does, by SOAP.

use std::time::{Duration, Instant};

use super::description::Renderer;
use super::formats::{clock, time, Formats};
use super::soap::{Failure, Reply, Service};
use crate::error::{Error, ErrorKind, Result};
use crate::util::stop::Stop;

/// How long an answer may take. Some renderers fetch the beginning of the file
/// before they answer.
const ANSWER: Duration = Duration::from_secs(10);
/// Some TVs show the first picture before they answer.
const PLAY: Duration = Duration::from_secs(20);
/// For a question that is asked again and again.
const LOOK: Duration = Duration::from_secs(4);
/// How long a renderer may say that it cannot do it now.
const PATIENCE: Duration = Duration::from_secs(3);
/// Between two tries.
pub const PAUSE: Duration = Duration::from_millis(250);

/// What the renderer does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Or nothing is loaded.
    Stopped,
    Playing,
    Paused,
    /// It loads, waits for the network, or says something that is not in the
    /// specification.
    Busy,
}

/// How it stands with a renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look {
    pub transport: Transport,
    /// Something went wrong there.
    pub failed: bool,
    /// How far it is, if it says so. Most count whole seconds.
    pub position: Option<Duration>,
    /// The URL that it plays; empty if it does not say.
    pub url: String,
}

/// Commands one renderer. The specification names an instance for each: there
/// is only 0.
#[derive(Clone)]
pub struct Control {
    transport: Service,
    connections: Option<Service>,
    pub stop: Stop,
}

impl Control {
    /// Every command gives up when `stop` is requested.
    pub fn new(renderer: &Renderer, stop: Stop) -> Control {
        Control {
            transport: renderer.transport.clone(),
            connections: renderer.connections.clone(),
            stop,
        }
    }

    /// The same with another way to stop it.
    pub fn with_stop(&self, stop: Stop) -> Control {
        Control {
            stop,
            ..self.clone()
        }
    }

    fn call(
        &self,
        action: &str,
        arguments: &[(&str, &str)],
        limit: Duration,
    ) -> Result<Reply, Failure> {
        let mut all = vec![("InstanceID", "0")];
        all.extend(arguments);
        self.transport.call(action, &all, limit, &self.stop)
    }

    /// What it plays. Nobody has to know: it is only a hint anyway.
    pub fn formats(&self) -> Formats {
        let Some(connections) = &self.connections else {
            return Formats::default();
        };
        match connections.call("GetProtocolInfo", &[], LOOK, &self.stop) {
            Ok(reply) => Formats::parse(reply.get("Sink")),
            Err(e) => {
                debug!("dlna: {e}");
                Formats::default()
            }
        }
    }

    pub fn load(&self, url: &str, metadata: &str) -> Result<(), Failure> {
        let arguments = [("CurrentURI", url), ("CurrentURIMetaData", metadata)];
        self.call("SetAVTransportURI", &arguments, ANSWER).map(drop)
    }

    /// Plays from the beginning, or on. Some renderers start by themselves and
    /// then refuse the command, others are not ready for it at once.
    pub fn play(&self) -> Result<(), Failure> {
        let refused = match self.call("Play", &[("Speed", "1")], PLAY) {
            Err(e) if is_now_impossible(&e) => e,
            // It may be reading the file still.
            Err(Failure::Broken(e)) if e.kind() == ErrorKind::Timeout => Failure::Broken(e),
            result => return result.map(drop),
        };
        let since = Instant::now();
        while since.elapsed() < PATIENCE {
            let transport = self.transport(LOOK)?.0;
            if matches!(transport, Transport::Playing | Transport::Busy) {
                return Ok(());
            }
            self.rest()?;
            if self.call("Play", &[("Speed", "1")], PLAY).is_ok() {
                return Ok(());
            }
        }
        Err(refused)
    }

    pub fn pause(&self) -> Result<(), Failure> {
        self.insist(|| self.call("Pause", &[], ANSWER))
    }

    pub fn seek(&self, to: Duration) -> Result<(), Failure> {
        let arguments = [("Unit", "REL_TIME"), ("Target", &clock(to))];
        self.insist(|| self.call("Seek", &arguments, ANSWER))
    }

    pub fn stop(&self, limit: Duration) -> Result<(), Failure> {
        self.call("Stop", &[], limit).map(drop)
    }

    /// Stops whatever keeps it from loading something else.
    pub fn free(&self) -> Result<(), Failure> {
        if let Err(Failure::Broken(e)) = self.stop(ANSWER) {
            return Err(e.into());
        }
        let since = Instant::now();
        while since.elapsed() < PATIENCE && self.transport(LOOK)?.0 != Transport::Stopped {
            self.rest()?;
        }
        Ok(())
    }

    /// Repeats a command that the renderer cannot carry out yet: one that has
    /// just begun to load refuses to pause or seek.
    fn insist(&self, command: impl Fn() -> Result<Reply, Failure>) -> Result<(), Failure> {
        let since = Instant::now();
        loop {
            match command() {
                Err(e) if is_now_impossible(&e) && since.elapsed() < PATIENCE => self.rest()?,
                result => return result.map(drop),
            }
        }
    }

    /// Waits before the next try.
    pub fn rest(&self) -> Result<()> {
        self.wait(PAUSE)
    }

    pub fn wait(&self, time: Duration) -> Result<()> {
        let until = Instant::now() + time;
        while !self.stop.requested() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
        Err(Error::closed("stopped"))
    }

    /// What it does, and whether something went wrong.
    fn transport(&self, limit: Duration) -> Result<(Transport, bool), Failure> {
        let info = self.call("GetTransportInfo", &[], limit)?;
        let transport = match info.get("CurrentTransportState") {
            "STOPPED" | "NO_MEDIA_PRESENT" => Transport::Stopped,
            "PLAYING" => Transport::Playing,
            "PAUSED_PLAYBACK" => Transport::Paused,
            _ => Transport::Busy,
        };
        let failed = info.get("CurrentTransportStatus") == "ERROR_OCCURRED";
        Ok((transport, failed))
    }

    /// Asks how it stands.
    pub fn look(&self) -> Result<Look> {
        self.look_within(LOOK)
    }

    pub fn look_within(&self, limit: Duration) -> Result<Look> {
        let (transport, failed) = self.transport(limit)?;
        let info = match self.call("GetPositionInfo", &[], limit) {
            Err(Failure::Broken(e)) => return Err(e),
            info => info.unwrap_or_default(),
        };
        let url = match info.get("TrackURI") {
            "NOT_IMPLEMENTED" => "",
            url => url,
        };
        Ok(Look {
            transport,
            failed,
            position: time(info.get("RelTime")),
            url: url.to_owned(),
        })
    }
}

/// Whether it may work in a moment: the renderer is between two states, or
/// says no more than that something went wrong.
pub fn is_now_impossible(e: &Failure) -> bool {
    matches!(e, Failure::Fault(500..=599 | 701 | 705 | 711))
}
