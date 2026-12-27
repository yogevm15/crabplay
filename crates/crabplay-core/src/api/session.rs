//! [`Session`]: a running session ([`play`](crate::play),
//! [`screen`](crate::screen), the one inside a [`Stream`](crate::Stream), …)
//! on a thread of its own, with its events, its state and its end.

use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::events::{
    ConnectedEvent, EndInfo, EndReason, Event, Events, ReceiverState, Started, Stats,
};
use crate::types::Playback;
use crate::util::stop::Stop;

/// Events kept for [`Session::poll_events`]; older ones are dropped.
const EVENT_QUEUE: usize = 256;

/// How long a session stopped while connecting may take to end (it may sit
/// in a network timeout) before nobody waits for it any more.
const CANCEL_WAIT: Duration = Duration::from_secs(2);

/// Where a session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionState {
    /// Finding and connecting the receivers, opening the input.
    Connecting,
    /// Frames flow, or the receiver plays the file by itself.
    Streaming,
    /// Over (see [`Session::wait`]).
    Ended,
}

/// The latest state of one receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReceiverInfo {
    /// The receiver, as given or as discovered.
    pub name: String,
    /// Its latest state.
    pub state: ReceiverState,
    /// The connection broke and is being restored. Its viewer may be asked
    /// meanwhile ([`ReceiverState::Asks`]).
    pub lost: bool,
    /// What went wrong, with `failed`, `lost`, `gave-up`.
    pub error: Option<String>,
    /// A stable code for the error, e.g. `pairing-required`.
    pub code: Option<String>,
}

/// A view of a session's state for writers on other threads.
#[derive(Clone)]
pub(crate) struct StateHandle(Arc<Shared>);

impl StateHandle {
    /// The receivers are connected and the session still runs.
    pub(crate) fn connected(&self) -> bool {
        let st = self.0.lock();
        st.connected.is_some() && !st.finished
    }
}

/// A session's event callback (`Options::on_event`).
pub type Callback = Box<dyn FnMut(&Event) + Send>;

#[derive(Default)]
struct State {
    queue: VecDeque<Event>,
    receivers: BTreeMap<String, ReceiverInfo>,
    /// Receivers in the order they were first reported.
    order: Vec<String>,
    started: Option<Started>,
    stats: Option<Stats>,
    playback: Option<Playback>,
    connected: Option<ConnectedEvent>,
    end: Option<EndInfo>,
    /// The session thread returned (with this result, taken by `wait`).
    done: Option<Result<()>>,
    finished: bool,
}

pub(crate) struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn record(&self, e: &Event) {
        let mut st = self.lock();
        match e {
            Event::Receiver(r) => {
                let known = st.receivers.get(&r.name).map(|known| known.lost);
                if known.is_none() {
                    st.order.push(r.name.clone());
                }
                let lost = match r.state {
                    ReceiverState::Asks => known.unwrap_or(false),
                    state => state == ReceiverState::Lost,
                };
                st.receivers.insert(
                    r.name.clone(),
                    ReceiverInfo {
                        name: r.name.clone(),
                        state: r.state,
                        lost,
                        error: r.error.clone(),
                        code: r.code.clone(),
                    },
                );
            }
            Event::Connected(c) => st.connected = Some(c.clone()),
            Event::Started(s) => st.started = Some(s.clone()),
            Event::Stats(s) => st.stats = Some(s.clone()),
            Event::Playback(p) => st.playback = Some(*p),
            Event::End(e) => st.end = Some(e.clone()),
            _ => {}
        }
        if st.queue.len() >= EVENT_QUEUE {
            st.queue.pop_front();
        }
        st.queue.push_back(e.clone());
        drop(st);
        self.cv.notify_all();
    }
}

/// A running session. Stop it with [`stop`](Session::stop), let it end
/// with [`wait`](Session::wait); dropping it stops it (and blocks until
/// every receiver got its teardown, a few seconds at most).
///
/// Events: [`poll_events`](Session::poll_events) drains a queue (the
/// latest 256), `Options::on_event` calls a function on a thread of the
/// session's own; the snapshots ([`receivers`](Session::receivers),
/// [`stats`](Session::stats), …) need neither.
pub struct Session {
    shared: Arc<Shared>,
    stop: Stop,
    thread: Option<JoinHandle<()>>,
    dispatcher: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

/// Requests a session's stop from anywhere (another thread, a signal
/// handler's thread). Cloning shares the request.
///
/// [`Session::stopper`] stops a running session. One made up front and given
/// to [`Options::stopper`](crate::Options::stopper) also stops a session that
/// still connects or pairs.
#[derive(Clone, Debug, Default)]
pub struct Stopper(pub(super) Stop);

impl Stopper {
    /// A stopper for one session to come; a stop cannot be taken back.
    pub fn new() -> Stopper {
        Stopper::default()
    }

