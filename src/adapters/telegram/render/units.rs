//! Canonical units: the pieces a message is cut into, independent of format.
//!
//! A unit is one leaf of the document (a run of text, a line of code, a table
//! row, a rule) with the frames that contain it. Units are the unit of progress,
//! so their boundaries never depend on which format a message is sent in. Packing
//! consecutive units into one message, and rebuilding them with `assemble`, is
//! the job of `segment`.
//!
//! Every unit fits every format by itself, checked when it is made. A piece that
//! is too large is cut again, so no notification is refused for one long word,
//! line, cell or list item.

use std::{slice, sync::Arc};

use serde::{Serialize, Serializer};

use super::{
    document::{Block, Cell, Inline, Table},
    segment::{self, Form},
    text,
};

/// Longest run of text in one unit, in bytes. Typical text is far shorter; this
/// bounds what one unit can contribute to a message.
/// shortcut: a fixed size, shrink it if messages with many small units fill up slowly.
const UNIT_BYTES: usize = 512;
/// Smallest cut. A piece this small holds one character, so cutting further
/// cannot make it fit and the attempt stops.
const SMALLEST_CUT: usize = 4;
/// Deepest nesting of quotes and lists kept as structure. Deeper containers are
/// shown flat, so the wrapping of one unit stays within a message budget.
/// shortcut: a fixed depth, the same limit applies to inline formatting.
const MAX_DEPTH: usize = 16;
/// Longest table head kept with every row. The head repeats in every message, so
/// a wider one is shown as paragraphs instead.
/// shortcut: a fixed size, raise it if wide tables are shown as paragraphs too often.
const HEAD_BYTES: usize = 1024;
/// Longest code language kept on a code block. A longer name is shown as text
/// before the block, because it would otherwise take budget from the code.
const MAX_LANGUAGE: usize = 32;

type Origin = usize;

/// One leaf of the document with the frames that contain it, outermost first.
/// Fragments of one block share an origin, so they rejoin when packed together.
#[derive(Clone, Debug, Serialize)]
pub(super) struct Unit {
    path: Vec<Frame>,
    leaf: Leaf,
}

/// A container a unit sits in. A list item is one frame: every item of one list
/// shares the list's origin, and has its own index.
#[derive(Clone, Debug, Serialize)]
enum Frame {
    Quote {
        origin: Origin,
    },
    List {
        origin: Origin,
        start: Option<u64>,
        index: usize,
    },
    Table {
        origin: Origin,
        // Shared between the rows of one table, so each row costs a count, not a copy.
        #[serde(serialize_with = "serialize_head")]
        head: Arc<Vec<Cell>>,
    },
}

fn serialize_head<S: Serializer>(head: &Arc<Vec<Cell>>, serializer: S) -> Result<S::Ok, S::Error> {
    Serialize::serialize(head.as_slice(), serializer)
}

impl Frame {
    fn origin(&self) -> Origin {
        match self {
            Self::Quote { origin } | Self::List { origin, .. } | Self::Table { origin, .. } => {
                *origin
            }
        }
    }
}

#[derive(Clone, Debug, Serialize)]
enum Leaf {
    Text {
        origin: Origin,
        heading: Option<u8>,
        inlines: Vec<Inline>,
    },
    Code {
        origin: Origin,
        language: Option<String>,
        text: String,
    },
    Row {
        cells: Vec<Cell>,
    },
    Rule,
    /// A container with no content of its own. It keeps its place, so an empty
    /// list item keeps its number and a table with no rows keeps its head.
    Nothing,
}

impl Unit {
    /// The text this unit carries, before any markup. Used to bound a search for
    /// how many units fit, so it never has to render more than one budget's worth.
    pub(super) fn raw_bytes(&self) -> usize {
        let bytes: usize = match &self.leaf {
            Leaf::Text { inlines, .. } => inlines_weight(inlines),
            Leaf::Code { text, .. } => text.len(),
            Leaf::Row { cells } => cells.iter().map(|cell| inlines_weight(cell)).sum(),
            Leaf::Rule | Leaf::Nothing => 0,
        };
        bytes.max(1)
    }
}

