//! Claude Code adapter: everything Detachd knows about Claude Code's hooks,
//! settings and executable. The contracts it relies on, and how each was
//! verified, are in `docs/claude-code.md`.

pub mod activity;
pub mod discovery;
pub mod hook;
pub mod run;
pub mod runner;
pub mod settings;
