//! The in-process normalized event bus (spec Section 3.2).
//!
//! Every normalized event is broadcast here; observers (and the WebSocket
//! bridge) subscribe. A lossy `broadcast` channel is the right shape: a slow
//! observer drops old frames rather than stalling producers. Durability is the
//! SQLite append (see [`crate::sink`]), not the bus.

use tokio::sync::broadcast;

use crate::contracts::MultiplexEvent;

const CAPACITY: usize = 1024;

/// A cloneable handle to the broadcast bus.
#[derive(Clone)]
pub struct Bus {
    tx: broadcast::Sender<MultiplexEvent>,
}

impl Bus {
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(CAPACITY);
        Self { tx }
    }

    /// Broadcast an event to all current subscribers. Returns silently if there
    /// are none — producers must never block on observers.
    pub fn publish(&self, event: MultiplexEvent) {
        let _ = self.tx.send(event);
    }

    #[allow(dead_code)] // WebSocket bus bridge — Phase 5
    pub fn subscribe(&self) -> broadcast::Receiver<MultiplexEvent> {
        self.tx.subscribe()
    }
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}
