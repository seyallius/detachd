//! Renders canonical Markdown for Telegram: structured rich blocks, Telegram
//! HTML and plain text.
//!
//! The three renderers share one parsed tree and do no I/O, so they depend on
//! neither configuration nor credentials. They never truncate. `segment` cuts a
//! message into parts that fit every rendering, and refuses what cannot be cut.

mod document;
mod rich;
mod segment;
#[cfg(test)]
mod tests;
mod text;

use crate::messaging::Markdown;

/// Telegram-compatible HTML. Text is escaped, and raw HTML in the Markdown is shown
/// as text rather than passed through as markup.
pub(super) fn html(markdown: &Markdown) -> String {
    text::html(&document::parse(markdown.as_str()))
}

/// Readable plain text. It keeps headings, list structure, code and table cells,
/// and it is the final fallback when a formatted form is rejected.
pub(super) fn plain(markdown: &Markdown) -> String {
    text::plain(&document::parse(markdown.as_str()))
}

/// The `rich_message` value for sendRichMessage: `{"blocks": [...]}`, with
/// structured blocks only.
pub(super) fn rich_message(markdown: &Markdown) -> serde_json::Value {
    rich::message(&document::parse(markdown.as_str()))
}
