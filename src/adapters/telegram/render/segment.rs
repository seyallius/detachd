//! Splits a message into parts, each of which fits every rendering.
//!
//! The split is independent of the format. A part fits HTML, plain text and
//! rich blocks at once, so a delivery that falls back to a plainer format
//! keeps the same part numbers. A block that fits alone is never split, so a
//! paragraph that fits one message stays one paragraph. A block that does not
//! fit is split into maximal pieces, and each piece becomes its own part; the
//! pieces are never combined, so no visible structure is invented.

use serde_json::Value;

use super::{
    document::{Block, Inline, Table, parse},
    rich, text,
};
use crate::messaging::{DeliveryError, Markdown};

/// Longest HTML or plain-text part, in bytes. Telegram counts characters, so
/// bytes are the stricter bound.
const TEXT_BYTES: usize = 4096;
/// Largest serialised `rich_message` part, in bytes.
const RICH_BYTES: usize = 32_768;
/// Most JSON objects in a rich part. Conservative: Telegram's own structural
/// limit is not published, so the count is a stand-in for it.
const RICH_OBJECTS: usize = 500;
/// Most parts one message may become. shortcut: a fixed part cap, upgrade to a
/// durable queue that can send large messages across many notifications.
const MAX_PARTS: usize = 64;
/// Largest Markdown accepted for splitting, in bytes. Bounds the work spent on
/// one message. shortcut: a fixed input cap, same upgrade path as MAX_PARTS.
const MAX_SOURCE: usize = 1 << 20;
/// Longest code language kept on a code block. A longer name is shown as text
/// before the block, because it would otherwise take budget from the code.
const MAX_LANGUAGE: usize = 32;
/// Names the splitting rules. Changing the rules changes this, and so the
/// fingerprint of every message split under the old rules.
const SEGMENTATION: &[u8] = b"detachd-segmentation-1";

/// The parts of one message, in order, with a fingerprint of how they were cut.
#[derive(Debug)]
pub(crate) struct Plan {
    parts: Vec<Vec<Block>>,
    fingerprint: u64,
}

impl Plan {
    pub(crate) fn part_count(&self) -> usize {
        self.parts.len()
    }

    /// The renderings of one part. Block stays inside `render`.
    pub(crate) fn forms_at(&self, index: usize) -> Option<Forms> {
        self.parts.get(index).map(|part| forms(part))
    }

    #[cfg(test)]
    pub(super) fn part(&self, index: usize) -> Option<&[Block]> {
        self.parts.get(index).map(Vec::as_slice)
    }

    /// Changes when the message, the splitting rules or the renderers change.
    /// A stored cursor from another fingerprint must not be resumed.
    pub(crate) fn fingerprint(&self) -> u64 {
        self.fingerprint
    }
}

/// One part in every rendering. Each is what Telegram receives for that format.
pub(crate) struct Forms {
    pub(crate) html: String,
    pub(crate) plain: String,
    pub(crate) rich: Value,
}

pub(super) fn forms(part: &[Block]) -> Forms {
    Forms {
        html: text::html(part),
        plain: text::plain(part),
        rich: rich::message(part),
    }
}

/// Splits a message. A message that cannot be split within the budgets is
/// refused with a reason, never cut.
pub(crate) fn plan(markdown: &Markdown) -> Result<Plan, DeliveryError> {
    let source = markdown.as_str();
    if source.len() > MAX_SOURCE {
        return Err(too_large());
    }
    let mut blocks = parse(source);
    if blocks.is_empty() {
        // Non-empty text the parser finds nothing in is sent as it was written.
        blocks.push(Block::Paragraph(vec![Inline::Text(source.to_owned())]));
    }
    let parts = pack_blocks(lift_long_languages(blocks)).map_err(|Oversize| too_large())?;
    if parts.len() > MAX_PARTS {
        return Err(too_large());
    }
    let fingerprint = fingerprint(source, &parts);
    Ok(Plan { parts, fingerprint })
}

