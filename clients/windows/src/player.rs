//! A file that the receiver plays by itself: how that goes, and where the user
//! wants it to go on.

use std::time::Duration;

use crabplay_core::{PlayState, Playback, Remote};

/// How far the buttons and the arrow keys go.
pub const SKIP: Duration = Duration::from_secs(10);

pub struct Player {
    /// What the receiver said last.
    now: Playback,
    /// Shown instead of its position while there is one.
    wish: Option<Wish>,
    /// Shown instead of its state.
    turn: Option<Turn>,
    /// A finger is on the slider.
    touched: bool,
}

/// Where the user wants the file to go on.
struct Wish {
    to: Duration,
    /// The receiver was told; until then the user drags the slider.
    sent: bool,
    /// Seconds since it changed.
    age: u32,
}

/// The receiver was told to play or to pause.
struct Turn {
    playing: bool,
    /// Seconds since then.
    age: u32,
}

impl Player {
    pub fn new(now: Playback) -> Player {
        Player {
            now,
            wish: None,
            turn: None,
            touched: false,
        }
    }

    /// What the receiver says. It takes a moment to get where it was sent, and
    /// must not pull the slider back until then.
    pub fn update(&mut self, now: Playback) {
        const NEAR: Duration = Duration::from_secs(2);
        if now.state == PlayState::Taken {
            // The rest is about something else.
            self.now.state = now.state;
            return;
        }
        self.now = now;
        self.wish
            .take_if(|w| w.sent && now.position.abs_diff(w.to) <= NEAR);
        self.turn.take_if(|t| match now.state {
            PlayState::Playing => t.playing,
            PlayState::Paused => !t.playing,
            _ => false,
        });
    }

    /// A second passed. `mouse_down`: the slider may be in its hold.
    pub fn tick(&mut self, mouse_down: bool, remote: &Remote) {
        /// Until the slider counts as released that something else than a
        /// pointer moved, like a screen reader.
        const REST: u32 = 3;
        /// For a receiver that does not do what it was told.
        const PATIENCE: u32 = 10;
        if let Some(turn) = &mut self.turn {
            turn.age += 1;
        }
        self.turn.take_if(|t| t.age >= PATIENCE);
        let held = mouse_down || self.touched;
        let Some(wish) = &mut self.wish else { return };
        wish.age += 1;
        match wish.sent {
            true if wish.age >= PATIENCE => self.wish = None,
            false if held => wish.age = 0,
            false if wish.age >= REST => self.release(remote),
            _ => {}
        }
    }

    /// Whether it is paused, or will be in a moment.
    pub fn paused(&self) -> bool {
        let is = self.now.state == PlayState::Paused;
        self.turn.as_ref().map_or(is, |t| !t.playing)
    }

    /// Whether the receiver loads the file, or a later part of it.
    pub fn loading(&self) -> bool {
        self.now.state == PlayState::Buffering
    }

    pub fn position(&self) -> Duration {
        let position = self.wish.as_ref().map_or(self.now.position, |w| w.to);
        position.min(self.length().unwrap_or(Duration::MAX))
    }

    /// Where another session can go on, if one can.
    pub fn place(&self) -> Option<Duration> {
        let there = self.seekable() && self.now.state != PlayState::Ended;
        there.then(|| self.position())
    }

    pub fn length(&self) -> Option<Duration> {
        self.now.duration.filter(|d| !d.is_zero())
    }

    pub fn seekable(&self) -> bool {
        self.now.seekable && self.length().is_some()
    }

    pub fn play_or_pause(&mut self, remote: &Remote) {
        let playing = self.paused();
        remote.set_playing(playing);
        self.turn = Some(Turn { playing, age: 0 });
    }

    /// The slider was moved, and may still be: only [`release`](Self::release)
    /// tells the receiver.
    pub fn drag(&mut self, to: Duration) {
        self.wish = Some(Wish {
            to,
            sent: false,
            age: 0,
        });
    }

    /// A finger was laid on the slider, or left it: then the slider is
    /// released.
    pub fn touch(&mut self, on: bool, remote: &Remote) {
        if self.touched && !on {
            self.release(remote);
        }
        self.touched = on;
    }

    pub fn touched(&self) -> bool {
        self.touched
    }

