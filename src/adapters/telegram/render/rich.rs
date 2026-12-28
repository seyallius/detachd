//! Structured rich blocks for sendRichMessage. Raw Markdown and HTML are never
//! sent in this form, because Rasagram rejects them.
//!
//! Shapes used: `paragraph`, `heading`, `pre`, `list`, `blockquote`, `table` and
//! `divider` blocks, and `bold`, `italic`, `code` and `url` text, with plain
//! strings for everything else.
//!
//! Verified on Rasagram: paragraphs, a heading with size 2, a `pre` with a
//! language, unordered lists, tables, and bold, italic and code text.
//! Taken from the Bot API documentation only, not yet verified on Rasagram:
//! `blockquote`, `divider`, `url` text, heading sizes other than 2, a `pre`
//! without a language, and the ordered-list `value` and `type` fields.

use serde_json::{Value, json};

use super::{
    document::{Block, Inline, Table},
    text::{image_label, is_web_link, plain_inlines},
};

/// The `rich_message` value of a sendRichMessage request: `{"blocks": [...]}`.
pub(super) fn message(blocks: &[Block]) -> Value {
    json!({"blocks": blocks_value(blocks)})
}

fn blocks_value(blocks: &[Block]) -> Vec<Value> {
    blocks.iter().map(block_value).collect()
}

fn block_value(block: &Block) -> Value {
    match block {
        Block::Paragraph(text) => json!({"type": "paragraph", "text": rich_text(text)}),
        Block::Heading { level, text } => {
            json!({"type": "heading", "text": rich_text(text), "size": level})
        }
        Block::Quote(blocks) => json!({"type": "blockquote", "blocks": blocks_value(blocks)}),
        Block::Code { language, text } => {
            let mut block = json!({"type": "pre", "text": text});
            if let Some(language) = language {
                block["language"] = json!(language);
            }
            block
        }
        Block::List { start, items } => {
            let items: Vec<Value> = items
                .iter()
                .enumerate()
                .map(|(index, item)| list_item(*start, index, item))
                .collect();
            json!({"type": "list", "items": items})
        }
        Block::Table(table) => {
            let cells = table_rows(table);
            json!({"type": "table", "is_bordered": true, "cells": cells})
        }
        Block::Rule => json!({"type": "divider"}),
    }
}

fn list_item(start: Option<u64>, index: usize, blocks: &[Block]) -> Value {
    // An item with no content still needs a block to be valid.
    let content = if blocks.is_empty() {
        vec![json!({"type": "paragraph", "text": ""})]
    } else {
        blocks_value(blocks)
    };
    let mut item = json!({"blocks": content});
    if let Some(first) = start {
        item["value"] = json!(first.saturating_add(index as u64));
        item["type"] = json!("1");
    }
    item
}

fn table_rows(table: &Table) -> Vec<Vec<Value>> {
    let head: Vec<Value> = table
        .head
        .iter()
        .map(|cell| cell_value(cell, true))
        .collect();
    let mut rows = vec![head];
    for row in &table.body {
        let cells: Vec<Value> = row.iter().map(|cell| cell_value(cell, false)).collect();
        rows.push(cells);
    }
    rows
}

fn cell_value(cell: &[Inline], header: bool) -> Value {
    if header {
        json!({"text": rich_text(cell), "is_header": true})
    } else {
        json!({"text": rich_text(cell)})
    }
}

/// A RichText value: a plain string when nothing is formatted, otherwise an array.
fn rich_text(inlines: &[Inline]) -> Value {
    let mut parts: Vec<Value> = Vec::new();
    push_parts(&mut parts, inlines);
    if parts.is_empty() {
        return Value::String(String::new());
    }
    if let [Value::String(text)] = parts.as_slice() {
        return Value::String(text.clone());
    }
    Value::Array(parts)
}

fn push_parts(parts: &mut Vec<Value>, inlines: &[Inline]) {
    for inline in inlines {
        match inline {
            Inline::Text(text) => push_string(parts, text),
            Inline::Break => push_string(parts, "\n"),
            Inline::Emphasis(children) => parts.push(styled("italic", children)),
            Inline::Strong(children) => parts.push(styled("bold", children)),
            Inline::Code(code) => parts.push(json!({"type": "code", "text": code})),
            Inline::Link { destination, text } => {
                if is_web_link(destination) {
                    parts.push(json!({
                        "type": "url",
                        "text": rich_text(text),
                        "url": destination,
                    }));
                } else {
                    push_parts(parts, text);
                    if plain_inlines(text) != *destination {
                        push_string(parts, &format!(" ({destination})"));
                    }
                }
            }
            Inline::Image { destination, alt } => {
                push_string(parts, &image_label(alt, destination));
            }
        }
    }
}

/// Adds text to the last plain string, so adjacent text stays one string.
fn push_string(parts: &mut Vec<Value>, text: &str) {
    match parts.last_mut() {
        Some(Value::String(last)) => last.push_str(text),
        _ => parts.push(Value::String(text.to_owned())),
    }
}

fn styled(kind: &str, children: &[Inline]) -> Value {
    json!({"type": kind, "text": rich_text(children)})
}
