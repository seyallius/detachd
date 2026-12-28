//! Renders canonical Markdown for Telegram: structured rich blocks, Telegram
//! HTML and plain text.
//!
//! The three renderers share one parsed tree and do no I/O, so they depend on
//! neither configuration nor credentials. They never truncate. `segment` cuts a
//! message into parts that fit every rendering, and refuses what cannot be cut.

mod document;
mod rich;
mod segment;

pub(super) use segment::{Forms, Plan, forms, plan};
#[cfg(test)]
mod tests;
mod text;

