//! What one session runs with, instead of process-wide state: its stop
//! request, where its events go and where pairings are kept. A program
//! running several sessions gives each its own.

use crate::events::Events;
use crate::net::direct::Direct;
use crate::storage::Storage;
use crate::util::stop::Stop;

/// The per-session context, passed down from the API.
#[derive(Clone, Debug)]
pub struct Ctx {
    /// Requested by the program; every blocking wait of the session polls
    /// it.
    pub stop: Stop,
    /// Where the session's events go (nowhere by default).
    pub events: Events,
    /// Pairings.
    pub storage: Storage,
    /// How to reach receivers that are not on the network, if the program can.
    pub direct: Option<Direct>,
}

impl Ctx {
    /// No events, no stop yet.
    pub fn new(storage: Storage) -> Ctx {
        Ctx {
            stop: Stop::new(),
            events: Events::none(),
            storage,
            direct: None,
        }
    }
}