fn too_large() -> DeliveryError {
    DeliveryError::Rejected {
        reason: format!(
            "the message is too large to send in at most {MAX_PARTS} parts; shorten it"
        ),
    }
}

/// A block that cannot be placed in any part, even alone. Never reported as
/// text: the caller turns it into a refusal.
#[derive(Debug)]
struct Oversize;

fn lift_long_languages(blocks: Vec<Block>) -> Vec<Block> {
    blocks
        .into_iter()
        .flat_map(|block| match block {
            Block::Code {
                language: Some(language),
                text,
            } if language.len() > MAX_LANGUAGE => vec![
                Block::Paragraph(vec![Inline::Text(format!("Code language: {language}"))]),
                Block::Code {
                    language: None,
                    text,
                },
            ],
            Block::Quote(children) => vec![Block::Quote(lift_long_languages(children))],
            Block::List { start, items } => vec![Block::List {
                start,
                items: items.into_iter().map(lift_long_languages).collect(),
            }],
            other => vec![other],
        })
        .collect()
}

type Wrap<'a> = &'a dyn Fn(Block) -> Block;

fn fits(blocks: &[Block]) -> bool {
    let forms = forms(blocks);
    forms.html.len() <= TEXT_BYTES && forms.plain.len() <= TEXT_BYTES && within_rich(&forms.rich)
}

fn fits_in(wrap: Wrap<'_>, block: &Block) -> bool {
    fits(&[wrap(block.clone())])
}

fn within_rich(value: &Value) -> bool {
    let bytes = serde_json::to_vec(value).map_or(usize::MAX, |encoded| encoded.len());
    bytes <= RICH_BYTES && objects(value) <= RICH_OBJECTS
}

fn objects(value: &Value) -> usize {
    match value {
        Value::Object(map) => 1 + map.values().map(objects).sum::<usize>(),
        Value::Array(items) => items.iter().map(objects).sum(),
        _ => 0,
    }
}

/// Packs top-level blocks into parts. A block that fits with the current part
/// joins it. A block that does not fit starts a new part; if it does not fit
/// alone it is split, and its pieces are never packed together.
fn pack_blocks(blocks: Vec<Block>) -> Result<Vec<Vec<Block>>, Oversize> {
    let identity = |block: Block| block;
    let mut parts: Vec<Vec<Block>> = Vec::new();
    let mut current: Vec<Block> = Vec::new();
    for block in blocks {
        let mut candidate = current.clone();
        candidate.push(block.clone());
        if fits(&candidate) {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            parts.push(std::mem::take(&mut current));
        }
        if fits(std::slice::from_ref(&block)) {
            current.push(block);
            continue;
        }
        let mut pieces = split(&block, &identity)?;
        // The last piece may still share a part with the next block, which
        // is a different block, so it is kept open.
        current.extend(pieces.pop());
        parts.extend(pieces.into_iter().map(|piece| vec![piece]));
    }
    if !current.is_empty() {
        parts.push(current);
    }
    Ok(parts)
}

/// Splits one block that does not fit alone, inside `wrap`'s context. Every
/// returned piece fits `wrap(piece)`. A block that cannot be split without
/// changing its structure is `Oversize`.
fn split(block: &Block, wrap: Wrap<'_>) -> Result<Vec<Block>, Oversize> {
    match block {
        Block::Paragraph(inlines) => pack(
            tokenize(inlines),
            |tokens| Block::Paragraph(tokens.to_vec()),
            wrap,
        ),
        Block::Code { language, text } => pack(
            text.split_inclusive('\n').map(str::to_owned).collect(),
            |lines| Block::Code {
                language: language.clone(),
                text: lines.concat(),
            },
            wrap,
        ),
        Block::Quote(children) => split_quote(children, wrap),
        Block::List { start, items } => pack(
            items.iter().cloned().enumerate().collect(),
            |indexed| Block::List {
                // A continuation part keeps the number of its first item.
                start: start.map(|number| {
                    number + indexed.first().map_or(0, |(index, _)| *index as u64)
                }),
                items: indexed.iter().map(|(_, item)| item.clone()).collect(),
            },
            wrap,
        ),
        Block::Table(table) => {
            let Table { head, body } = table;
            pack(
                body.clone(),
                |rows| {
                    Block::Table(Table {
                        head: head.clone(),
                        body: rows.to_vec(),
                    })
                },
                wrap,
            )
        }
        // A heading is one line of text and a rule is one line: neither can be
        // cut without changing what they are.
        Block::Heading { .. } | Block::Rule => Err(Oversize),
    }
}

