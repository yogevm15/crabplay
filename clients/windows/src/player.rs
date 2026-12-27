//! A file that the receiver plays by itself: how that goes, and where the user
//! wants it to go on.

use std::time::Duration;

use crabplay_core::{PlayState, Playback, Remote};

/// How far the buttons and the arrow keys go, as in Windows' own player.
pub const BACK: Duration = Duration::from_secs(10);
pub const FORWARD: Duration = Duration::from_secs(30);

pub struct Player {
    /// What the receiver said last.
    now: Playback,
    /// Shown instead of its position while there is one.
    wish: Option<Wish>,
}

/// Where the user wants the file to go on.
struct Wish {
    to: Duration,
    /// The receiver was told; until then the user drags the slider.
    sent: bool,
    /// Seconds since it changed.
    age: u32,
}

impl Player {
    pub fn new(now: Playback) -> Player {
        Player { now, wish: None }
    }

    /// What the receiver says. It takes a moment to get where it was sent, and
    /// must not pull the slider back until then.
    pub fn update(&mut self, now: Playback) {
        const NEAR: Duration = Duration::from_secs(2);
        self.now = now;
        self.wish
            .take_if(|w| w.sent && now.position.abs_diff(w.to) <= NEAR);
    }

    /// A second passed.
    pub fn tick(&mut self, remote: &Remote) {
        /// Until the slider counts as released that something else than a
        /// pointer moved, like a screen reader.
        const REST: u32 = 3;
        /// For a receiver that does not go there.
        const PATIENCE: u32 = 10;
        let Some(wish) = &mut self.wish else { return };
        wish.age += 1;
        if !wish.sent && wish.age >= REST {
            self.release(remote);
        } else if wish.sent && wish.age >= PATIENCE {
            self.wish = None;
        }
    }

    pub fn paused(&self) -> bool {
        self.now.state == PlayState::Paused
    }

    /// Whether the receiver loads the file, or a later part of it.
    pub fn loading(&self) -> bool {
        self.now.state == PlayState::Buffering
    }

    pub fn position(&self) -> Duration {
        let position = self.wish.as_ref().map_or(self.now.position, |w| w.to);
        position.min(self.length().unwrap_or(Duration::MAX))
    }

    pub fn length(&self) -> Option<Duration> {
        self.now.duration.filter(|d| !d.is_zero())
    }

    pub fn seekable(&self) -> bool {
        self.now.seekable && self.length().is_some()
    }

    pub fn play_or_pause(&self, remote: &Remote) {
        remote.set_playing(self.paused());
    }

    /// The slider was moved, and may still be.
    pub fn drag(&mut self, to: Duration) {
        self.wish = Some(Wish {
            to,
            sent: false,
            age: 0,
        });
    }

    /// The slider was released.
    pub fn release(&mut self, remote: &Remote) {
        if let Some(wish) = self.wish.as_mut().filter(|w| !w.sent) {
            remote.seek(wish.to);
            (wish.sent, wish.age) = (true, 0);
        }
    }

    /// Goes some way from where it is, or was sent.
    pub fn skip(&mut self, forward: bool, remote: &Remote) {
        let Some(end) = self.length().filter(|_| self.seekable()) else {
            return;
        };
        let from = self.position();
        self.drag(match forward {
            true => (from + FORWARD).min(end),
            false => from.saturating_sub(BACK),
        });
        self.release(remote);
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

    #[test]
    fn a_slider_that_rests_was_released() {
        let remote = Remote::new();
        let mut p = Player::new(at(10));
        p.drag(secs(50));
        p.tick(&remote);
        p.tick(&remote);
        assert!(!p.wish.as_ref().unwrap().sent);
        p.tick(&remote);
        assert!(p.wish.as_ref().unwrap().sent);
        // The receiver does not go there.
        (0..10).for_each(|_| p.tick(&remote));
        assert_eq!(p.position(), secs(10));
    }

    #[test]
    fn skipping_adds_up_and_ends_with_the_film() {
        let remote = Remote::new();
        let mut p = Player::new(at(15));
        p.skip(true, &remote);
        p.update(at(16));
        p.skip(true, &remote);
        assert_eq!(p.position(), secs(75));
        p.skip(true, &remote);
        assert_eq!(p.position(), secs(100));
        p.skip(false, &remote);
        assert_eq!(p.position(), secs(90));
        let mut p = Player::new(at(3));
        p.skip(false, &remote);
        assert_eq!(p.position(), secs(0));
    }

    #[test]
    fn only_what_has_an_end_can_be_moved() {
        let remote = Remote::new();
        for (duration, seekable) in [(None, true), (Some(secs(0)), true), (Some(secs(9)), false)] {
            let mut now = at(5);
            (now.duration, now.seekable) = (duration, seekable);
            let mut p = Player::new(now);
            assert!(!p.seekable());
            p.skip(true, &remote);
            assert_eq!(p.position(), secs(5));
        }
    }
}