    /// Stops the session now (no playout of what is queued); the
    /// receivers get their TEARDOWN.
    pub fn stop(&self) {
        self.0.request();
    }

    /// Whether a stop was requested.
    pub fn stopped(&self) -> bool {
        self.0.requested()
    }
}

/// What starting a session returns when its [`Stopper`] was used.
pub(super) fn stopped_error() -> Error {
    Error::closed("stopped before the receivers were connected").with_code("stopped")
}

impl Session {
    /// Runs `job` on a thread of its own. `ctx` brings the stop token and
    /// the storage; its events go to the session (and then to `ctx.events`
    /// if that listens).
    pub(crate) fn spawn(
        job: impl FnOnce(&Ctx) -> Result<()> + Send + 'static,
        mut ctx: Ctx,
        mut callback: Option<Callback>,
    ) -> Result<Session> {
        crate::util::timer::raise_resolution();
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
        });
        // `None` ends the dispatcher: the sender lives on in clones of the
        // events handle, e.g. that of a reconnect attempt still under way.
        let (tx, rx) = mpsc::channel::<Option<Event>>();
        let dispatcher = match callback.take() {
            Some(mut f) => Some(
                std::thread::Builder::new()
                    .name("crabplay-events".into())
                    .spawn(move || {
                        while let Ok(Some(e)) = rx.recv() {
                            f(&e);
                        }
                    })
                    .map_err(|e| Error::io("spawn the event thread", e))?,
            ),
            None => None,
        };
        let outer = ctx.events.clone();
        let s = shared.clone();
        let send = tx.clone();
        let dispatches = dispatcher.is_some();
        ctx.events = Events::to(move |e| {
            s.record(&e);
            if dispatches {
                let _ = send.send(Some(e.clone()));
            }
            outer.emit(e);
        });
        let stop = ctx.stop.clone();
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("crabplay-session".into())
            .spawn(move || {
                let rv = job(&ctx);
                let _ = tx.send(None);
                let mut st = s.lock();
                st.done = Some(rv);
                st.finished = true;
                drop(st);
                s.cv.notify_all();
            })
            .map_err(|e| Error::io("spawn the session thread", e))?;
        Ok(Session {
            shared,
            stop,
            thread: Some(thread),
            dispatcher,
        })
    }

    /// Blocks until the receivers are connected (the input opens next),
    /// or the session ended (then its error, `stopped` if it was stopped).
    pub(crate) fn wait_connected(&mut self) -> Result<()> {
        let mut stopped = None;
        let mut st = self.shared.lock();
        loop {
            if st.connected.is_some() {
                return Ok(());
            }
            if self.stop.requested() {
                let since = *stopped.get_or_insert_with(Instant::now);
                if !st.finished && since.elapsed() >= CANCEL_WAIT {
                    // It ends by itself, with the teardown if one is due.
                    self.thread = None;
                    self.dispatcher = None;
                }
                if st.finished || self.thread.is_none() {
                    return Err(stopped_error());
                }
            }
            if st.finished {
                return match st.done.take() {
                    Some(Err(e)) => {
                        st.done = Some(Err(e.clone_lossy()));
                        Err(e)
                    }
                    _ => Err(Error::closed("the session ended before it connected")),
                };
            }
            // Nothing signals the stop: look again soon.
            st = self
                .shared
                .cv
                .wait_timeout(st, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub(crate) fn state_handle(&self) -> StateHandle {
        StateHandle(self.shared.clone())
    }

    /// Where the session is.
    pub fn state(&self) -> SessionState {
        let st = self.shared.lock();
        if st.finished || st.end.is_some() {
            SessionState::Ended
        } else if st.started.is_some() || st.playback.is_some() {
            SessionState::Streaming
        } else {
            SessionState::Connecting
        }
    }

    /// The events since the last call (at most the latest 256).
    pub fn poll_events(&mut self) -> Vec<Event> {
        self.shared.lock().queue.drain(..).collect()
    }

    /// The next event, waiting up to `timeout`; `None` when there was none
    /// (or the session is over and every event was taken).
    pub fn next_event(&mut self, timeout: Duration) -> Option<Event> {
        let until = Instant::now() + timeout;
        let mut st = self.shared.lock();
        loop {
            if let Some(e) = st.queue.pop_front() {
                return Some(e);
            }
            let now = Instant::now();
            if st.finished || now >= until {
                return None;
            }
            st = self
                .shared
                .cv
                .wait_timeout(st, until - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Every receiver's latest state, in the order they were first
    /// reported.
    pub fn receivers(&self) -> Vec<ReceiverInfo> {
        let st = self.shared.lock();
        st.order
            .iter()
            .filter_map(|n| st.receivers.get(n).cloned())
            .collect()
    }

    /// The latest counters (once a second while a picture is sent).
    pub fn stats(&self) -> Option<Stats> {
        self.shared.lock().stats.clone()
    }

    /// How the file plays that the receiver plays by itself.
    pub fn playback(&self) -> Option<Playback> {
        self.shared.lock().playback
    }

    /// The plan, once streaming started.
    pub fn started(&self) -> Option<Started> {
        self.shared.lock().started.clone()
    }

    /// The receivers that are connected, once they are, and what they get.
    pub fn connected(&self) -> Option<ConnectedEvent> {
        self.shared.lock().connected.clone()
    }

    /// A handle that stops the session from another thread.
    pub fn stopper(&self) -> Stopper {
        Stopper(self.stop.clone())
    }

    /// Stops now (no playout of what is queued): every receiver gets its
    /// TEARDOWN. Returns how the session ended.
    pub fn stop(mut self) -> Result<EndInfo> {
        self.stop.request();
        self.join()
    }

    /// Waits until the session ends by itself (the input ended, every
    /// receiver left) or is stopped.
    pub fn wait(mut self) -> Result<EndInfo> {
        self.join()
    }

    /// Waits up to `timeout`; `true` when the session is over (then
    /// [`wait`](Session::wait) returns at once).
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        let mut st = self.shared.lock();
        while !st.finished {
            let now = Instant::now();
            if now >= until {
                return false;
            }
            st = self
                .shared
                .cv
                .wait_timeout(st, until - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    fn join(&mut self) -> Result<EndInfo> {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(d) = self.dispatcher.take() {
            let _ = d.join();
        }
        let mut st = self.shared.lock();
        let end = st.end.clone();
        match st.done.take() {
            Some(Err(e)) => Err(e),
            _ => Ok(end.unwrap_or_else(|| {
                EndInfo::new(if self.stop.requested() {
                    EndReason::Stopped
                } else {
                    EndReason::Eof
                })
            })),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.thread.is_some() {
            // Not once it is over: the program may start another session
            // with the same stopper (as the retry after pairing does).
            if !self.shared.lock().finished {
                self.stop.request();
            }
            let _ = self.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::ReceiverEvent;
    use crate::storage::Storage;

    #[test]
    fn a_receiver_that_asks_after_a_loss_is_still_lost() {
        use ReceiverState::*;
        let session = Session::spawn(|_| Ok(()), Ctx::new(Storage::memory()), None).unwrap();
        let events = [Asks, Connected, Lost, Asks, Lost, Reconnected, Asks];
        let lost = events.map(|state| {
            let event = ReceiverEvent::new("TV", state, None);
            session.shared.record(&Event::Receiver(event));
            session.receivers()[0].lost
        });
        assert_eq!(lost, [false, false, true, true, true, false, false]);
    }

    #[test]
    fn stop_does_not_wait_for_a_reconnect_attempt() {
        // A reconnect attempt keeps a clone of the context (and with it the
        // events handle) past the end of the session.
        let (release, attempt) = mpsc::channel::<()>();
        let (seen, events) = mpsc::channel();
        let job = move |ctx: &Ctx| {
            let held = ctx.clone();
            std::thread::spawn(move || {
                let _ = attempt.recv();
                drop(held);
            });
            ctx.events.emit(Event::Stats(Stats::default()));
            Ok(())
        };
        let callback: Callback = Box::new(move |e| seen.send(e.clone()).unwrap());
        let session = Session::spawn(job, Ctx::new(Storage::memory()), Some(callback)).unwrap();
        let (done, stopped) = mpsc::channel();
        std::thread::spawn(move || done.send(session.stop().is_ok()));
        assert_eq!(stopped.recv_timeout(Duration::from_secs(10)), Ok(true));
        // Every event was delivered before the end.
        assert_eq!(events.try_recv(), Ok(Event::Stats(Stats::default())));
        drop(release);
    }
}