/// Splits a document into its units, in order. Content with no units at all is
/// shown as its raw text, so a notification always has something to send.
pub(super) fn flatten(blocks: Vec<Block>, source: &str) -> Vec<Unit> {
    let mut flat = Flattener {
        origins: 0,
        units: Vec::new(),
    };
    flat.blocks(blocks, &mut Vec::new());
    if flat.units.is_empty() {
        let raw = Block::Paragraph(vec![Inline::Text(source.to_owned())]);
        flat.block(raw, &mut Vec::new());
    }
    flat.units
}

struct Flattener {
    /// The next origin to hand out. Every block and container gets its own.
    origins: Origin,
    units: Vec<Unit>,
}

impl Flattener {
    fn origin(&mut self) -> Origin {
        let origin = self.origins;
        self.origins += 1;
        origin
    }

    fn push(&mut self, path: &[Frame], leaf: Leaf) {
        self.units.push(Unit {
            path: path.to_vec(),
            leaf,
        });
    }

    fn blocks(&mut self, blocks: Vec<Block>, path: &mut Vec<Frame>) {
        for block in blocks {
            self.block(block, path);
        }
    }

    fn block(&mut self, block: Block, path: &mut Vec<Frame>) {
        match block {
            Block::Paragraph(inlines) => {
                let origin = self.origin();
                self.text(origin, None, inlines, path, UNIT_BYTES);
            }
            Block::Heading { level, mut text } => {
                let origin = self.origin();
                // A heading with no text shows its marker, so it is never blank.
                if text::plain_inlines(&text).trim().is_empty() {
                    text.insert(0, Inline::Text("#".repeat(usize::from(level))));
                }
                self.text(origin, Some(level), text, path, UNIT_BYTES);
            }
            Block::Code { language, text } => self.code(language, &text, path),
            Block::Quote(children) => {
                // Past the depth limit the quote is shown flat: its markers are
                // dropped, and its content kept.
                let nested = path.len() < MAX_DEPTH;
                if nested {
                    let origin = self.origin();
                    path.push(Frame::Quote { origin });
                }
                if children.is_empty() {
                    // The marker is shown, so a message holding only this quote is never blank.
                    let origin = self.origin();
                    self.push(
                        path,
                        Leaf::Text {
                            origin,
                            heading: None,
                            inlines: vec![Inline::Text(">".to_owned())],
                        },
                    );
                } else {
                    self.blocks(children, path);
                }
                if nested {
                    path.pop();
                }
            }
            Block::List { start, items } => self.list(start, items, path),
            Block::Table(table) => self.table(table, path),
            Block::Rule => self.push(path, Leaf::Rule),
        }
    }

    /// Cuts inlines into fragments that each fit alone. A fragment that does not
    /// fit is cut again at half the size.
    fn text(
        &mut self,
        origin: Origin,
        heading: Option<u8>,
        inlines: Vec<Inline>,
        path: &mut Vec<Frame>,
        cap: usize,
    ) {
        for fragment in fragments(inlines, cap) {
            let leaf = Leaf::Text {
                origin,
                heading,
                inlines: coalesce(&fragment),
            };
            if cap <= SMALLEST_CUT || fits(path, &leaf) {
                self.push(path, leaf);
            } else {
                self.text(origin, heading, fragment, path, cap / 2);
            }
        }
    }

    fn code(&mut self, language: Option<String>, text: &str, path: &mut Vec<Frame>) {
        let language = match language {
            Some(name) if name.len() > MAX_LANGUAGE => {
                // Shown as text before the block, so the name does not take budget from the code.
                self.block(
                    Block::Paragraph(vec![Inline::Text(format!("Code language: {name}"))]),
                    path,
                );
                None
            }
            other => other,
        };
        let origin = self.origin();
        self.code_pieces(origin, &language, text, path, UNIT_BYTES);
    }

    /// Cuts code into lines, and long lines into pieces. Pieces of one block are
    /// joined back exactly, so the code keeps every character it had.
    fn code_pieces(
        &mut self,
        origin: Origin,
        language: &Option<String>,
        text: &str,
        path: &mut Vec<Frame>,
        cap: usize,
    ) {
        for piece in code_lines(text, cap) {
            let leaf = Leaf::Code {
                origin,
                language: language.clone(),
                text: piece.to_owned(),
            };
            if cap <= SMALLEST_CUT || fits(path, &leaf) {
                self.push(path, leaf);
            } else {
                self.code_pieces(origin, language, piece, path, cap / 2);
            }
        }
    }

