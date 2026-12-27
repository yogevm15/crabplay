//! The Miracast sender (Wi-Fi Display): a [`Sink`] for receivers that show
//! the screen of Windows and Android.
//!
//! The roles are the wrong way round at first sight: the receiver connects to
//! the sender, which asks it what it takes. How it learns where to connect is
//! the only thing that differs between the local network ([`mice`]) and Wi-Fi
//! Direct, by which receivers can be reached that are on no network, or behind
//! a firewall. Then come the questions and the terms ([`rtsp`], [`wfd`]), and
//! a transport stream with H.264 and PCM or AAC over UDP ([`rtp`]).
//!
//! [`connect`] goes as far as knowing what the receiver takes. Which picture
//! the session makes of that, it is told in [`Sink::start`], which also starts
//! two threads: `miracast-control` answers the receiver and asks whether it is
//! still there; `miracast-media` sends the stream.

use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind, Result};
use crate::events::ReceiverState;
use crate::media::aac;
use crate::media::clock::{SessionClock, SinkClock, Tolerance};
use crate::media::h264::{self, nal_type, AvcConfig};
use crate::media::pcm::Pcm;
use crate::media::ts::Sound;
use crate::net::direct::{Direct, Joined};
use crate::net::iface;
use crate::net::target::Target;
use crate::types::{
    AudioInfo, Capabilities, EncodedFrame, KeyframeNeed, Mode, Profile, Sink, SinkStatus,
    TrackKind, VideoInfo, VideoProgress, Wish, VIDEO_CLOCK_RATE,
};
use crate::util::ratio::Ratio;
use crate::util::stop::Stop;
use crate::util::thread::join_until;
use crate::util::time::ticks_to_duration;

#[cfg(test)]
pub mod fake_sink;
mod mice;
mod rtp;
mod rtsp;
mod wfd;

use mice::{Dialect, Invitation, Status};
use rtp::{Clock, End, Picture, Sender, Shared, SoundFrame, Wire};
use rtsp::{Control, Said};
use wfd::Offer;

/// The usual port for the receiver to connect to: a firewall can have a rule
/// for it. It is told another one if this is taken.
const PORT: u16 = 7236;
/// Some receivers with a Broadcom chip connect to this one after they were
/// joined by Wi-Fi Direct, whatever they were told.
const BROADCOM_PORT: u16 = 8554;
/// How long a receiver may take to connect to us.
const DIAL_BACK: Duration = Duration::from_secs(30);
/// One that has not done so by now most likely asks its viewer first.
const ASKS: Duration = Duration::from_secs(3);
/// One that does not understand the invitation hangs up at once.
const CONFUSED: Duration = Duration::from_secs(2);
/// The pause between two looks at who connects.
const POLL: Duration = Duration::from_millis(20);

/// How much later than taken pictures are shown at least: time to send them.
/// The receiver adds what it needs itself.
const LEAD_MS: u32 = 60;
/// The same with sound. That comes in larger pieces, and what is late is not
/// heard.
const LPCM_LEAD_MS: u32 = 100;
/// The encoder needs a whole frame, and the next one.
const AAC_LEAD_MS: u32 = 140;
/// Without CABAC and B-frames, more is hardly worth it over Wi-Fi.
const MAX_BITRATE_KBPS: u32 = 12_000;

/// Below this frequency, in MHz, is the slow band of Wi-Fi, which is shared
/// with the neighbours. A picture over Wi-Fi Direct is smaller there.
const FAST_MHZ: u32 = 3000;
const SLOW_LINES: u32 = 720;
const SLOW_BITRATE_KBPS: u32 = 6_000;

/// We ask the receiver this often whether it is still there. It is lost when
/// it says nothing for so long. (It would wait for 30 s for us.)
const KEEPALIVE: Duration = Duration::from_secs(5);
const SILENT: Duration = Duration::from_secs(12);
/// How long the receiver may take to end the session when we ask it to, and
/// how long that may take in all.
const TEARDOWN: Duration = Duration::from_secs(2);
const STOP_WAIT: Duration = Duration::from_millis(2500);

fn stopped() -> Error {
    Error::closed("stopped").with_code("stopped")
}

fn ended() -> Error {
    Error::closed("the receiver ended the session")
}

