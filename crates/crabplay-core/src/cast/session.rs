//! What a receiver runs: launching the app that does what we want, noticing
//! when it is gone, and leaving it.
//!
//! Sources: openscreen (BSD-3-Clause) `cast/receiver/application_agent.cc`,
//! `cast/sender/`; Chromium (BSD-3-Clause)
//! `components/media_router/common/providers/cast/channel/`.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::channel::Channel;
use super::proto::namespace;
use crate::ctx::Ctx;
use crate::error::{Error, Result};
use crate::events::ReceiverState;
use crate::net::target::Target;

/// The receiver itself, as a destination.
const PLATFORM: &str = "receiver-0";

/// How long the receiver may take for an answer.
const ANSWER: Duration = Duration::from_secs(5);
/// The same for one that not every receiver may know.
const DESCRIBE: Duration = Duration::from_millis(700);
/// How long an app may take to start: a TV may have to wake up, or asks its
/// viewer first.
const LAUNCH: Duration = Duration::from_secs(60);
/// How often to ask whether the app runs: not every receiver says so.
const ASK_AGAIN: Duration = Duration::from_millis(500);
/// How long ending the app may take.
const STOP: Duration = Duration::from_secs(1);
/// The same for one that somebody else started, to make room for ours.
const END_OTHERS: Duration = Duration::from_secs(3);
/// The longest wait before looking whether the session was stopped.
pub const STEP: Duration = Duration::from_millis(100);

/// An app that runs on a receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
struct App {
    /// Which app it is.
    id: String,
    /// This run of it.
    session: String,
    /// Where it takes messages.
    transport: String,
    /// What a receiver shows when nothing else runs.
    idle: bool,
    /// What it takes messages about, if the receiver says so.
    namespaces: Vec<String>,
}

impl App {
    fn parse(app: &Value) -> Option<App> {
        let text = |name: &str| app[name].as_str().map(str::to_owned);
        let namespaces = app["namespaces"].as_array().into_iter().flatten();
        let namespaces = namespaces.filter_map(|n| n["name"].as_str());
        Some(App {
            id: text("appId")?,
            session: text("sessionId")?,
            transport: text("transportId").unwrap_or_default(),
            idle: app["isIdleScreen"].as_bool().unwrap_or(false),
            namespaces: namespaces.map(str::to_owned).collect(),
        })
    }
}

/// A connection to a receiver, and the app that runs there for us.
pub struct Session {
    channel: Channel,
    ctx: Ctx,
    /// The receiver.
    name: String,
    /// The number of the last request.
    last: u64,
    /// What the receiver runs, as far as it said.
    running: Vec<App>,
    /// The one that was launched or joined for this session.
    app: Option<App>,
    /// The app that was asked for and does not run yet.
    launching: Option<String>,
    /// The receiver is switched off, as far as its viewers see.
    standby: bool,
}

/// Somebody uses the receiver for something else by now.
pub fn taken() -> Error {
    Error::closed("something else was started on the receiver").with_code("taken")
}

/// The runs of apps that this program launched, by their numbers, the newest
/// first: after the connection was lost, they tell what is left of a session
/// from what somebody else started. They stay when an app was told to end: it
/// may take its time, and a new connection may hear later that it did.
static LAUNCHED: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
/// So many of them are enough.
const MAX_LAUNCHED: usize = 50;

fn launched() -> MutexGuard<'static, VecDeque<String>> {
    LAUNCHED.lock().unwrap_or_else(|e| e.into_inner())
}

impl Session {
    /// Connects to `target`, and hears what it runs.
    pub fn connect(target: &Target, ctx: &Ctx) -> Result<Session> {
        let mut session = Session {
            channel: Channel::connect(target.addr)?,
            ctx: ctx.clone(),
            name: target.label(),
            last: 0,
            running: Vec::new(),
            app: None,
            launching: None,
            standby: false,
        };
        session.greet(PLATFORM)?;
        let asked = session.ask_status()?;
        let until = Instant::now() + ANSWER;
        while Instant::now() < until {
            session.check_stop()?;
            let answer = session.receive(STEP)?;
            if answer.is_some_and(|a| a.is(namespace::RECEIVER, asked)) {
                return Ok(session);
            }
        }
        Err(Error::timeout("cast: the receiver does not answer"))
    }

    /// An error once the user stopped the session.
    pub fn check_stop(&self) -> Result<()> {
        match self.ctx.stop.requested() {
            true => Err(Error::closed("stopped").with_code("stopped")),
            false => Ok(()),
        }
    }

    /// Opens a connection to a destination, which has to come first.
    fn greet(&self, destination: &str) -> Result<()> {
        let hello = json!({"type": "CONNECT", "origin": {}, "userAgent": "CrabPlay"});
        self.channel
            .send(destination, namespace::CONNECTION, &hello)
    }

