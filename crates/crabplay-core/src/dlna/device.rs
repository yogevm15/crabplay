//! A connected renderer, and how it gets something to play.
//!
//! Renderers say yes to nearly everything and then show nothing, so what
//! counts is that they fetch what they were offered and that their clock runs.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::control::{is_now_impossible, Control, Transport};
use super::description;
use super::formats::{Didl, Formats};
use super::http::Url;
use super::soap::Failure;
use crate::error::{Error, ErrorKind, Result};
use crate::net::receiver::Service;
use crate::net::serve::Shelf;
use crate::net::target::{Target, UNREACHABLE};
use crate::storage::{Memory, Storage};
use crate::util::stop::Stop;

/// How long questions may go unanswered before it counts as lost: one lost
/// answer is no news, and it has something to show for a while.
pub const LOST: Duration = Duration::from_secs(8);
/// How often it is asked how it stands.
pub const POLL: Duration = Duration::from_secs(1);
/// How long it may take to begin with what it got, and how long if it reads
/// and says that it still loads: some fill their memory first.
pub const BEGIN: Duration = Duration::from_secs(12);
const BEGIN_SLOWLY: Duration = Duration::from_secs(30);
/// How soon it has to fetch something.
const FETCH: Duration = Duration::from_secs(8);
/// How long it may say that it stopped before that is an answer.
const GIVES_UP: Duration = Duration::from_secs(3);
/// How far its clock may be off at the beginning.
pub const SLACK: Duration = Duration::from_secs(3);
/// How long the goodbye may take: the session waits for it.
const GOODBYE: Duration = Duration::from_millis(2500);

pub struct Device {
    pub name: String,
    /// What it is remembered by.
    id: String,
    pub formats: Formats,
    pub control: Control,
    storage: Storage,
}

/// What the renderer was offered last.
pub struct Offered {
    pub shelf: Shelf,
    since: Instant,
    /// How many bytes of it the renderer took.
    fetched: Arc<AtomicU64>,
}

impl Offered {
    /// `fetched` counts the bytes that the renderer takes.
    pub fn now(shelf: Shelf, fetched: Arc<AtomicU64>) -> Offered {
        Offered {
            shelf,
            since: Instant::now(),
            fetched,
        }
    }

    /// Whether the renderer took any of it.
    pub fn fetched(&self) -> bool {
        self.fetched.load(Ordering::Relaxed) > 0
    }
}

impl Device {
    /// Connects the renderer that discovery found. Everything that it is asked
    /// gives up when `stop` is requested.
    pub fn connect(target: &Target, stop: &Stop, storage: &Storage) -> Result<Device> {
        let name = target.label();
        let gone = || Error::not_found(format!("{name} is not there any more"));
        let known = target.receiver.as_ref().and_then(|r| r.dlna.as_ref());
        let known = known.ok_or_else(|| {
            // Its description may be at any port and path.
            Error::not_found(format!(
                "no DLNA receiver answered at {} (an address with a port is not asked for one)",
                target.addr.ip()
            ))
            .with_code(UNREACHABLE)
        })?;
        let url = Url::parse(&known.location).ok_or_else(gone)?;
        // The port changes with every start: something else may use it now.
        let renderer = description::fetch(&url, stop)?
            .into_iter()
            .find(|r| r.udn == known.udn)
            .ok_or_else(|| gone().with_code(UNREACHABLE))?;
        let control = Control::new(&renderer, stop.clone());
        Ok(Device {
            name,
            id: format!("{}:{}", target.protocol.as_str(), known.id()),
            formats: control.formats(),
            control,
            storage: storage.clone(),
        })
    }

    /// What is remembered about it under `key`.
    pub fn recall(&self, key: &str) -> Option<String> {
        let ids = [self.id.clone()];
        Memory::load(&self.storage)
            .get(&ids, key)
            .map(str::to_owned)
    }

    pub fn remember(&self, key: &str, value: &str) {
        let ids = [self.id.clone()];
        if let Err(e) = Memory::set(&self.storage, &ids, key, Some(value)) {
            debug!("{}: {e}", self.name);
        }
    }

    pub fn refused(&self, why: impl std::fmt::Display) -> Error {
        Error::unsupported(format!("{} does not play this: {why}", self.name))
    }

    /// The error of a renderer that cannot fetch anything.
    fn blocked(&self) -> Error {
        let what = format!(
            "{} cannot reach this computer: allow CrabPlay in the firewall",
            self.name
        );
        Error::unsupported(what).with_code("blocked")
    }

