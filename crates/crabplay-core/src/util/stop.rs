//! A stop request shared by the threads of one session.
//!
//! Every blocking wait in a session polls its [`Stop`]: the inputs, the
//! fanout, the sinks. A program running several sessions gives each its
//! own token. Cloning shares the token.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::error::{Error, Result};

/// A cloneable stop request: [`request`](Stop::request) once, every clone
/// sees [`requested`](Stop::requested).
#[derive(Clone, Default)]
pub struct Stop(Arc<Request>);

#[derive(Default)]
struct Request {
    made: AtomicBool,
    /// What this is a part of.
    whole: Option<Stop>,
}

impl Stop {
    pub fn new() -> Stop {
        Stop::default()
    }

    /// For a part of what this stops: it can end on its own, too.
    pub fn part(&self) -> Stop {
        Stop(Arc::new(Request {
            made: AtomicBool::default(),
            whole: Some(self.clone()),
        }))
    }

    /// Requests the stop.
    pub fn request(&self) {
        self.0.made.store(true, Ordering::SeqCst);
    }

    /// Whether a stop was requested.
    pub fn requested(&self) -> bool {
        self.0.made.load(Ordering::SeqCst) || self.0.whole.as_ref().is_some_and(Stop::requested)
    }

    /// An error once a stop was requested.
    pub fn check(&self) -> Result<()> {
        match self.requested() {
            true => Err(Error::closed("stopped").with_code("stopped")),
            false => Ok(()),
        }
    }
}

impl std::fmt::Debug for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Stop").field(&self.requested()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_the_request() {
        let a = Stop::new();
        let b = a.clone();
        assert!(!b.requested());
        a.request();
        assert!(b.requested());
    }

    #[test]
    fn a_part_ends_alone_or_with_the_whole() {
        let whole = Stop::new();
        let (one, other) = (whole.part(), whole.part());
        one.request();
        assert!(one.requested());
        assert!(!whole.requested() && !other.requested());
        whole.request();
        assert!(other.requested());
    }
}