    fn list(&mut self, start: Option<u64>, items: Vec<Vec<Block>>, path: &mut Vec<Frame>) {
        if path.len() >= MAX_DEPTH {
            // Shown as text with its marker, so the numbering still reads.
            for (index, item) in items.into_iter().enumerate() {
                let marker = match start {
                    Some(first) => format!("{}. ", first.saturating_add(index as u64)),
                    None => "- ".to_owned(),
                };
                self.block(Block::Paragraph(vec![Inline::Text(marker)]), path);
                self.blocks(item, path);
            }
            return;
        }
        let origin = self.origin();
        for (index, item) in items.into_iter().enumerate() {
            path.push(Frame::List {
                origin,
                start,
                index,
            });
            if item.is_empty() {
                self.push(path, Leaf::Nothing);
            } else {
                self.blocks(item, path);
            }
            path.pop();
        }
    }

    /// A table is kept as rows under one head, so each message repeats the head
    /// once. If the head is too wide, or any row does not fit alone with it, the
    /// whole table is shown as paragraphs instead: the head once, then each row
    /// with its cells joined.
    fn table(&mut self, table: Table, path: &mut Vec<Frame>) {
        let Table { head, body } = table;
        let origin = self.origin();
        let head = Arc::new(head);
        let head_bytes: usize = head.iter().map(|cell| inlines_weight(cell)).sum();
        let mut table_path = path.clone();
        table_path.push(Frame::Table {
            origin,
            head: Arc::clone(&head),
        });
        let rows: Vec<Leaf> = if body.is_empty() {
            vec![Leaf::Nothing]
        } else {
            body.iter()
                .map(|cells| Leaf::Row {
                    cells: cells.clone(),
                })
                .collect()
        };
        let fits_all = path.len() < MAX_DEPTH
            && head_bytes <= HEAD_BYTES
            && rows.iter().all(|leaf| fits(&table_path, leaf));
        if fits_all {
            for leaf in rows {
                self.push(&table_path, leaf);
            }
        } else {
            let mut blocks = vec![Block::Paragraph(joined(&head))];
            blocks.extend(body.iter().map(|row| Block::Paragraph(joined(row))));
            self.blocks(blocks, path);
        }
    }
}

/// The cells of a row as one paragraph, separated by a visible bar.
fn joined(cells: &[Cell]) -> Vec<Inline> {
    let mut inlines = Vec::new();
    for (index, cell) in cells.iter().enumerate() {
        if index > 0 {
            inlines.push(Inline::Text(" | ".to_owned()));
        }
        inlines.extend(cell.iter().cloned());
    }
    inlines
}

/// Whether a unit with these frames fits every format alone. The unit is rendered
/// exactly as a message holding only it would be, so a fit here is a fit there.
fn fits(path: &[Frame], leaf: &Leaf) -> bool {
    let unit = Unit {
        path: path.to_vec(),
        leaf: leaf.clone(),
    };
    let blocks = assemble(slice::from_ref(&unit));
    [Form::Rich, Form::Html, Form::Plain]
        .into_iter()
        .all(|form| segment::within_budget(&blocks, form).is_some())
}

/// Rebuilds the blocks that consecutive units show as one message. Adjacent
/// fragments of one block rejoin, so a paragraph is one paragraph, a code block
/// keeps its text whole, and a list or table keeps one wrapper for its items or rows.
pub(super) fn assemble(units: &[Unit]) -> Vec<Block> {
    let mut blocks = Vec::new();
    build(units, 0, &mut blocks);
    blocks
}