/// Whether the receiver answers. One that is not on the network is only asked
/// when it is joined.
#[cfg(all(target_os = "linux", feature = "portal"))]
pub fn check(target: &Target, ctx: &Ctx) -> Result<()> {
    if direct_way(target, ctx).is_some() {
        return Ok(());
    }
    if !target.on_network() {
        return Err(needs_direct(target));
    }
    mice::reach(target.addr, &ctx.stop).map(drop)
}

/// Connects to a receiver and asks it what it takes.
pub fn connect(target: &Target, wish: &Wish, ctx: &Ctx) -> Result<Box<dyn Sink>> {
    let plug = |socket| -> Box<dyn Wire> { Box::new(socket) };
    let sink = MiracastSink::connect(target, wish, ctx, Box::new(plug))?;
    Ok(Box::new(sink))
}

/// The Wi-Fi Direct address of the receiver and the means to join it, if both
/// are there.
fn direct_way<'a>(target: &Target, ctx: &'a Ctx) -> Option<([u8; 6], &'a Direct)> {
    let mac = target.receiver.as_ref()?.miracast.as_ref()?.mac?;
    Some((mac, ctx.direct.as_ref()?))
}

fn needs_direct(target: &Target) -> Error {
    Error::unsupported(format!(
        "{} is not on the network, and Wi-Fi Direct is not available here",
        target.label()
    ))
}

/// A receiver that has connected to us, and what that depends on.
struct Link {
    control: Control,
    peer: IpAddr,
    /// Over the network.
    invitation: Option<Invitation>,
    /// Over Wi-Fi Direct. Last: the goodbyes of the others need it.
    _joined: Option<Joined>,
}

/// What [`meet`] finds out.
struct Contact {
    link: Link,
    offer: Offer,
    /// Where the stream comes from.
    socket: UdpSocket,
    /// The connection does not carry the best picture.
    slow: bool,
}

/// Has the receiver connect to us. Over the network if it is there: that
/// leaves the Wi-Fi as it is.
fn meet(target: &Target, ctx: &Ctx) -> Result<Contact> {
    let direct = direct_way(target, ctx);
    if !target.on_network() {
        let (mac, direct) = direct.ok_or_else(|| needs_direct(target))?;
        return join(target, mac, direct, ctx);
    }
    invite(target, ctx).or_else(|e| match direct {
        Some((mac, direct)) if !matches!(e.code(), Some("stopped" | "refused")) => {
            info!("miracast: {}: {e}; trying Wi-Fi Direct", target.label());
            // The first one is what the user expects to work.
            join(target, mac, direct, ctx).map_err(|second| match second.code() {
                Some("stopped") => second,
                _ => {
                    debug!("miracast: {second}");
                    e
                }
            })
        }
        _ => Err(e),
    })
}

fn listen(ip: IpAddr, port: u16) -> Result<TcpListener> {
    let listener = TcpListener::bind((ip, port)).and_then(|l| {
        l.set_nonblocking(true)?;
        Ok(l)
    });
    listener.map_err(|e| Error::io("miracast: listen for the receiver", e))
}

fn port_of(listener: &TcpListener) -> Result<u16> {
    let addr = listener.local_addr();
    Ok(addr
        .map_err(|e| Error::io("miracast: listen for the receiver", e))?
        .port())
}

/// Takes the connection of whoever is waiting at `listener`, if `is_receiver`,
/// and asks what it takes. The stream will come from `media_port`. A
/// connection that comes to nothing goes to `failure`: another one may follow.
fn answer(
    listener: &TcpListener,
    is_receiver: impl Fn(&TcpStream, IpAddr) -> bool,
    media_port: u16,
    stop: &Stop,
    failure: &mut Option<Error>,
) -> Option<(Control, IpAddr, String)> {
    let (socket, from) = listener.accept().ok()?;
    // Anybody else on the network would get to see the screen.
    if !is_receiver(&socket, from.ip()) {
        debug!("miracast: {} is not the receiver", from.ip());
        return None;
    }
    match Control::open(socket, media_port, wfd::QUESTIONS, stop) {
        Ok((control, answers)) => Some((control, from.ip(), answers)),
        Err(e) => {
            debug!("miracast: {}: {e}", from.ip());
            *failure = Some(e);
            None
        }
    }
}

/// The receiver is there, but does not connect to us.
fn blocked(target: &Target, port: u16) -> Error {
    Error::timeout(format!(
        "{} answered, but did not connect to this computer: somebody has to allow it there, or \
         a firewall is in the way here (allow CrabPlay to receive connections, TCP port {port})",
        target.label()
    ))
    .with_code("blocked")
}