    /// The slider was released, or the key that moved it.
    pub fn release(&mut self, remote: &Remote) {
        self.touched = false;
        if let Some(wish) = self.wish.as_mut().filter(|w| !w.sent) {
            remote.seek(wish.to);
            (wish.sent, wish.age) = (true, 0);
        }
    }

    /// Drags it some way from where it is, or was sent.
    pub fn skip(&mut self, forward: bool) {
        let Some(end) = self.length().filter(|_| self.seekable()) else {
            return;
        };
        let from = self.position();
        self.drag(match forward {
            true => (from + SKIP).min(end),
            false => from.saturating_sub(SKIP),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// A film of 100 seconds.
    fn at(position: u64) -> Playback {
        let mut now = Playback::default();
        now.state = PlayState::Playing;
        now.position = secs(position);
        now.duration = Some(secs(100));
        now.seekable = true;
        now
    }

    #[test]
    fn a_dragged_slider_stays_with_the_pointer() {
        let remote = Remote::new();
        let mut p = Player::new(at(10));
        p.drag(secs(50));
        p.update(at(11));
        assert_eq!(p.position(), secs(50));
        p.release(&remote);
        // What it says before it is there.
        p.update(at(12));
        assert_eq!(p.position(), secs(50));
        p.update(at(51));
        p.update(at(52));
        assert_eq!(p.position(), secs(52));
        // Nothing is left to send.
        p.release(&remote);
        assert!(p.wish.is_none());
    }

    fn sent(p: &Player) -> bool {
        p.wish.as_ref().unwrap().sent
    }

    #[test]
    fn a_slider_that_rests_was_released_unless_it_is_held() {
        let remote = Remote::new();
        let mut p = Player::new(at(10));
        for touched in [false, true] {
            p.touch(touched, &remote);
            p.drag(secs(50));
            (0..5).for_each(|_| p.tick(!touched, &remote));
            p.update(at(16));
            assert!(!sent(&p));
            assert_eq!(p.position(), secs(50));
        }
        p.touch(false, &remote);
        assert!(sent(&p));
        // The mouse leaves it while it drags.
        p.drag(secs(60));
        p.touch(false, &remote);
        p.tick(false, &remote);
        p.tick(false, &remote);
        assert!(!sent(&p));
        p.tick(false, &remote);
        assert!(sent(&p));
        // The receiver does not go there.
        (0..10).for_each(|_| p.tick(false, &remote));
        assert_eq!(p.position(), secs(16));
    }

    #[test]
    fn skipping_adds_up_and_ends_with_the_film() {
        let remote = Remote::new();
        let mut p = Player::new(at(15));
        // A key that is held down moves it on without telling the receiver.
        p.skip(true);
        p.release(&remote);
        p.update(at(16));
        p.skip(true);
        assert_eq!(p.position(), secs(35));
        assert!(!sent(&p));
        (0..7).for_each(|_| p.skip(true));
        assert_eq!(p.position(), secs(100));
        p.skip(false);
        assert_eq!(p.position(), secs(90));
        p.release(&remote);
        assert!(sent(&p));
        let mut p = Player::new(at(3));
        p.skip(false);
        assert_eq!(p.position(), secs(0));
    }

    #[test]
    fn pause_shows_before_the_receiver_does_it() {
        let remote = Remote::new();
        let mut p = Player::new(at(10));
        p.play_or_pause(&remote);
        assert!(p.paused());
        p.update(at(11));
        assert!(p.paused());
        // Pressed twice, it plays on.
        p.play_or_pause(&remote);
        assert!(!p.paused());
        p.play_or_pause(&remote);
        let mut paused = at(11);
        paused.state = PlayState::Paused;
        p.update(paused);
        // Somebody let it play on at the TV.
        p.update(at(12));
        assert!(!p.paused());
        // The receiver does not do it.
        p.play_or_pause(&remote);
        (0..10).for_each(|_| p.tick(false, &remote));
        assert!(!p.paused());
    }

    #[test]
    fn only_what_has_an_end_can_be_moved() {
        for (duration, seekable) in [(None, true), (Some(secs(0)), true), (Some(secs(9)), false)] {
            let mut now = at(5);
            (now.duration, now.seekable) = (duration, seekable);
            let mut p = Player::new(now);
            assert!(!p.seekable());
            p.skip(true);
            assert_eq!(p.position(), secs(5));
        }
    }
}
