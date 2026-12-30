//! Parses Markdown into the small tree that all three renderers read.
//!
//! Only these constructs get structure: paragraphs, headings, block quotes, code
//! blocks, ordered and unordered lists, pipe tables, thematic breaks, emphasis,
//! strong emphasis, inline code, links and images. Everything else keeps its
//! text. Extensions that would change that text (strikethrough, task lists,
//! footnotes, math) stay off, so their markers are shown as written.

use std::iter::Peekable;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag};
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Block {
    Paragraph(Vec<Inline>),
    Heading {
        level: u8,
        text: Vec<Inline>,
    },
    Quote(Vec<Block>),
    Code {
        language: Option<String>,
        text: String,
    },
    /// `start` is the first number of an ordered list and `None` for a bulleted one.
    List {
        start: Option<u64>,
        items: Vec<Vec<Block>>,
    },
    Table(Table),
    Rule,
}

/// A pipe table. Every row has the same number of cells: short rows are padded
/// with empty cells, so no content is ever dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Table {
    pub(super) head: Vec<Cell>,
    pub(super) body: Vec<Vec<Cell>>,
}

pub(super) type Cell = Vec<Inline>;

/// `Serialize` is only for the segmentation fingerprint, which needs an encoding
/// that does not change with the compiler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) enum Inline {
    Text(String),
    /// A line break inside a paragraph, from a soft or hard break.
    Break,
    Emphasis(Vec<Inline>),
    Strong(Vec<Inline>),
    Code(String),
    Link {
        destination: String,
        text: Vec<Inline>,
    },
    Image {
        destination: String,
        alt: Vec<Inline>,
    },
}

/// Deepest nesting of containers and spans that is read as structure. Deeper
/// input is shown as its own text, so the recursive readers and the drop of the
/// tree never see a deep structure.
/// shortcut: a fixed depth, well above the 16 levels kept as structure; raise it
/// only after a stack test at the new depth.
const MAX_NESTING: usize = 64;

pub(super) fn parse(markdown: &str) -> Vec<Block> {
    if too_deep(markdown) {
        return raw_lines(markdown);
    }
    let mut events = Parser::new_ext(markdown, Options::ENABLE_TABLES).peekable();
    blocks(&mut events)
}