    /// Sends a request, and returns its number.
    fn send(&mut self, destination: &str, namespace: &str, mut request: Value) -> Result<u64> {
        self.last += 1;
        request["requestId"] = self.last.into();
        self.channel.send(destination, namespace, &request)?;
        Ok(self.last)
    }

    fn ask_status(&mut self) -> Result<u64> {
        let request = json!({"type": "GET_STATUS"});
        self.send(PLATFORM, namespace::RECEIVER, request)
    }

    /// What the receiver says that it is; nothing if it does not know this
    /// request.
    pub fn describe(&mut self) -> Result<Value> {
        let request = json!({"type": "GET_DEVICE_INFO"});
        let asked = self.send(PLATFORM, namespace::DISCOVERY, request)?;
        let until = Instant::now() + DESCRIBE;
        while Instant::now() < until {
            let answer = self.receive(STEP)?;
            if let Some(answer) = answer.filter(|a| a.is(namespace::DISCOVERY, asked)) {
                return Ok(answer.payload);
            }
        }
        Ok(Value::Null)
    }

    /// Sends a request to the app, and returns its number.
    pub fn send_app(&mut self, namespace: &str, mut request: Value) -> Result<u64> {
        let app = self.app.clone();
        let app = app.ok_or_else(|| Error::closed("cast: no app runs"))?;
        request["sessionId"] = app.session.into();
        self.send(&app.transport, namespace, request)
    }

    /// Tells the app something that is no numbered request.
    pub fn tell_app(&self, namespace: &str, message: &Value) -> Result<()> {
        let app = self.app.as_ref();
        let app = app.ok_or_else(|| Error::closed("cast: no app runs"))?;
        self.channel.send(&app.transport, namespace, message)
    }

    /// The next message, if one arrives within `wait`, after taking in what it
    /// says about the receiver.
    pub fn receive(&mut self, wait: Duration) -> Result<Option<Said>> {
        let Some(message) = self.channel.receive(wait)? else {
            return Ok(None);
        };
        debug!("cast: from {}: {}", message.source, message.payload);
        // What is no JSON says nothing.
        let said = Said {
            namespace: message.namespace,
            payload: serde_json::from_str(&message.payload).unwrap_or_default(),
        };
        match (&*said.namespace, said.kind()) {
            (namespace::CONNECTION, "CLOSE") if message.source == PLATFORM => {
                return Err(Error::closed("cast: the receiver hung up"));
            }
            (namespace::CONNECTION, "CLOSE") => {
                self.running.retain(|a| a.transport != message.source);
            }
            (namespace::RECEIVER, "RECEIVER_STATUS") => {
                let status = &said.payload["status"];
                self.standby = status["isStandBy"].as_bool().unwrap_or(self.standby);
                let apps = &status["applications"];
                // Without the list, either nothing runs or it is only about
                // something else, such as the volume.
                match apps.as_array() {
                    Some(apps) => self.running = apps.iter().filter_map(App::parse).collect(),
                    None if said.answers().is_some() => self.running.clear(),
                    None => {
                        self.ask_status()?;
                    }
                }
            }
            _ => {}
        }
        Ok(Some(said))
    }

    /// Whether our app still runs.
    pub fn has_app(&self) -> bool {
        let app = self.app.as_ref();
        app.is_some_and(|app| self.running.iter().any(|a| a.session == app.session))
    }

    /// Whether nothing runs that somebody may have started.
    pub fn is_idle(&self) -> bool {
        self.running.iter().all(|a| a.idle)
    }

    /// Whether it was switched off, or runs something that this program did
    /// not start.
    pub fn is_taken(&self) -> bool {
        let ours = |a: &App| launched().contains(&a.session);
        self.standby || !self.running.iter().all(|a| a.idle || ours(a))
    }

    /// Whether our app takes messages about `namespace`.
    pub fn app_knows(&self, namespace: &str) -> bool {
        let app = self.app.as_ref();
        app.is_some_and(|a| {
            a.namespaces.is_empty() || a.namespaces.iter().any(|name| name == namespace)
        })
    }

    /// Asks the receiver to run the app `id`, which [`wait_app`](Self::wait_app)
    /// waits for. If it does already, whoever started that shares it with us,
    /// and this returns false.
    pub fn launch(&mut self, id: &str) -> Result<bool> {
        if self.running.iter().any(|a| a.id == id) {
            return Ok(false);
        }
        let request = json!({"type": "LAUNCH", "appId": id});
        self.send(PLATFORM, namespace::RECEIVER, request)?;
        self.launching = Some(id.to_owned());
        Ok(true)
    }