fn build(units: &[Unit], depth: usize, out: &mut Vec<Block>) {
    // The origin of the text or code block `out` ends with, while it can still grow.
    let mut open: Option<Origin> = None;
    let mut rest = units;
    while let Some(unit) = rest.first() {
        if let Some(frame) = unit.path.get(depth) {
            let origin = frame.origin();
            let run = rest
                .iter()
                .take_while(|unit| unit.path.get(depth).map(Frame::origin) == Some(origin))
                .count();
            let (group, tail) = rest.split_at(run);
            out.push(frame_block(frame, group, depth));
            open = None;
            rest = tail;
            continue;
        }
        rest = &rest[1..];
        match &unit.leaf {
            Leaf::Text {
                origin,
                heading,
                inlines,
            } => {
                let merged = open == Some(*origin)
                    && match out.last_mut() {
                        Some(Block::Paragraph(text) | Block::Heading { text, .. }) => {
                            extend_inlines(text, inlines);
                            true
                        }
                        _ => false,
                    };
                if !merged {
                    out.push(match heading {
                        Some(level) => Block::Heading {
                            level: *level,
                            text: coalesce(inlines),
                        },
                        None => Block::Paragraph(coalesce(inlines)),
                    });
                }
                open = Some(*origin);
            }
            Leaf::Code {
                origin,
                language,
                text,
            } => {
                let merged = open == Some(*origin)
                    && match out.last_mut() {
                        Some(Block::Code { text: existing, .. }) => {
                            existing.push_str(text);
                            true
                        }
                        _ => false,
                    };
                if !merged {
                    out.push(Block::Code {
                        language: language.clone(),
                        text: text.clone(),
                    });
                }
                open = Some(*origin);
            }
            // Rows always sit under a table frame, so this arm is not reached in
            // practice. It keeps the cells as text rather than dropping them.
            Leaf::Row { cells } => {
                out.push(Block::Paragraph(joined(cells)));
                open = None;
            }
            Leaf::Rule => {
                out.push(Block::Rule);
                open = None;
            }
            Leaf::Nothing => open = None,
        }
    }
}

/// The item index of a unit that sits in a list at `depth`, if it does.
fn item_index(unit: &Unit, depth: usize) -> Option<usize> {
    match unit.path.get(depth) {
        Some(Frame::List { index, .. }) => Some(*index),
        _ => None,
    }
}

/// Rebuilds the block that a run of units under one frame makes. The run is one
/// container's units, so its items are its consecutive runs of equal index.
fn frame_block(frame: &Frame, group: &[Unit], depth: usize) -> Block {
    match frame {
        Frame::Quote { .. } => {
            let mut children = Vec::new();
            build(group, depth + 1, &mut children);
            Block::Quote(children)
        }
        Frame::List { start, .. } => {
            let first_index = group
                .first()
                .and_then(|unit| item_index(unit, depth))
                .unwrap_or(0) as u64;
            let mut items = Vec::new();
            let mut rest = group;
            while let Some(unit) = rest.first() {
                let index = item_index(unit, depth);
                let run = rest
                    .iter()
                    .take_while(|next| item_index(next, depth) == index)
                    .count();
                let (item_group, tail) = rest.split_at(run);
                let mut blocks = Vec::new();
                build(item_group, depth + 1, &mut blocks);
                items.push(blocks);
                rest = tail;
            }
            Block::List {
                // A list cut between items keeps the number of its first item in this message.
                start: start.map(|number| number.saturating_add(first_index)),
                items,
            }
        }
        Frame::Table { head, .. } => {
            let body = group
                .iter()
                .filter_map(|unit| match &unit.leaf {
                    Leaf::Row { cells } => Some(cells.clone()),
                    _ => None,
                })
                .collect();
            Block::Table(Table {
                head: head.to_vec(),
                body,
            })
        }
    }
}

/// Cuts inlines into fragments of at most `cap` bytes each. A formatted run that
/// is cut keeps its formatting on each piece; `coalesce` joins them again when
/// they share a message.
fn fragments(inlines: Vec<Inline>, cap: usize) -> Vec<Vec<Inline>> {
    let mut fragments = Vec::new();
    let mut current = Vec::new();
    let mut size = 0;
    for token in tokens(inlines, cap, 0) {
        let bytes = weight(&token);
        if size + bytes > cap && !current.is_empty() {
            fragments.push(std::mem::take(&mut current));
            size = 0;
        }
        size += bytes;
        current.push(token);
    }
    if !current.is_empty() || fragments.is_empty() {
        fragments.push(current);
    }
    fragments
}

