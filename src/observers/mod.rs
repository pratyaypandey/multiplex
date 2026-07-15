//! Observers (spec Section 7): optional, off by default, read-only. They
//! subscribe to the same normalized state the core already produces and are
//! never in the critical path.

pub mod secretary;
pub mod writer;