/// Whether the source nests deeper than `MAX_NESTING`. Counted from the event
/// stream before any tree is built, so the check itself does not recurse.
fn too_deep(markdown: &str) -> bool {
    let mut depth = 0_usize;
    for event in Parser::new_ext(markdown, Options::ENABLE_TABLES) {
        match event {
            Event::Start(_) => {
                depth += 1;
                if depth > MAX_NESTING {
                    return true;
                }
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// The source as text, one line per line. Used for input too deep to read as
/// structure, so its content is shown as written rather than dropped.
fn raw_lines(markdown: &str) -> Vec<Block> {
    let mut inlines = Vec::new();
    for (index, line) in markdown.lines().enumerate() {
        if index > 0 {
            inlines.push(Inline::Break);
        }
        inlines.push(Inline::Text(line.to_owned()));
    }
    vec![Block::Paragraph(inlines)]
}

/// Reads block events up to the end of the enclosing container, or to the end of
/// the input at the top level. Loose inline events, as in a tight list item, form
/// an implicit paragraph.
fn blocks<'a, I>(events: &mut Peekable<I>) -> Vec<Block>
where
    I: Iterator<Item = Event<'a>>,
{
    let mut out = Vec::new();
    while let Some(event) = events.next() {
        match event {
            Event::End(_) => break,
            Event::Start(Tag::Paragraph) => out.push(Block::Paragraph(inlines_until_end(events))),
            Event::Start(Tag::Heading { level, .. }) => out.push(Block::Heading {
                level: level as u8,
                text: inlines_until_end(events),
            }),
            Event::Start(Tag::BlockQuote(_)) => out.push(Block::Quote(blocks(events))),
            Event::Start(Tag::CodeBlock(kind)) => out.push(code_block(kind, events)),
            Event::Start(Tag::List(start)) => out.push(list(start, events)),
            Event::Start(Tag::Table(_)) => out.push(Block::Table(table(events))),
            // Raw HTML is kept as text; the renderers escape it.
            Event::Start(Tag::HtmlBlock) => out.push(Block::Paragraph(inlines_until_end(events))),
            Event::Rule => out.push(Block::Rule),
            Event::Start(tag) if !is_inline_tag(&tag) => out.extend(blocks(events)),
            other => {
                let mut run = Vec::new();
                inline_into(other, events, &mut run);
                while events.peek().is_some_and(starts_inline) {
                    let Some(next) = events.next() else { break };
                    inline_into(next, events, &mut run);
                }
                out.push(Block::Paragraph(run));
            }
        }
    }
    out
}

fn inlines_until_end<'a, I>(events: &mut Peekable<I>) -> Vec<Inline>
where
    I: Iterator<Item = Event<'a>>,
{
    let mut out = Vec::new();
    while let Some(event) = events.next() {
        if matches!(event, Event::End(_)) {
            break;
        }
        inline_into(event, events, &mut out);
    }
    out
}

/// Converts one inline event, reading its children when it opens a span.
fn inline_into<'a, I>(event: Event<'a>, events: &mut Peekable<I>, out: &mut Vec<Inline>)
where
    I: Iterator<Item = Event<'a>>,
{
    match event {
        Event::Text(text)
        | Event::Html(text)
        | Event::InlineHtml(text)
        | Event::InlineMath(text)
        | Event::DisplayMath(text) => out.push(Inline::Text(text.into_string())),
        Event::FootnoteReference(label) => out.push(Inline::Text(format!("[^{label}]"))),
        Event::TaskListMarker(done) => {
            out.push(Inline::Text(if done { "[x] " } else { "[ ] " }.to_owned()));
        }
        Event::Code(code) => out.push(Inline::Code(code.into_string())),
        Event::SoftBreak | Event::HardBreak => out.push(Inline::Break),
        Event::Start(Tag::Emphasis) => out.push(Inline::Emphasis(inlines_until_end(events))),
        Event::Start(Tag::Strong) => out.push(Inline::Strong(inlines_until_end(events))),
        Event::Start(Tag::Link { dest_url, .. }) => out.push(Inline::Link {
            destination: dest_url.into_string(),
            text: inlines_until_end(events),
        }),
        Event::Start(Tag::Image { dest_url, .. }) => out.push(Inline::Image {
            destination: dest_url.into_string(),
            alt: inlines_until_end(events),
        }),
        // The inline extensions are off, so this only keeps their text if one appears.
        Event::Start(_) => out.extend(inlines_until_end(events)),
        Event::End(_) | Event::Rule => {
            unreachable!("callers route block-level events before inline conversion")
        }
    }
}

fn starts_inline(event: &Event<'_>) -> bool {
    match event {
        Event::Start(tag) => is_inline_tag(tag),
        Event::End(_) | Event::Rule => false,
        _ => true,
    }
}

fn is_inline_tag(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::Emphasis
            | Tag::Strong
            | Tag::Strikethrough
            | Tag::Superscript
            | Tag::Subscript
            | Tag::Link { .. }
            | Tag::Image { .. }
    )
}

fn code_block<'a, I>(kind: CodeBlockKind<'a>, events: &mut Peekable<I>) -> Block
where
    I: Iterator<Item = Event<'a>>,
{
    let language = match kind {
        CodeBlockKind::Fenced(info) => info.split_whitespace().next().map(str::to_owned),
        CodeBlockKind::Indented => None,
    };
    let mut text = String::new();
    for event in events.by_ref() {
        match event {
            Event::Text(part) => text.push_str(&part),
            Event::End(_) => break,
            _ => unreachable!("a code block holds only text events"),
        }
    }
    // Each code line ends with a newline; the block itself does not.
    if text.ends_with('\n') {
        text.pop();
    }
    Block::Code { language, text }
}

fn list<'a, I>(start: Option<u64>, events: &mut Peekable<I>) -> Block
where
    I: Iterator<Item = Event<'a>>,
{
    let mut items = Vec::new();
    while let Some(event) = events.next() {
        match event {
            Event::Start(Tag::Item) => items.push(blocks(events)),
            Event::End(_) => break,
            _ => unreachable!("a list holds only items"),
        }
    }
    Block::List { start, items }
}

fn table<'a, I>(events: &mut Peekable<I>) -> Table
where
    I: Iterator<Item = Event<'a>>,
{
    let mut head = Vec::new();
    let mut body = Vec::new();
    while let Some(event) = events.next() {
        match event {
            Event::Start(Tag::TableHead) => head = table_cells(events),
            Event::Start(Tag::TableRow) => body.push(table_cells(events)),
            Event::End(_) => break,
            _ => unreachable!("a table holds only a head and rows"),
        }
    }
    let columns = std::iter::once(&head)
        .chain(body.iter())
        .map(Vec::len)
        .max()
        .unwrap_or(0);
    for row in std::iter::once(&mut head).chain(body.iter_mut()) {
        row.resize_with(columns, Vec::new);
    }
    Table { head, body }
}

fn table_cells<'a, I>(events: &mut Peekable<I>) -> Vec<Cell>
where
    I: Iterator<Item = Event<'a>>,
{
    let mut cells = Vec::new();
    while let Some(event) = events.next() {
        match event {
            Event::Start(Tag::TableCell) => cells.push(inlines_until_end(events)),
            Event::End(_) => break,
            _ => unreachable!("a table row holds only cells"),
        }
    }
    cells
}