/// Tells a receiver on the network where to connect.
fn invite(target: &Target, ctx: &Ctx) -> Result<Contact> {
    let stop = &ctx.stop;
    let local = iface::local_addr_for(target.addr.ip())?;
    let (media, media_port) = media_socket(local)?;
    let listener = listen(local, PORT).or_else(|_| listen(local, 0))?;
    let port = port_of(&listener)?;
    let send = |dialect| {
        let socket = mice::reach(target.addr, stop)?;
        Invitation::send(socket, port, dialect)
    };
    let name = target.label();

    let mut invitation = send(Dialect::Microsoft)?;
    let mut dialect = Dialect::Microsoft;
    let mut sent = Instant::now();
    let until = sent + DIAL_BACK;
    let mut asks_at = Some(sent + ASKS);
    // Why the last connection came to nothing.
    let mut failure = None;
    debug!("miracast: {name} is told to connect to {local}:{port}");
    loop {
        if stop.requested() {
            return Err(stopped());
        }
        if asks_at.take_if(|at| Instant::now() >= *at).is_some() {
            ctx.events.receiver(&name, ReceiverState::Asks, None);
        }
        // First: it may close this connection once it has made the other.
        let status = invitation.status();
        let is_receiver = |_: &TcpStream, from| target.is_at(from);
        let answered = answer(&listener, is_receiver, media_port, stop, &mut failure);
        if let Some((control, peer, answers)) = answered {
            return Ok(Contact {
                link: Link {
                    control,
                    peer,
                    invitation: Some(invitation),
                    _joined: None,
                },
                offer: Offer::parse(&answers)?,
                socket: media,
                slow: false,
            });
        }
        match status {
            Status::Open if Instant::now() < until => std::thread::sleep(POLL),
            Status::Open => return Err(failure.unwrap_or_else(|| blocked(target, port))),
            Status::Stopped => {
                let e = Error::closed(format!("{name} declined the connection"));
                return Err(e.with_code("refused"));
            }
            Status::Closed if dialect == Dialect::Microsoft && sent.elapsed() < CONFUSED => {
                debug!("miracast: {name} hung up; trying the other kind of invitation");
                dialect = Dialect::Alliance;
                invitation = send(dialect).map_err(|_| blocked(target, port))?;
                sent = Instant::now();
            }
            Status::Closed => return Err(failure.unwrap_or_else(|| blocked(target, port))),
        }
    }
}

/// Joins a receiver by Wi-Fi Direct, which is how it learns our address.
fn join(target: &Target, mac: [u8; 6], direct: &Direct, ctx: &Ctx) -> Result<Contact> {
    let (stop, name) = (&ctx.stop, target.label());
    // Before the address exists: it may connect as soon as it does. So this
    // waits at every address, and `is_receiver` below looks at the right one.
    let everywhere = Ipv4Addr::UNSPECIFIED.into();
    let mut listeners = vec![listen(everywhere, PORT).or_else(|_| listen(everywhere, 0))?];
    let port = port_of(&listeners[0])?;
    listeners.extend(listen(everywhere, BROADCOM_PORT));

    // Most do at the first time.
    ctx.events.receiver(&name, ReceiverState::Asks, None);
    let (group, joined) = direct.join(mac, port, stop)?;
    let local = IpAddr::from(group.address);
    debug!("miracast: joined {name}, {local} on {:?} MHz", group.mhz);
    let (media, media_port) = media_socket(local)?;
    let is_receiver = |socket: &TcpStream, from| {
        let here = socket.local_addr().is_ok_and(|a| a.ip() == local);
        here && iface::is_neighbour(local, from)
    };
    let until = Instant::now() + DIAL_BACK;
    let mut failure = None;
    loop {
        for listener in &listeners {
            let answered = answer(listener, is_receiver, media_port, stop, &mut failure);
            if let Some((control, peer, answers)) = answered {
                return Ok(Contact {
                    link: Link {
                        control,
                        peer,
                        invitation: None,
                        _joined: Some(joined),
                    },
                    offer: Offer::parse(&answers)?,
                    socket: media,
                    slow: group.mhz.is_some_and(|mhz| mhz < FAST_MHZ),
                });
            }
        }
        if stop.requested() {
            return Err(stopped());
        }
        if Instant::now() > until {
            return Err(failure.unwrap_or_else(|| blocked(target, port)));
        }
        std::thread::sleep(POLL);
    }
}

