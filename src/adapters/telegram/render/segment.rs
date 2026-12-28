//! Plans a notification as canonical units, and packs them into messages.
//!
//! The units of a message are fixed by its content, so a position names the next
//! unit whatever format is used. For each format, `chunk` takes the longest run
//! of units from that position that renders within the format's budget. The run
//! is rebuilt and rendered with that format only, and every payload it returns
//! was rendered and measured, not estimated.

use std::{io, ops::Range};

use serde_json::Value;

use super::{
    document::{Block, Inline, parse},
    rich, text,
    units::{self, Unit, assemble},
};
use crate::messaging::Markdown;

/// Longest HTML or plain-text message, in bytes. Telegram counts characters, so
/// bytes are the stricter bound.
const TEXT_BYTES: usize = 4096;
/// Largest serialised `rich_message`, in bytes.
const RICH_BYTES: usize = 32_768;
/// Most JSON objects in a rich message. Conservative: Telegram's own structural
/// limit is not published, so the count is a stand-in for it.
const RICH_OBJECTS: usize = 500;
/// Names the splitting rules. Changing the rules changes this, and so the
/// fingerprint of every message split under the old rules.
const SEGMENTATION: &[u8] = b"detachd-segmentation-3";

/// The renderings a message can be sent in, from richest to plainest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    Rich,
    Html,
    Plain,
}

/// One message as Telegram receives it, in the form it is sent in.
#[derive(Debug)]
pub(crate) enum Payload {
    Rich(Value),
    Html(String),
    Plain(String),
}

/// The units one message carries, and the message itself.
#[derive(Debug)]
pub(crate) struct Chunk {
    pub(crate) units: Range<usize>,
    pub(crate) payload: Payload,
}

/// The canonical units of one notification, with a fingerprint of them.
#[derive(Debug)]
pub(crate) struct Plan {
    units: Vec<Unit>,
    fingerprint: u64,
}

impl Plan {
    pub(crate) fn unit_count(&self) -> usize {
        self.units.len()
    }

    /// Changes when the message, the splitting rules or the unit shapes change.
    /// A stored position from another fingerprint must not be resumed.
    pub(crate) fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// The longest run of units from `from` that fits one message in `form`, or
    /// `None` when `from` is past the end or the first unit does not fit `form`.
    pub(crate) fn chunk(&self, from: usize, form: Form) -> Option<Chunk> {
        let rest = self.units.get(from..)?;
        if rest.is_empty() {
            return None;
        }
        let budget = match form {
            Form::Rich => RICH_BYTES,
            Form::Html | Form::Plain => TEXT_BYTES,
        };
        // Units beyond one budget's worth of text are never rendered together,
        // which bounds each rendering. Every unit counts at least one byte.
        let mut bound = 0;
        let mut raw = 0;
        for unit in rest {
            raw += unit.raw_bytes();
            if raw > budget {
                break;
            }
            bound += 1;
        }
        let bound = bound.max(1);

        // Binary search for the longest run that fits. Fit is not strictly
        // monotonic, so only a run that was rendered and measured is returned.
        let (mut low, mut payload) = (1, within_budget(&assemble(&rest[..1]), form)?);
        let mut high = bound + 1;
        while high - low > 1 {
            let middle = low + (high - low) / 2;
            match within_budget(&assemble(&rest[..middle]), form) {
                Some(found) => {
                    low = middle;
                    payload = found;
                }
                None => high = middle,
            }
        }
        // A run that shows no text is replaced by a marker, so no message is sent
        // blank and the form is not refused for it.
        let payload = if payload.shows() {
            payload
        } else {
            placeholder(form)
        };
        Some(Chunk {
            units: from..from + low,
            payload,
        })
    }
}

/// Renders `blocks` in `form`, and returns the payload only if it is within
/// that form's budget.
pub(super) fn within_budget(blocks: &[Block], form: Form) -> Option<Payload> {
    let payload = match form {
        Form::Rich => Payload::Rich(rich::message(blocks)),
        Form::Html => Payload::Html(text::html(blocks)),
        Form::Plain => Payload::Plain(text::plain(blocks)),
    };
    payload.fits().then_some(payload)
}

/// The message sent in place of a run that shows no text in `form`, such as
/// blank code lines or a non-breaking space. The units are kept, so progress
/// is unchanged, and the marker says what was there.
fn placeholder(form: Form) -> Payload {
    let blocks = [Block::Paragraph(vec![Inline::Text("(empty)".to_owned())])];
    match form {
        Form::Rich => Payload::Rich(rich::message(&blocks)),
        Form::Html => Payload::Html(text::html(&blocks)),
        Form::Plain => Payload::Plain(text::plain(&blocks)),
    }
}

impl Payload {
    fn fits(&self) -> bool {
        match self {
            Self::Rich(value) => {
                serde_json::to_vec(value).is_ok_and(|bytes| bytes.len() <= RICH_BYTES)
                    && objects(value) <= RICH_OBJECTS
            }
            Self::Html(body) | Self::Plain(body) => body.len() <= TEXT_BYTES,
        }
    }

    /// Whether the message shows some text once markup is removed. A message that
    /// shows none is not offered, so an empty body is never sent.
    pub(super) fn shows(&self) -> bool {
        match self {
            Self::Rich(value) => rich_shows(value),
            Self::Html(body) => html_shows(body),
            Self::Plain(body) => !body.trim().is_empty(),
        }
    }
}

/// Every `<` in the HTML output starts a tag, because text is escaped, so the
/// text is what follows each tag's `>`, and the text before the first tag.
fn html_shows(body: &str) -> bool {
    body.split('<').enumerate().any(|(index, part)| {
        let text = if index == 0 {
            part
        } else {
            part.split_once('>').map_or("", |(_, rest)| rest)
        };
        !text.trim().is_empty()
    })
}

/// Text is what shows: string values, and a divider, which is a visible line.
/// The other `type` and `language` labels of blocks are not text.
fn rich_shows(value: &Value) -> bool {
    match value {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => items.iter().any(rich_shows),
        Value::Object(map) => {
            map.get("type").and_then(Value::as_str) == Some("divider")
                || map.iter().any(|(key, value)| {
                    !matches!(key.as_str(), "type" | "language") && rich_shows(value)
                })
        }
        _ => false,
    }
}

fn objects(value: &Value) -> usize {
    match value {
        Value::Object(map) => 1 + map.values().map(objects).sum::<usize>(),
        Value::Array(items) => items.iter().map(objects).sum(),
        _ => 0,
    }
}

/// Plans a message. Every input has a plan: content too large for one message
/// is cut into more messages, and nothing is refused for its size.
pub(crate) fn plan(markdown: &Markdown) -> Plan {
    let source = markdown.as_str();
    let units = units::flatten(parse(source), source);
    let fingerprint = fingerprint(&units);
    Plan { units, fingerprint }
}

fn fingerprint(units: &[Unit]) -> u64 {
    let mut hash = Fnv::default();
    hash.absorb(SEGMENTATION);
    hash.absorb(&(units.len() as u64).to_le_bytes());
    for unit in units {
        // Serialising into the hash cannot fail, and the JSON holds no raw NUL
        // byte, so a NUL after each unit separates them unambiguously. Streaming
        // avoids building a copy of the whole message.
        let _ = serde_json::to_writer(&mut hash, unit);
        hash.absorb(&[0]);
    }
    hash.finish()
}

/// FNV-1a, 64 bit. Written out because std's hasher is not stable across Rust
/// releases. It detects accidental drift; it is not a security measure.
struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Fnv {
    fn absorb(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

impl io::Write for Fnv {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.absorb(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
