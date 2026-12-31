//! Detachd: a local-first remote companion for terminal AI coding agents.
//!
//! The library holds all testable logic; `main.rs` only wires and dispatches.

pub mod adapters;
pub mod cli;
mod completion;
pub mod config;
pub mod daemon;
pub mod domain;
mod inbound;
pub mod ipc;
pub mod logging;
pub mod messaging;
pub mod notify;
mod outbox;
pub mod paths;
mod projects;
mod scheduler;
pub mod service;
mod sessions;