/// A UDP socket at `local` with an even port, as RTP wants it.
fn media_socket(local: IpAddr) -> Result<(UdpSocket, u16)> {
    const TRIES: u32 = 50;
    let mut sockets = Vec::new();
    for _ in 0..TRIES {
        let bound = UdpSocket::bind((local, 0)).and_then(|s| Ok((s.local_addr()?.port(), s)));
        let (port, socket) = bound.map_err(|e| Error::io("miracast: bind", e))?;
        if port % 2 == 0 {
            return Ok((socket, port));
        }
        // Kept until the end, so that the next one is another.
        sockets.push(socket);
    }
    Err(Error::protocol("miracast: no even UDP port is free"))
}

/// Makes the way for the stream out of its socket.
type Plug = Box<dyn FnOnce(UdpSocket) -> Box<dyn Wire> + Send>;

/// The sound of the session on its way into the stream.
struct SoundState {
    /// The session's sample rate.
    rate: u32,
    pcm: Pcm,
    /// `None`: PCM.
    encoder: Option<aac::Encoder>,
}

impl SoundState {
    fn new(info: &AudioInfo, sound: Sound) -> Result<SoundState> {
        let (frame, encoder) = match sound {
            Sound::Lpcm => (rtp::LPCM_FRAME, None),
            Sound::Aac => (aac::FRAME, Some(aac::Encoder::new(rtp::SOUND_RATE)?)),
        };
        Ok(SoundState {
            rate: info.sample_rate,
            pcm: Pcm::new(info, rtp::SOUND_RATE, frame as u32),
            encoder,
        })
    }

    /// The frames of the stream that `frame` completes, each with the instant
    /// at which its first sample was recorded.
    fn encode(
        &mut self,
        frame: &EncodedFrame,
        clock: &SinkClock,
    ) -> Result<Vec<(Instant, Vec<u8>)>> {
        let captured = clock.instant(frame.pts, self.rate, Instant::now());
        let start = ticks_to_duration(frame.pts, self.rate);
        let at = |pts| captured + ticks_to_duration(pts, rtp::SOUND_RATE) - start;
        let mut out = Vec::new();
        let mut failed = None;
        self.pcm
            .push(frame.pts, &frame.data, |pts, pcm| match &mut self.encoder {
                None => out.push((at(pts), pcm.iter().flat_map(|s| s.to_be_bytes()).collect())),
                Some(encoder) => match encoder.encode(pts, pcm) {
                    Ok(encoded) => out.extend(encoded.map(|(pts, data)| (at(pts), data))),
                    Err(e) => failed = Some(e),
                },
            });
        failed.map_or(Ok(out), Err)
    }
}

/// What [`Sink::start`] sets up.
struct Media {
    clock: SinkClock,
    ticks: Clock,
    /// The level promised to the receiver, as H.264 writes it.
    level: u8,
    sound: Option<SoundState>,
    control: Option<JoinHandle<()>>,
    sender: Option<JoinHandle<()>>,
}

struct MiracastSink {
    name: String,
    caps: Capabilities,
    offer: Offer,
    lead: Duration,
    /// Until it is started.
    link: Option<Link>,
    socket: Option<UdpSocket>,
    plug: Option<Plug>,
    shared: Arc<Shared>,
    media: Option<Media>,
    clock: Option<SessionClock>,
}

impl MiracastSink {
    fn connect(target: &Target, wish: &Wish, ctx: &Ctx, plug: Plug) -> Result<MiracastSink> {
        let name = target.label();
        let Contact {
            link,
            offer,
            socket,
            slow,
        } = meet(target, ctx)?;
        let mut modes = offer.modes();
        if slow && modes.iter().any(|m| m.height <= SLOW_LINES) {
            modes.retain(|m| m.height <= SLOW_LINES);
        }
        let most = |f: fn(&Mode) -> u32| modes.iter().map(f).max().unwrap_or(0);
        let sound = offer.sound.filter(|_| wish.audio);
        let lead = match sound {
            None => LEAD_MS,
            Some(Sound::Lpcm) => LPCM_LEAD_MS,
            Some(Sound::Aac) => AAC_LEAD_MS,
        };
        let lead = wish.latency_ms.unwrap_or(lead).max(lead);
        let caps = Capabilities {
            max_width: most(|m| m.width),
            max_height: most(|m| m.height),
            max_fps: Ratio::integer(most(|m| m.fps)),
            profile: Profile::ConstrainedBaseline,
            audio_rate: sound.map(|_| rtp::SOUND_RATE),
            max_bitrate_kbps: Some(if slow {
                SLOW_BITRATE_KBPS
            } else {
                MAX_BITRATE_KBPS
            }),
            min_latency_ms: Some(lead),
            modes,
        };
        info!(
            "miracast: {name}: session ready (up to {}x{}, {})",
            caps.max_width,
            caps.max_height,
            match offer.sound {
                Some(Sound::Lpcm) => "PCM sound",
                Some(Sound::Aac) => "AAC sound",
                None => "no sound",
            }
        );
        Ok(MiracastSink {
            name,
            caps,
            offer,
            lead: Duration::from_millis(lead.into()),
            link: Some(link),
            socket: Some(socket),
            plug: Some(plug),
            shared: Arc::default(),
            media: None,
            clock: None,
        })
    }

