//! Telegram-compatible HTML and plain text from the shared document tree.
//!
//! Both are built as lines, so list indentation and quote markers apply to every
//! line of a block. Code and tables keep their text verbatim: an indent is never
//! written inside a code block, where it would become part of the code.

use super::document::{Block, Inline, Table};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Html,
    Plain,
}

/// One output line. `prefix` holds list indentation or quote markers. `text` never
/// contains a newline; multi-line text is split into lines first.
struct Line {
    prefix: String,
    text: String,
}

impl Line {
    fn new(prefix: &str, text: &str) -> Self {
        Self {
            prefix: prefix.to_owned(),
            text: text.to_owned(),
        }
    }

    fn render(&self) -> String {
        if self.text.is_empty() {
            // Keep quote markers on blank lines, but no trailing spaces.
            self.prefix.trim_end().to_owned()
        } else {
            format!("{}{}", self.prefix, self.text)
        }
    }
}

/// Telegram-compatible HTML. Only `b`, `i`, `code`, `pre`, `blockquote` and `a`
/// are used, all of which Telegram supports. Headings are bold text, lists keep
/// their markers, and tables become preformatted text.
pub(super) fn html(blocks: &[Block]) -> String {
    render(blocks, Flavor::Html)
}

/// Readable text with no markup. Code keeps its fences and tables keep their columns.
pub(super) fn plain(blocks: &[Block]) -> String {
    render(blocks, Flavor::Plain)
}

/// The text of inline content with no markup, for example a link label.
pub(super) fn plain_inlines(inlines: &[Inline]) -> String {
    inline_text(inlines, Flavor::Plain)
}

