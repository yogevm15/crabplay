//! What a receiver runs: launching the app that does what we want, noticing
//! when it is gone, and leaving it.
//!
//! Sources: openscreen (BSD-3-Clause) `cast/receiver/application_agent.cc`,
//! `cast/sender/`; Chromium (BSD-3-Clause)
//! `components/media_router/common/providers/cast/channel/`.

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
/// How long an app may take to start: a TV may have to wake up, or asks its
/// viewer first.
const LAUNCH: Duration = Duration::from_secs(60);
/// How often to ask whether the app runs: not every receiver says so.
const ASK_AGAIN: Duration = Duration::from_millis(500);
/// How long ending the app may take.
const STOP: Duration = Duration::from_secs(1);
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
}

impl App {
    fn parse(app: &Value) -> Option<App> {
        let text = |name: &str| app[name].as_str().map(str::to_owned);
        Some(App {
            id: text("appId")?,
            session: text("sessionId")?,
            transport: text("transportId").unwrap_or_default(),
            idle: app["isIdleScreen"].as_bool().unwrap_or(false),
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

    /// Sends a request to the app, and returns its number.
    pub fn send_app(&mut self, namespace: &str, mut request: Value) -> Result<u64> {
        let app = self.app.clone();
        let app = app.ok_or_else(|| Error::closed("cast: no app runs"))?;
        request["sessionId"] = app.session.into();
        self.send(&app.transport, namespace, request)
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
                let apps = &said.payload["status"]["applications"];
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
                self.app = Some(app);
                self.launching = None;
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
            self.wait(|s| s.find(&id).is_some())?;
            self.app = self.find(&id);
        }
        if !self.has_app() {
            return Ok(());
        }
        let session = self.app.as_ref().map(|a| a.session.clone());
        let request = json!({"type": "STOP", "sessionId": session});
        self.send(PLATFORM, namespace::RECEIVER, request)?;
        // A receiver that is hung up on too early goes on.
        self.wait(|s| !s.has_app())?;
        let bye = json!({"type": "CLOSE"});
        self.channel.send(PLATFORM, namespace::CONNECTION, &bye)
    }

    /// Listens to the receiver until `done`, for a while.
    fn wait(&mut self, done: impl Fn(&Session) -> bool) -> Result<()> {
        let until = Instant::now() + STOP;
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