    fn spawn(
        &self,
        name: &str,
        f: impl FnOnce(&Shared) + Send + 'static,
    ) -> Result<JoinHandle<()>> {
        let shared = self.shared.clone();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || f(&shared))
            .map_err(|e| Error::io(format!("miracast: spawn {name}"), e))
    }

    fn push_video(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        let media = self.media.as_mut().ok_or_else(not_started)?;
        let now = Instant::now();
        let capture = media.clock.instant(frame.pts, VIDEO_CLOCK_RATE, now);
        let picture = Picture {
            queued: now,
            keyframe: frame.keyframe,
            pts: media.ticks.at(capture + self.lead),
            data: at_level(&frame.data, media.level)?,
        };
        let mut accepted = false;
        self.shared.change(|st| accepted = st.push_picture(picture));
        Ok(match accepted {
            true => SinkStatus::Accepted,
            false => SinkStatus::Dropped,
        })
    }

    fn push_audio(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        let media = self.media.as_mut().ok_or_else(not_started)?;
        let Some(sound) = &mut media.sound else {
            return Ok(SinkStatus::Dropped);
        };
        let mut accepted = true;
        for (at, data) in sound.encode(frame, &media.clock)? {
            let pts = media.ticks.at(at + self.lead);
            self.shared
                .change(|st| accepted &= st.push_sound(SoundFrame { pts, data }));
        }
        Ok(match accepted {
            true => SinkStatus::Accepted,
            false => SinkStatus::Dropped,
        })
    }
}

fn not_started() -> Error {
    Error::protocol("miracast: push before start")
}