/// Splits inlines into tokens of at most `cap` bytes each. Text is cut after
/// whitespace where it can be, so the tokens join back to the same words. A
/// formatted run keeps its formatting on every token it is cut into. A link or
/// image too large for one token is shown as text with its destination.
fn tokens(inlines: Vec<Inline>, cap: usize, depth: usize) -> Vec<Inline> {
    let mut out = Vec::new();
    for inline in inlines {
        match inline {
            Inline::Text(string) => {
                for piece in string.split_inclusive(char::is_whitespace) {
                    out.extend(
                        cut(piece, cap)
                            .into_iter()
                            .map(|part| Inline::Text(part.to_owned())),
                    );
                }
            }
            Inline::Code(code) => out.extend(
                cut(&code, cap)
                    .into_iter()
                    .map(|part| Inline::Code(part.to_owned())),
            ),
            Inline::Break => out.push(Inline::Break),
            Inline::Emphasis(children) => wrap(&mut out, children, cap, depth, Inline::Emphasis),
            Inline::Strong(children) => wrap(&mut out, children, cap, depth, Inline::Strong),
            Inline::Link {
                destination,
                text: label,
            } => {
                // A link with no label shows its destination, so the anchor is never empty.
                let label = if text::plain_inlines(&label).trim().is_empty() {
                    vec![Inline::Text(destination.clone())]
                } else {
                    label
                };
                if destination.len() + inlines_weight(&label) <= cap {
                    out.push(Inline::Link {
                        destination,
                        text: label,
                    });
                } else {
                    let mut shown = label;
                    // As the text renderer does: the destination is shown unless the text is it.
                    if text::plain_inlines(&shown) != destination {
                        shown.push(Inline::Text(format!(" ({destination})")));
                    }
                    out.extend(tokens(shown, cap, depth));
                }
            }
            Inline::Image { destination, alt } => {
                if destination.len() + inlines_weight(&alt) <= cap {
                    out.push(Inline::Image { destination, alt });
                } else {
                    let label = text::image_label(&alt, &destination);
                    out.extend(tokens(vec![Inline::Text(label)], cap, depth));
                }
            }
        }
    }
    out
}

/// Keeps each token of a formatted run inside its own wrapper. Past the depth
/// limit the wrapper is dropped and the text kept.
fn wrap(
    out: &mut Vec<Inline>,
    children: Vec<Inline>,
    cap: usize,
    depth: usize,
    kind: fn(Vec<Inline>) -> Inline,
) {
    let inner = tokens(children, cap, depth + 1);
    if depth >= MAX_DEPTH {
        out.extend(inner);
    } else {
        out.extend(inner.into_iter().map(|token| kind(vec![token])));
    }
}

/// Cuts text into lines, and long lines into pieces of at most `cap` bytes. Each
/// piece keeps its own line ending, so the pieces join back to the same text.
fn code_lines(text: &str, cap: usize) -> Vec<&str> {
    if text.is_empty() {
        return vec![""];
    }
    text.split_inclusive('\n')
        .flat_map(|line| cut(line, cap))
        .collect()
}

/// Cuts text into pieces of at most `cap` bytes, only at character boundaries.
/// A character is never split, so a piece is never empty.
fn cut(text: &str, cap: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = cap.min(rest.len());
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            end = rest.chars().next().map_or(rest.len(), char::len_utf8);
        }
        let (piece, tail) = rest.split_at(end);
        pieces.push(piece);
        rest = tail;
    }
    pieces
}

/// The raw bytes of one inline, including the destination of a link or image.
fn weight(inline: &Inline) -> usize {
    match inline {
        Inline::Text(text) | Inline::Code(text) => text.len(),
        Inline::Break => 1,
        Inline::Emphasis(children) | Inline::Strong(children) => inlines_weight(children),
        Inline::Link { destination, text } => destination.len() + inlines_weight(text),
        Inline::Image { destination, alt } => destination.len() + inlines_weight(alt),
    }
}

fn inlines_weight(inlines: &[Inline]) -> usize {
    inlines.iter().map(weight).sum()
}

/// Joins adjacent text, code and same-kind formatting, so a block cut into
/// fragments shows its formatting once.
fn coalesce(inlines: &[Inline]) -> Vec<Inline> {
    let mut out = Vec::new();
    extend_inlines(&mut out, inlines);
    out
}

fn extend_inlines(out: &mut Vec<Inline>, inlines: &[Inline]) {
    for inline in inlines {
        let merged = match out.last_mut() {
            Some(last) => merge_inline(last, inline),
            None => false,
        };
        if !merged {
            out.push(inline.clone());
        }
    }
}

fn merge_inline(last: &mut Inline, inline: &Inline) -> bool {
    match (last, inline) {
        (Inline::Text(a), Inline::Text(b)) | (Inline::Code(a), Inline::Code(b)) => {
            a.push_str(b);
            true
        }
        (Inline::Strong(a), Inline::Strong(b)) | (Inline::Emphasis(a), Inline::Emphasis(b)) => {
            extend_inlines(a, b);
            true
        }
        _ => false,
    }
}