/// Whether a link may be shown as a clickable link. Other destinations are shown
/// as text, so a relative path or unknown scheme cannot make Telegram reject the message.
pub(super) fn is_web_link(destination: &str) -> bool {
    let lower = destination.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

/// The text that stands in for an image. Images are never fetched.
pub(super) fn image_label(alt: &[Inline], destination: &str) -> String {
    let alt = plain_inlines(alt);
    if alt.is_empty() {
        format!("[image] ({destination})")
    } else {
        format!("[image: {alt}] ({destination})")
    }
}

fn render(blocks: &[Block], flavor: Flavor) -> String {
    let mut lines = Vec::new();
    push_blocks(&mut lines, blocks, flavor, "", true);
    lines
        .iter()
        .map(Line::render)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Adds the blocks as lines. `separate` puts a blank line between siblings; list
/// items pass `false` so a tight list stays tight.
fn push_blocks(
    out: &mut Vec<Line>,
    blocks: &[Block],
    flavor: Flavor,
    prefix: &str,
    separate: bool,
) {
    for (index, block) in blocks.iter().enumerate() {
        if separate && index > 0 {
            out.push(Line::new(prefix, ""));
        }
        push_block(out, block, flavor, prefix);
    }
}

fn push_block(out: &mut Vec<Line>, block: &Block, flavor: Flavor, prefix: &str) {
    match block {
        Block::Paragraph(inlines) => push_text(out, prefix, &inline_text(inlines, flavor)),
        Block::Heading { text, .. } => {
            let text = inline_text(text, flavor);
            let text = if flavor == Flavor::Html {
                format!("<b>{text}</b>")
            } else {
                text
            };
            push_text(out, prefix, &text);
        }
        Block::Quote(blocks) => match flavor {
            Flavor::Html => {
                out.push(Line::new(prefix, "<blockquote>"));
                push_blocks(out, blocks, flavor, prefix, true);
                out.push(Line::new(prefix, "</blockquote>"));
            }
            Flavor::Plain => push_blocks(out, blocks, flavor, &format!("{prefix}> "), true),
        },
        Block::Code { language, text } => {
            push_code(out, language.as_deref(), text, flavor, prefix);
        }
        Block::List { start, items } => push_list(out, *start, items, flavor, prefix),
        Block::Table(table) => push_table(out, table, flavor, prefix),
        Block::Rule => out.push(Line::new(prefix, "---")),
    }
}

fn push_text(out: &mut Vec<Line>, prefix: &str, text: &str) {
    if text.is_empty() {
        out.push(Line::new(prefix, ""));
    } else {
        out.extend(text.lines().map(|line| Line::new(prefix, line)));
    }
}

fn push_code(
    out: &mut Vec<Line>,
    language: Option<&str>,
    text: &str,
    flavor: Flavor,
    prefix: &str,
) {
    match flavor {
        Flavor::Html => {
            let opening = match language {
                Some(language) => {
                    format!("<pre><code class=\"language-{}\">", escape_html(language))
                }
                None => "<pre><code>".to_owned(),
            };
            out.push(Line::new("", &opening));
            out.extend(text.lines().map(|line| Line::new("", &escape_html(line))));
            out.push(Line::new("", "</code></pre>"));
        }
        Flavor::Plain => {
            out.push(Line::new(prefix, &format!("```{}", language.unwrap_or(""))));
            out.extend(text.lines().map(|line| Line::new(prefix, line)));
            out.push(Line::new(prefix, "```"));
        }
    }
}

fn push_list(
    out: &mut Vec<Line>,
    start: Option<u64>,
    items: &[Vec<Block>],
    flavor: Flavor,
    prefix: &str,
) {
    for (index, item) in items.iter().enumerate() {
        let marker = match start {
            Some(first) => format!("{}. ", first.saturating_add(index as u64)),
            None => "- ".to_owned(),
        };
        let indent = format!("{prefix}{}", " ".repeat(marker.len()));
        let first = out.len();
        push_blocks(out, item, flavor, &indent, false);
        if out.len() == first {
            out.push(Line::new(&format!("{prefix}{marker}"), ""));
        } else {
            // The item's first line carries the marker where its indent would be.
            // Verbatim lines (HTML code) have no indent, so the marker goes on them.
            let line = &mut out[first];
            let rest = line
                .prefix
                .strip_prefix(indent.as_str())
                .unwrap_or("")
                .to_owned();
            line.prefix = format!("{prefix}{marker}{rest}");
        }
    }
}

fn push_table(out: &mut Vec<Line>, table: &Table, flavor: Flavor, prefix: &str) {
    let grid: Vec<Vec<String>> = std::iter::once(&table.head)
        .chain(table.body.iter())
        .map(|row| {
            row.iter()
                .map(|cell| plain_inlines(cell))
                .collect::<Vec<String>>()
        })
        .collect();
    let columns = grid.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths: Vec<usize> = vec![0; columns];
    for row in &grid {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }

    let mut lines = Vec::new();
    for (index, row) in grid.iter().enumerate() {
        let text = (0..columns)
            .map(|column| {
                let cell = row.get(column).map_or("", String::as_str);
                format!("{cell:<width$}", width = widths[column])
            })
            .collect::<Vec<_>>()
            .join(" | ");
        lines.push(text.trim_end().to_owned());
        if index == 0 {
            let rule = widths
                .iter()
                .map(|width| "-".repeat(*width))
                .collect::<Vec<_>>()
                .join("-+-");
            lines.push(rule);
        }
    }

    match flavor {
        Flavor::Html => {
            out.push(Line::new("", "<pre>"));
            out.extend(lines.iter().map(|line| Line::new("", &escape_html(line))));
            out.push(Line::new("", "</pre>"));
        }
        Flavor::Plain => out.extend(lines.iter().map(|line| Line::new(prefix, line))),
    }
}

fn inline_text(inlines: &[Inline], flavor: Flavor) -> String {
    let mut out = String::new();
    push_inlines(&mut out, inlines, flavor);
    out
}

fn push_inlines(out: &mut String, inlines: &[Inline], flavor: Flavor) {
    for inline in inlines {
        match inline {
            Inline::Text(text) => push_escaped(out, text, flavor),
            Inline::Break => out.push('\n'),
            Inline::Emphasis(children) => wrap(out, "i", children, flavor),
            Inline::Strong(children) => wrap(out, "b", children, flavor),
            Inline::Code(code) => match flavor {
                Flavor::Html => {
                    out.push_str("<code>");
                    push_escaped(out, code, flavor);
                    out.push_str("</code>");
                }
                // Backticks keep inline code recognisable without any markup.
                Flavor::Plain => {
                    out.push('`');
                    out.push_str(code);
                    out.push('`');
                }
            },
            Inline::Link { destination, text } => {
                if flavor == Flavor::Html && is_web_link(destination) {
                    out.push_str("<a href=\"");
                    push_escaped(out, destination, flavor);
                    out.push_str("\">");
                    push_inlines(out, text, flavor);
                    out.push_str("</a>");
                } else {
                    push_inlines(out, text, flavor);
                    // Show the destination unless the link text already is the destination.
                    if plain_inlines(text) != *destination {
                        push_escaped(out, &format!(" ({destination})"), flavor);
                    }
                }
            }
            Inline::Image { destination, alt } => {
                push_escaped(out, &image_label(alt, destination), flavor);
            }
        }
    }
}

fn wrap(out: &mut String, tag: &str, children: &[Inline], flavor: Flavor) {
    match flavor {
        Flavor::Html => {
            out.push_str(&format!("<{tag}>"));
            push_inlines(out, children, flavor);
            out.push_str(&format!("</{tag}>"));
        }
        Flavor::Plain => push_inlines(out, children, flavor),
    }
}

fn push_escaped(out: &mut String, text: &str, flavor: Flavor) {
    match flavor {
        Flavor::Plain => out.push_str(text),
        Flavor::Html => {
            for ch in text.chars() {
                match ch {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '"' => out.push_str("&quot;"),
                    other => out.push(other),
                }
            }
        }
    }
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    push_escaped(&mut out, text, Flavor::Html);
    out
}
