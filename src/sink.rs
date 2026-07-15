//! The single normalized write path.
//!
//! Every normalized event flows through here: appended to SQLite first (durable,
//! totally ordered) then broadcast on the bus (live, lossy). Keeping this one
//! path means the "append + broadcast" invariant (spec Section 3.2) lives in
//! exactly one place.

use anyhow::Result;

use crate::bus::Bus;
use crate::contracts::MultiplexEvent;
use crate::db::Db;

/// A cloneable handle bundling durable storage and the live bus.
#[derive(Clone)]
pub struct EventSink {
    db: Db,
    bus: Bus,
}

impl EventSink {
    pub fn new(db: Db, bus: Bus) -> Self {
        Self { db, bus }
    }

    /// Append durably, then broadcast. If the durable append fails we do *not*
    /// broadcast — observers must never see an event that isn't in the log.
    pub async fn emit(&self, event: MultiplexEvent) -> Result<()> {
        self.db.append_event(event.clone()).await?;
        self.bus.publish(event);
        Ok(())
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    #[allow(dead_code)] // WebSocket bus bridge — Phase 5
    pub fn bus(&self) -> &Bus {
        &self.bus
    }
}