    /// Has it play what `didl` describes, from `shelf`. Whether it really does
    /// is for [`confirm`](Self::confirm) to find out.
    pub fn play(&self, didl: &Didl<'_>, shelf: &Shelf) -> Result<()> {
        let result = self.set_url(didl).and_then(|()| self.control.play());
        // It read the first bytes, or tried to.
        let blocked = !shelf.asked();
        result.map_err(|failure| match failure {
            Failure::Fault(716) if blocked => self.blocked(),
            Failure::Broken(e) if e.code() == Some(UNREACHABLE) => e,
            Failure::Broken(e) if e.kind() == ErrorKind::Timeout && blocked => self.blocked(),
            Failure::Broken(e) if e.kind() == ErrorKind::Timeout => self.refused(e),
            Failure::Broken(e) => e,
            fault => self.refused(fault),
        })
    }

    /// Gives it a URL, described in the first way that it does not stumble
    /// over.
    fn set_url(&self, didl: &Didl<'_>) -> Result<(), Failure> {
        let url = didl.url;
        let full = didl.to_string();
        let mut result = self.control.load(url, &full);
        if result.as_ref().is_err_and(is_now_impossible) {
            // It is stuck in what it did before.
            self.control.free()?;
            result = self.control.load(url, &full);
        }
        let simple = Didl {
            features: "*",
            ..*didl
        };
        for metadata in [&*simple.to_string(), ""] {
            match result {
                // The format is the problem, or the way to this computer.
                Ok(()) | Err(Failure::Broken(_) | Failure::Fault(704 | 714 | 715 | 716)) => break,
                Err(e) => debug!("{}: {e}", self.name),
            }
            result = self.control.load(url, metadata);
        }
        result
    }

    /// Waits until it really plays what it was `offered`, of which so much is
    /// `left`, if anybody knows. `flows` says whether it has been reading for a
    /// while as fast as something plays: then its clock does not matter.
    pub fn confirm(
        &self,
        offered: &Offered,
        left: Option<Duration>,
        flows: impl Fn() -> bool,
    ) -> Result<()> {
        let begun = Instant::now();
        let mut last_position = None;
        let mut stopped: Option<Instant> = None;
        let mut played: Option<Instant> = None;
        loop {
            let look = match self.control.look() {
                // It has a lot to do now.
                Err(e) if e.kind() == ErrorKind::Timeout && begun.elapsed() < BEGIN => {
                    debug!("{}: {e}", self.name);
                    self.control.rest()?;
                    continue;
                }
                look => look?,
            };
            let (asked, fetched) = (offered.shelf.asked(), offered.fetched());
            let now = Instant::now();
            stopped = match look.transport {
                Transport::Stopped => stopped.or(Some(now)),
                _ => None,
            };
            if look.transport == Transport::Playing {
                played = played.or(Some(now));
            }
            let shows = match look.transport {
                // Its clock runs, or it has none. That of what it played
                // before may run on for a moment.
                Transport::Playing => match look.position {
                    // Some do not count in what has no end.
                    Some(Duration::ZERO) if flows() => true,
                    Some(position) => {
                        last_position.is_some_and(|last| position > last)
                            && position < now - offered.since + SLACK
                    }
                    None => played.is_some_and(|since| now - since > POLL),
                },
                Transport::Paused => true,
                // A clip of a second is over by now.
                Transport::Stopped => played
                    .zip(left)
                    .is_some_and(|(since, left)| now - since + POLL > left),
                Transport::Busy => false,
            };
            if fetched && shows {
                return Ok(());
            }
            last_position = look.position;
            let waited = begun.elapsed();
            let limit = match look.transport {
                Transport::Busy if fetched => BEGIN_SLOWLY,
                _ => BEGIN,
            };
            if !asked && waited > FETCH {
                return Err(self.blocked());
            } else if !fetched && waited > FETCH {
                return Err(self.refused("it did not fetch it"));
            } else if look.failed && waited > POLL
                || fetched && stopped.is_some_and(|since| now - since > GIVES_UP)
            {
                return Err(self.refused("it stopped at once"));
            } else if waited > limit {
                return Err(self.refused("nothing happened"));
            }
            self.control.rest()?;
        }
    }

    /// Stops it, unless it plays something else by now or, once it has
    /// `begun`, was stopped there.
    pub fn stop(&self, shelf: &Shelf, begun: bool) -> Result<()> {
        let until = Instant::now() + GOODBYE;
        // The session has been stopped already.
        let control = self.control.with_stop(Stop::new());
        let leave = control.look_within(GOODBYE / 4).is_ok_and(|look| {
            let others = !look.url.is_empty() && !shelf.has(&look.url);
            // One that has not begun to play may do so any moment.
            others || look.transport == Transport::Stopped && begun
        });
        if leave {
            return Ok(());
        }
        Ok(control.stop(until.saturating_duration_since(Instant::now()))?)
    }
}
