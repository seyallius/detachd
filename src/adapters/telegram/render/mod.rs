//! Renders canonical Markdown for Telegram: structured rich blocks, Telegram
//! HTML and plain text.
//!
//! The renderers share one parsed tree and do no I/O, so they depend on neither
//! configuration nor credentials. They never truncate. `units` cuts the document
//! into canonical units, and `segment` packs consecutive units into messages
//! that each fit the budget of the format they are sent in.

mod document;
mod rich;
mod segment;
mod text;
mod units;

pub(super) use segment::{Form, Payload, Plan, plan};
#[cfg(test)]
mod tests;