/// An access unit whose parameter sets, if it has any, say what the receiver
/// was promised.
fn at_level(data: &[u8], level: u8) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut put = |nal: &[u8]| {
        out.extend((nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    };
    for nal in h264::avcc_nals(data, 4) {
        let nal = nal?;
        match h264::nal_unit_type(nal) {
            Some(nal_type::SPS) => put(&h264::sps_without_delay(nal, level)?),
            _ => put(nal),
        }
    }
    Ok(out)
}

/// The stream's configuration as the receiver was promised it.
fn config_at_level(avcc: &[u8], level: u8) -> Result<AvcConfig> {
    let config = AvcConfig::parse(avcc)?;
    let sps = config.sps.iter().map(|s| h264::sps_without_delay(s, level));
    AvcConfig::from_parameter_sets(sps.collect::<Result<_>>()?, config.pps)
}

/// Talks to the receiver until the session ends.
fn converse(shared: &Shared, link: Link) {
    let Link {
        mut control,
        mut invitation,
        ..
    } = link;
    let mut asked = Instant::now();
    let end = loop {
        let stopping = {
            let mut st = shared.lock();
            st.heard = Some(control.heard());
            st.stopping
        };
        if stopping {
            if let Err(e) = tear_down(&mut control) {
                debug!("miracast: teardown: {e}");
            }
            return;
        }
        let now = Instant::now();
        match control.receive() {
            Ok(Some(Said::Play)) => shared.change(|st| st.play(now)),
            Ok(Some(Said::Pause)) => shared.change(|st| st.pause()),
            Ok(Some(Said::WantsKeyframe)) => shared.change(|st| st.request_keyframe(now)),
            Ok(Some(Said::Teardown)) => break End::Finished,
            Ok(Some(Said::Something) | None) => {}
            Err(e) if e.kind() == ErrorKind::Closed => break End::Finished,
            Err(e) => break End::Failed(e),
        }
        // One of the Wi-Fi Alliance's kind may close it once it has connected.
        let status = invitation.as_mut().map(Invitation::status);
        if status == Some(Status::Stopped) {
            break End::Finished;
        }
        let silent = control.heard().elapsed();
        if silent > SILENT {
            break End::Failed(Error::timeout(format!(
                "miracast: the receiver has said nothing for {} s",
                silent.as_secs()
            )));
        }
        if asked.elapsed() >= KEEPALIVE {
            asked = Instant::now();
            if let Err(e) = control.keep_alive() {
                break End::Failed(e);
            }
        }
    };
    match &end {
        End::Finished => info!("miracast: the receiver ended the session"),
        End::Failed(e) => debug!("{e}"),
    }
    shared.change(|st| st.end = Some(end));
}

/// Has the receiver end the session, so that it does not show its last picture
/// on and on.
fn tear_down(control: &mut Control) -> Result<()> {
    let until = Instant::now() + TEARDOWN;
    control.trigger_teardown()?;
    while Instant::now() < until {
        if control.receive()? == Some(Said::Teardown) {
            return Ok(());
        }
    }
    Err(Error::timeout("the receiver did not end the session"))
}

impl Sink for MiracastSink {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    fn set_clock(&mut self, clock: SessionClock) {
        self.clock = Some(clock);
    }

    fn start(&mut self, video: &VideoInfo, audio: Option<&AudioInfo>) -> Result<()> {
        let (Some(mut link), Some(socket), Some(plug)) =
            (self.link.take(), self.socket.take(), self.plug.take())
        else {
            return Err(Error::protocol("miracast: sink already started"));
        };
        let sound = self.offer.sound.filter(|_| audio.is_some());
        let url = match link.control.local_ip()? {
            IpAddr::V4(ip) => format!("rtsp://{ip}/wfd1.0/streamid=0"),
            IpAddr::V6(ip) => format!("rtsp://[{ip}]/wfd1.0/streamid=0"),
        };
        let (terms, level) = self.offer.choose(video, sound, &url)?;
        let config = config_at_level(&video.avcc, level)?;
        let state = audio.zip(sound).map(|(info, s)| SoundState::new(info, s));
        let state = state.transpose()?;

        let port = link.control.start(&terms)?.unwrap_or(self.offer.port);
        rtp::tune(&socket)?;
        socket
            .connect((link.peer, port))
            .map_err(|e| Error::io("miracast: connect UDP", e))?;
        let ticks = Clock::new();
        let sender = Sender::new(plug(socket), ticks, config, sound, self.lead)?;
        debug!(
            "miracast: {}: streaming {}x{} to port {port}",
            self.name, video.width, video.height
        );
        self.shared.lock().play(Instant::now());
        let clock = self.clock.clone();
        self.media = Some(Media {
            clock: clock.map_or_else(|| SinkClock::private(Tolerance::DEFAULT), SinkClock::shared),
            ticks,
            level,
            sound: state,
            control: Some(self.spawn("miracast-control", move |shared| converse(shared, link))?),
            sender: Some(self.spawn("miracast-media", move |shared| sender.run(shared))?),
        });
        Ok(())
    }

    fn push(&mut self, frame: &EncodedFrame) -> Result<SinkStatus> {
        match &self.shared.lock().end {
            Some(End::Finished) => return Ok(SinkStatus::Finished),
            Some(End::Failed(e)) => return Err(e.clone_lossy()),
            None => {}
        }
        match frame.track {
            TrackKind::Video => self.push_video(frame),
            TrackKind::Audio => self.push_audio(frame),
        }
    }

    fn keyframe_need(&self) -> KeyframeNeed {
        self.shared.lock().keyframe_need(Instant::now())
    }

    fn video_progress(&self) -> VideoProgress {
        self.shared.lock().progress(Instant::now())
    }

    fn stop(&mut self) -> Result<()> {
        self.shared.change(|st| st.stopping = true);
        // Not started: this tells the receiver that nothing will come.
        self.link = None;
        let until = Instant::now() + STOP_WAIT;
        if let Some(media) = &mut self.media {
            let threads = [media.sender.take(), media.control.take()];
            threads.into_iter().flatten().for_each(|t| {
                join_until(t, until);
            });
        }
        Ok(())
    }
}

impl Drop for MiracastSink {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(test)]
mod tests;