    /// The app `id`, once it takes messages.
    fn find(&self, id: &str) -> Option<App> {
        let mut running = self.running.iter();
        let app = running.find(|a| a.id == id && !a.transport.is_empty());
        app.cloned()
    }

    /// Waits until the app `id` runs, and connects to it.
    pub fn wait_app(&mut self, id: &str) -> Result<()> {
        let until = Instant::now() + LAUNCH;
        let mut asked = Instant::now();
        loop {
            self.check_stop()?;
            if let Some(app) = self.find(id) {
                self.greet(&app.transport)?;
                if self.launching.take().is_some() {
                    let mut launched = launched();
                    launched.push_front(app.session.clone());
                    launched.truncate(MAX_LAUNCHED);
                }
                self.app = Some(app);
                return Ok(());
            }
            if Instant::now() > until {
                return Err(Error::timeout("the receiver did not start its player"));
            }
            if asked.elapsed() > ASK_AGAIN {
                asked = Instant::now();
                self.ask_status()?;
            }
            if let Some(said) = self.receive(STEP)? {
                self.launching(&said)?;
            }
        }
    }

    /// Takes in what the receiver says about a launch.
    fn launching(&mut self, said: &Said) -> Result<()> {
        let payload = &said.payload;
        match (said.kind(), payload["status"].as_str()) {
            ("LAUNCH_STATUS", Some("USER_PENDING_AUTHORIZATION")) => {
                info!("{} asks whether to allow this", self.name);
                let events = &self.ctx.events;
                events.receiver(&self.name, ReceiverState::Asks, None);
                Ok(())
            }
            ("LAUNCH_ERROR", _) => {
                self.launching = None;
                let refused = ["USER_NOT_ALLOWED", "USER_NOTIFICATIONS_DISABLED"];
                let why = |name: &str| payload[name].as_str().unwrap_or_default();
                if refused.contains(&why("extendedError")) {
                    let e = Error::protocol("the receiver does not allow this");
                    return Err(e.with_code("refused"));
                }
                Err(Error::unsupported(format!(
                    "the receiver cannot start its player ({})",
                    why("reason")
                )))
            }
            _ => Ok(()),
        }
    }

    /// Goes on with the app that `before` had, if it still runs.
    pub fn resume(&mut self, before: &Session) -> Result<()> {
        self.app.clone_from(&before.app);
        self.last = before.last;
        match &self.app {
            Some(app) if self.has_app() => self.greet(&app.transport),
            _ => Ok(()),
        }
    }

    /// Ends our app, unless something else runs by now.
    pub fn stop_app(&mut self) -> Result<()> {
        // It may have been asked for only a moment ago.
        if let Some(id) = self.launching.take() {
            self.wait(STOP, |s| s.find(&id).is_some())?;
            // The next session of this program may have found it first.
            let app = self.find(&id);
            self.app = app.filter(|a| !launched().contains(&a.session));
        }
        if !self.has_app() {
            return Ok(());
        }
        if let Some(app) = self.app.clone() {
            // A receiver that is hung up on too early goes on.
            self.end(&app.session, STOP)?;
        }
        let bye = json!({"type": "CLOSE"});
        self.channel.send(PLATFORM, namespace::CONNECTION, &bye)
    }

    /// Ends the app `id` if it runs already, whoever started that.
    pub fn end_running(&mut self, id: &str) -> Result<()> {
        let running = self.running.iter().find(|a| a.id == id).cloned();
        match running {
            Some(app) => self.end(&app.session, END_OTHERS),
            None => Ok(()),
        }
    }

    /// Ends this run of an app, and waits for that at most as long as said.
    fn end(&mut self, session: &str, patience: Duration) -> Result<()> {
        let request = json!({"type": "STOP", "sessionId": session});
        self.send(PLATFORM, namespace::RECEIVER, request)?;
        let gone = |s: &Session| s.running.iter().all(|a| a.session != session);
        self.wait(patience, gone)
    }

    /// Listens to the receiver until `done`, for a while.
    fn wait(&mut self, patience: Duration, done: impl Fn(&Session) -> bool) -> Result<()> {
        let until = Instant::now() + patience;
        while !done(self) && Instant::now() < until {
            self.receive(STEP)?;
        }
        Ok(())
    }
}

/// A message from the receiver or its app.
#[derive(Debug)]
pub struct Said {
    pub namespace: String,
    pub payload: Value,
}

impl Said {
    pub fn kind(&self) -> &str {
        self.payload["type"].as_str().unwrap_or_default()
    }

    /// The number of the request that this answers.
    pub fn answers(&self) -> Option<u64> {
        self.payload["requestId"].as_u64().filter(|&id| id != 0)
    }

    /// Whether it is the answer to the request `id`.
    pub fn is(&self, namespace: &str, id: u64) -> bool {
        self.namespace == namespace && self.answers() == Some(id)
    }
}