/// Packs items into maximal pieces built by `make`. Each piece fits `wrap`.
/// An item that does not fit alone is `Oversize`.
fn pack<T: Clone>(
    items: Vec<T>,
    make: impl Fn(&[T]) -> Block,
    wrap: Wrap<'_>,
) -> Result<Vec<Block>, Oversize> {
    if items.is_empty() {
        // Nothing to place means the block was never split; refuse rather than drop it.
        return Err(Oversize);
    }
    let mut pieces = Vec::new();
    let mut current: Vec<T> = Vec::new();
    for item in items {
        let mut candidate = current.clone();
        candidate.push(item.clone());
        if fits_in(wrap, &make(candidate.as_slice())) {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            pieces.push(make(current.as_slice()));
            current.clear();
        }
        let alone = vec![item];
        if !fits_in(wrap, &make(alone.as_slice())) {
            return Err(Oversize);
        }
        current = alone;
    }
    if !current.is_empty() {
        pieces.push(make(current.as_slice()));
    }
    Ok(pieces)
}

/// A quote keeps its children together while they fit. A child that does not
/// fit inside a quote is split, and each piece is quoted on its own.
fn split_quote(children: &[Block], wrap: Wrap<'_>) -> Result<Vec<Block>, Oversize> {
    let mut pieces = Vec::new();
    let mut current: Vec<Block> = Vec::new();
    for child in children {
        let mut candidate = current.clone();
        candidate.push(child.clone());
        if fits_in(wrap, &Block::Quote(candidate.clone())) {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            pieces.push(Block::Quote(std::mem::take(&mut current)));
        }
        if fits_in(wrap, &Block::Quote(vec![child.clone()])) {
            current.push(child.clone());
            continue;
        }
        let inner = |block: Block| wrap(Block::Quote(vec![block]));
        for piece in split(child, &inner)? {
            pieces.push(Block::Quote(vec![piece]));
        }
    }
    if !current.is_empty() {
        pieces.push(Block::Quote(current));
    }
    if pieces.is_empty() {
        return Err(Oversize);
    }
    Ok(pieces)
}

/// Splits inlines into tokens that each keep their formatting. Text is cut
/// after whitespace, so the pieces join back to the same words.
fn tokenize(inlines: &[Inline]) -> Vec<Inline> {
    let mut tokens = Vec::new();
    for inline in inlines {
        match inline {
            Inline::Text(text) => {
                tokens.extend(
                    text.split_inclusive(char::is_whitespace)
                        .map(|piece| Inline::Text(piece.to_owned())),
                );
            }
            other => tokens.push(other.clone()),
        }
    }
    tokens
}

fn fingerprint(source: &str, parts: &[Vec<Block>]) -> u64 {
    let mut hash = Fnv::default();
    hash.frame(SEGMENTATION);
    hash.frame(source.as_bytes());
    hash.frame(&(parts.len() as u64).to_le_bytes());
    for part in parts {
        let forms = forms(part);
        hash.frame(forms.html.as_bytes());
        hash.frame(forms.plain.as_bytes());
        hash.frame(&serde_json::to_vec(&forms.rich).unwrap_or_default());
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
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    /// Length-prefixes each field, so no two different splits share a byte string.
    fn frame(&mut self, bytes: &[u8]) {
        self.write(&(bytes.len() as u64).to_le_bytes());
        self.write(bytes);
    }

    fn finish(self) -> u64 {
        self.0
    }
}
