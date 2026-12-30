//! Renderer tests. Expected output is written out in full, so a change in any
//! renderer shows up as an exact text difference.

use serde_json::json;

use super::{Form, Payload, document::parse, plan, rich, text};
use crate::messaging::Markdown;

/// The renderers applied to a whole message, as the tests compare them.
fn html(markdown: &Markdown) -> String {
    text::html(&parse(markdown.as_str()))
}

fn plain(markdown: &Markdown) -> String {
    text::plain(&parse(markdown.as_str()))
}

fn rich_message(markdown: &Markdown) -> serde_json::Value {
    rich::message(&parse(markdown.as_str()))
}

fn md(source: &str) -> Markdown {
    Markdown::new(source).expect("fixtures are not empty")
}

#[test]
fn paragraphs_and_headings_keep_their_order() {
    let source = md("# Title\n\nFirst para.\n\nSecond");
    assert_eq!(plain(&source), "Title\n\nFirst para.\n\nSecond");
    assert_eq!(html(&source), "<b>Title</b>\n\nFirst para.\n\nSecond");
    assert_eq!(
        rich_message(&source),
        json!({"blocks": [
            {"type": "heading", "text": "Title", "size": 1},
            {"type": "paragraph", "text": "First para."},
            {"type": "paragraph", "text": "Second"},
        ]})
    );
}

#[test]
fn inline_formatting_matches_the_verified_rich_paragraph() {
    let source = md("**Build:** passed — Unicode: 🚀 café; *verified*\nPath: `/tmp/detachd/app`");
    assert_eq!(
        plain(&source),
        "Build: passed — Unicode: 🚀 café; verified\nPath: `/tmp/detachd/app`"
    );
    assert_eq!(
        html(&source),
        "<b>Build:</b> passed — Unicode: 🚀 café; <i>verified</i>\nPath: <code>/tmp/detachd/app</code>"
    );
    assert_eq!(
        rich_message(&source),
        json!({"blocks": [{"type": "paragraph", "text": [
            {"type": "bold", "text": "Build:"},
            " passed — Unicode: 🚀 café; ",
            {"type": "italic", "text": "verified"},
            "\nPath: ",
            {"type": "code", "text": "/tmp/detachd/app"},
        ]}]})
    );
}

#[test]
fn nested_emphasis_nests_in_every_renderer() {
    let source = md("*outer **inner** end*");
    assert_eq!(plain(&source), "outer inner end");
    assert_eq!(html(&source), "<i>outer <b>inner</b> end</i>");
    assert_eq!(
        rich_message(&source),
        json!({"blocks": [{"type": "paragraph", "text": [
            {"type": "italic", "text": ["outer ", {"type": "bold", "text": "inner"}, " end"]},
        ]}]})
    );
}

#[test]
fn fenced_code_keeps_its_language_and_text() {
    let source = md("```rust\nfn main() {}\n```");
    assert_eq!(plain(&source), "```rust\nfn main() {}\n```");
    assert_eq!(
        html(&source),
        "<pre><code class=\"language-rust\">\nfn main() {}\n</code></pre>"
    );
    assert_eq!(
        rich_message(&source),
        json!({"blocks": [{"type": "pre", "text": "fn main() {}", "language": "rust"}]})
    );
}

#[test]
fn code_is_escaped_in_html_and_verbatim_in_plain() {
    let source = md("```\na < b && c\n```");
    assert_eq!(plain(&source), "```\na < b && c\n```");
    assert_eq!(
        html(&source),
        "<pre><code>\na &lt; b &amp;&amp; c\n</code></pre>"
    );
}

#[test]
fn list_items_keep_code_verbatim_in_html() {
    let source = md("- item\n\n  ```\n  code\n  ```");
    // The marker replaces the item's indent, and the code keeps its own text.
    assert_eq!(plain(&source), "- item\n  ```\n  code\n  ```");
    assert_eq!(html(&source), "- item\n<pre><code>\ncode\n</code></pre>");
}

#[test]
fn bulleted_lists_nest_and_stay_tight() {
    let source = md("- one\n- two\n  - nested");
    assert_eq!(plain(&source), "- one\n- two\n  - nested");
    assert_eq!(html(&source), "- one\n- two\n  - nested");
    assert_eq!(
        rich_message(&source),
        json!({"blocks": [{"type": "list", "items": [
            {"blocks": [{"type": "paragraph", "text": "one"}]},
            {"blocks": [
                {"type": "paragraph", "text": "two"},
                {"type": "list", "items": [{"blocks": [{"type": "paragraph", "text": "nested"}]}]},
            ]},
        ]}]})
    );
}

#[test]
fn ordered_lists_count_from_their_first_number() {
    let source = md("3. third\n4. fourth");
    assert_eq!(plain(&source), "3. third\n4. fourth");
    assert_eq!(html(&source), "3. third\n4. fourth");
    assert_eq!(
        rich_message(&source),
        json!({"blocks": [{"type": "list", "items": [
            {"blocks": [{"type": "paragraph", "text": "third"}], "value": 3, "type": "1"},
            {"blocks": [{"type": "paragraph", "text": "fourth"}], "value": 4, "type": "1"},
        ]}]})
    );
}

#[test]
fn tables_align_columns_and_match_the_verified_rich_table() {
    let source = md("| Check | Result |\n| --- | --- |\n| Build | Passed |");
    assert_eq!(
        plain(&source),
        "Check | Result\n------+-------\nBuild | Passed"
    );
    assert_eq!(
        html(&source),
        "<pre>\nCheck | Result\n------+-------\nBuild | Passed\n</pre>"
    );
    assert_eq!(
        rich_message(&source),
        json!({"blocks": [{
            "type": "table",
            "is_bordered": true,
            "cells": [
                [{"text": "Check", "is_header": true}, {"text": "Result", "is_header": true}],
                [{"text": "Build"}, {"text": "Passed"}],
            ],
        }]})
    );
}

#[test]
fn quotes_links_and_images_keep_their_destinations() {
    let source = md("> quoted **text**\n\n\
        [docs](https://example.com/docs) and ![logo](https://example.com/logo.png)");
    assert_eq!(
        plain(&source),
        "> quoted text\n\ndocs (https://example.com/docs) and [image: logo] (https://example.com/logo.png)"
    );
    assert_eq!(
        html(&source),
        "<blockquote>\nquoted <b>text</b>\n</blockquote>\n\n\
        <a href=\"https://example.com/docs\">docs</a> and [image: logo] (https://example.com/logo.png)"
    );
    assert_eq!(
        rich_message(&source),
        json!({"blocks": [
            {"type": "blockquote", "blocks": [
                {"type": "paragraph", "text": ["quoted ", {"type": "bold", "text": "text"}]},
            ]},
            {"type": "paragraph", "text": [
                {"type": "url", "text": "docs", "url": "https://example.com/docs"},
                " and [image: logo] (https://example.com/logo.png)",
            ]},
        ]})
    );
}

#[test]
fn only_http_links_become_links_and_others_show_their_destination() {
    let autolink = md("<https://example.com>");
    assert_eq!(plain(&autolink), "https://example.com");
    assert_eq!(
        html(&autolink),
        "<a href=\"https://example.com\">https://example.com</a>"
    );

    let other = md("[spec](docs/spec.md) and [bad](javascript:alert(1))");
    let shown = "spec (docs/spec.md) and bad (javascript:alert(1))";
    assert_eq!(plain(&other), shown);
    assert_eq!(html(&other), shown);
    assert_eq!(
        rich_message(&other),
        json!({"blocks": [{"type": "paragraph", "text": shown}]})
    );
}

#[test]
fn unicode_emoji_and_paths_pass_through_unchanged() {
    let source = md("Config at `/home/ümlaut/proj/🚀 app/src` and ~/café.rs ✓");
    assert_eq!(
        plain(&source),
        "Config at `/home/ümlaut/proj/🚀 app/src` and ~/café.rs ✓"
    );
    assert_eq!(
        html(&source),
        "Config at <code>/home/ümlaut/proj/🚀 app/src</code> and ~/café.rs ✓"
    );
    assert_eq!(
        rich_message(&source),
        json!({"blocks": [{"type": "paragraph", "text": [
            "Config at ",
            {"type": "code", "text": "/home/ümlaut/proj/🚀 app/src"},
            " and ~/café.rs ✓",
        ]}]})
    );
}

#[test]
fn raw_html_and_special_characters_are_escaped_in_html() {
    let source = md("Use <b>bold</b> & <script>alert(1)</script>\n\n\
        <div class=\"x\">raw</div>\n\n*a < b* & \"quotes\"");
    assert_eq!(
        plain(&source),
        "Use <b>bold</b> & <script>alert(1)</script>\n\n\
        <div class=\"x\">raw</div>\n\na < b & \"quotes\""
    );
    let escaped = html(&source);
    assert_eq!(
        escaped,
        "Use &lt;b&gt;bold&lt;/b&gt; &amp; &lt;script&gt;alert(1)&lt;/script&gt;\n\n\
        &lt;div class=&quot;x&quot;&gt;raw&lt;/div&gt;\n\n\
        <i>a &lt; b</i> &amp; &quot;quotes&quot;"
    );
    assert!(!escaped.contains("<script>"));
}

#[test]
fn unsupported_constructs_keep_their_text() {
    let source = md("~~gone~~ and $x^2$ and [^1] and <!-- note -->");
    assert_eq!(
        plain(&source),
        "~~gone~~ and $x^2$ and [^1] and <!-- note -->"
    );
    assert_eq!(
        html(&source),
        "~~gone~~ and $x^2$ and [^1] and &lt;!-- note --&gt;"
    );

    let tasks = md("- [ ] open\n- [x] done");
    assert_eq!(plain(&tasks), "- [ ] open\n- [x] done");
}

#[test]
fn malformed_markdown_is_shown_as_written() {
    let source = md("**unclosed *emphasis and [broken](");
    assert_eq!(plain(&source), "**unclosed *emphasis and [broken](");
    assert_eq!(html(&source), "**unclosed *emphasis and [broken](");
}

#[test]
fn empty_input_renders_to_nothing() {
    assert!(parse("").is_empty());
    assert!(parse(" \n\t").is_empty());
    assert_eq!(text::plain(&[]), "");
    assert_eq!(text::html(&[]), "");
    assert_eq!(rich::message(&[]), json!({"blocks": []}));
}

#[test]
fn long_content_is_never_truncated() {
    let paragraphs: Vec<String> = (0..4000)
        .map(|index| format!("Line {index} café 🚀 /tmp/work/{index}"))
        .collect();
    let source = paragraphs.join("\n\n");
    assert!(
        source.len() > 32_768,
        "the fixture must exceed the rich budget"
    );
    let markdown = md(&source);
    assert_eq!(plain(&markdown), source);
    assert_eq!(html(&markdown), source);
    let blocks = rich_message(&markdown)["blocks"]
        .as_array()
        .map_or(0, Vec::len);
    assert_eq!(blocks, 4000);
}

#[test]
fn long_code_blocks_keep_every_line() {
    let body: Vec<String> = (0..2000)
        .map(|index| format!("let value_{index} = {index};"))
        .collect();
    let code = body.join("\n");
    let source = md(&format!("```rust\n{code}\n```"));
    assert_eq!(plain(&source), format!("```rust\n{code}\n```"));
    assert_eq!(
        rich_message(&source)["blocks"][0]["text"].as_str(),
        Some(code.as_str())
    );
}

#[test]
fn rich_blocks_match_the_verified_rasagram_shapes() {
    assert_eq!(
        rich_message(&md("Example")),
        json!({"blocks": [{"type": "paragraph", "text": "Example"}]})
    );
    assert_eq!(
        rich_message(&md("## Implementation complete")),
        json!({"blocks": [{"type": "heading", "text": "Implementation complete", "size": 2}]})
    );
    assert_eq!(
        rich_message(&md("```rust\nfn main() {}\n```")),
        json!({"blocks": [{"type": "pre", "text": "fn main() {}", "language": "rust"}]})
    );
    assert_eq!(
        rich_message(&md("- Parent\n  - Child")),
        json!({"blocks": [{"type": "list", "items": [{"blocks": [
            {"type": "paragraph", "text": "Parent"},
            {"type": "list", "items": [{"blocks": [{"type": "paragraph", "text": "Child"}]}]},
        ]}]}]})
    );
}
mod segmentation {
    use std::ops::Range;

    use super::{html, md, plain, rich_message};
    use crate::adapters::telegram::render::{
        Form, Payload,
        document::parse,
        plan, rich, text,
        units::{assemble, flatten},
    };

    /// Packs a whole notification in one form, as delivery does when nothing is refused.
    /// Every message is checked against its budget as it is produced.
    fn drain(source: &str, form: Form) -> Vec<(Range<usize>, Payload)> {
        let plan = plan(&md(source));
        let mut next = 0;
        let mut messages = Vec::new();
        while next < plan.unit_count() {
            let chunk = plan
                .chunk(next, form)
                .expect("every unit fits every form alone");
            assert_eq!(chunk.units.start, next, "messages must follow each other");
            assert!(chunk.payload.shows(), "a message must show some text");
            assert!(chunk.units.end > next, "a message must make progress");
            next = chunk.units.end;
            messages.push((chunk.units, chunk.payload));
        }
        for (_, payload) in &messages {
            assert_within_budget(payload);
        }
        messages
    }

    fn assert_within_budget(payload: &Payload) {
        match payload {
            Payload::Rich(value) => {
                let bytes = serde_json::to_vec(value).expect("rich encodes");
                assert!(
                    bytes.len() <= 32_768,
                    "rich message is {} bytes",
                    bytes.len()
                );
                assert!(
                    objects(value) <= 500,
                    "rich message has {} objects",
                    objects(value)
                );
            }
            Payload::Html(body) | Payload::Plain(body) => {
                assert!(body.len() <= 4096, "text message is {} bytes", body.len());
            }
        }
    }

    fn objects(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::Object(map) => 1 + map.values().map(objects).sum::<usize>(),
            serde_json::Value::Array(items) => items.iter().map(objects).sum(),
            _ => 0,
        }
    }

    fn text_of(payload: &Payload) -> &str {
        match payload {
            Payload::Html(body) | Payload::Plain(body) => body.as_str(),
            Payload::Rich(_) => panic!("a rich message has no text to compare here"),
        }
    }

    fn count_char(messages: &[(Range<usize>, Payload)], letter: char) -> usize {
        messages
            .iter()
            .map(|(_, payload)| text_of(payload).chars().filter(|c| *c == letter).count())
            .sum()
    }

    #[test]
    fn a_ten_kib_paragraph_is_one_rich_message() {
        let source = "lorem ipsum dolor sit amet ".repeat(400);
        let messages = drain(&source, Form::Rich);
        assert_eq!(messages.len(), 1);
        assert!(matches!(messages[0].1, Payload::Rich(_)));
    }

    #[test]
    fn the_same_paragraph_splits_across_html_and_plain_messages_without_loss() {
        let source = "lorem ipsum dolor sit amet ".repeat(400);
        for form in [Form::Html, Form::Plain] {
            let messages = drain(&source, form);
            assert!(
                messages.len() >= 3,
                "{form:?}: got {} messages",
                messages.len()
            );
            let words: Vec<&str> = messages
                .iter()
                .flat_map(|(_, payload)| text_of(payload).split_whitespace())
                .collect();
            assert_eq!(words, source.split_whitespace().collect::<Vec<_>>());
        }
    }

    #[test]
    fn a_word_over_32_kib_is_delivered_without_loss() {
        // Three bytes per character: 36,000 bytes in one word, cut only between characters.
        let source = format!("{} end", "ab€".repeat(12_000));
        let rich = drain(&source, Form::Rich);
        assert!(
            rich.len() >= 2,
            "a word over 32 KiB needs several rich messages"
        );
        for form in [Form::Html, Form::Plain] {
            let joined: String = drain(&source, form)
                .iter()
                .map(|(_, payload)| text_of(payload))
                .collect();
            assert_eq!(joined, source, "{form:?} lost or changed text");
        }
    }

    #[test]
    fn an_oversized_code_line_is_delivered_unmodified() {
        let source = format!("```\n{}\n```", "y".repeat(9_000));
        let messages = drain(&source, Form::Plain);
        assert!(messages.len() > 1);
        assert_eq!(count_char(&messages, 'y'), 9_000);
        for (_, payload) in &messages {
            assert!(
                text_of(payload).chars().all(|c| "`\ny".contains(c)),
                "only the fence, line breaks and the code may appear"
            );
        }
    }

    #[test]
    fn oversized_list_items_and_table_cells_are_not_refused() {
        let list = format!("- {}\n- short\n", "w ".repeat(3_000));
        assert_eq!(count_char(&drain(&list, Form::Plain), 'w'), 3_000);

        let table = format!(
            "| head | other |\n| - | - |\n| {} | 1 |\n",
            "c ".repeat(3_000)
        );
        assert_eq!(count_char(&drain(&table, Form::Html), 'c'), 3_000);
    }

    #[test]
    fn a_notification_needing_more_than_64_plain_messages_is_planned() {
        let source: String = (0..12_000)
            .map(|i| format!("paragraph {i} with some words\n\n"))
            .collect();
        let messages = drain(&source, Form::Plain);
        assert!(messages.len() > 64, "got {} messages", messages.len());
        let paragraphs = messages
            .iter()
            .flat_map(|(_, payload)| text_of(payload).split_whitespace())
            .filter(|word| *word == "paragraph")
            .count();
        assert_eq!(paragraphs, 12_000);
    }

    #[test]
    fn adjacent_fragments_of_a_paragraph_rejoin_without_a_break() {
        let source = format!("{}\n\nnext paragraph", "alpha ".repeat(2_000));
        let messages = drain(&source, Form::Html);
        assert!(messages.len() >= 2);
        for (_, payload) in &messages {
            let body = text_of(payload);
            if !body.contains("next") {
                assert!(
                    !body.contains("\n\n"),
                    "a message split a paragraph: {body:?}"
                );
            }
        }
    }

    #[test]
    fn rich_structure_limits_count_nested_blocks_and_list_items() {
        let source: String = (0..300)
            .map(|i| format!("- outer {i}\n  - inner {i}\n    - deep {i}\n"))
            .collect();
        // Every message is checked against the object limit inside `drain`.
        let messages = drain(&source, Form::Rich);
        assert!(messages.len() > 1, "nested items must not fit one message");
    }

    #[test]
    fn every_payload_is_within_its_budget_for_hard_content() {
        let deep = format!("{}deep", "> ".repeat(40));
        let escapes = "\"&<>".repeat(3_000);
        let scripts = "é漢字😀 ".repeat(2_000);
        let nested_lists: String = (0..20)
            .map(|depth| format!("{}- level {depth}\n", "  ".repeat(depth)))
            .collect();
        let header: Vec<String> = (0..60).map(|i| format!("c{i}")).collect();
        let row: Vec<String> = (0..60).map(|i| format!("v{i}")).collect();
        let wide = format!(
            "| {} |\n| {} |\n| {} |\n",
            header.join(" | "),
            ["-"; 60].join(" | "),
            row.join(" | ")
        );
        let corpus = [
            deep,
            escapes,
            scripts,
            nested_lists,
            wide,
            "a".repeat(40_000),
        ];
        for source in &corpus {
            for form in [Form::Rich, Form::Html, Form::Plain] {
                drain(source, form);
            }
        }
    }

    #[test]
    fn a_fitting_document_is_one_message_equal_to_the_whole_render() {
        let source = "one *short* paragraph with [a link](https://example.com)\n\n- a\n- b";
        for (form, whole) in [
            (Form::Html, html(&md(source))),
            (Form::Plain, plain(&md(source))),
        ] {
            let messages = drain(source, form);
            assert_eq!(messages.len(), 1);
            assert_eq!(text_of(&messages[0].1), whole);
        }
        let messages = drain(source, Form::Rich);
        assert_eq!(messages.len(), 1);
        match &messages[0].1 {
            Payload::Rich(value) => assert_eq!(value, &rich_message(&md(source))),
            other => panic!("expected a rich message, got {other:?}"),
        }
    }

    #[test]
    fn ordered_numbers_are_each_shown_once_and_in_order_across_messages() {
        let source: String = (1..=400).map(|i| format!("{i}. item {i}\n")).collect();
        let messages = drain(&source, Form::Plain);
        assert!(messages.len() > 1);
        let numbers: Vec<u64> = messages
            .iter()
            .flat_map(|(_, payload)| text_of(payload).lines())
            .filter_map(|line| line.split_once(". ")?.0.parse::<u64>().ok())
            .collect();
        assert_eq!(numbers, (1..=400).collect::<Vec<u64>>());
    }

    #[test]
    fn a_list_item_longer_than_a_message_keeps_its_number_and_the_next_item_follows() {
        let source = format!("1. {}\n2. second\n", "w ".repeat(5_000));
        let messages = drain(&source, Form::Plain);
        assert!(messages.len() > 1);
        for (_, payload) in &messages {
            assert!(
                text_of(payload).lines().all(|line| line.starts_with("1. ")
                    || line.starts_with("2. ")
                    || line.starts_with("  ")
                    || line.is_empty()),
                "every line keeps a number or continues an item"
            );
        }
        let last = text_of(&messages.last().expect("at least one message").1);
        assert!(last.lines().any(|line| line == "2. second"), "{last:?}");
    }

    #[test]
    fn a_long_table_shows_its_head_once_per_message_and_every_row_once() {
        let mut source = String::from("| a | b |\n| - | - |\n");
        for i in 0..400 {
            source.push_str(&format!("| row {i} | value {i} |\n"));
        }
        let messages = drain(&source, Form::Html);
        assert!(messages.len() > 1);
        for (_, payload) in &messages {
            // The rule under the head is the only line with a joint in it.
            assert_eq!(text_of(payload).matches("-+-").count(), 1);
        }
        let rows: usize = messages
            .iter()
            .map(|(_, payload)| text_of(payload).matches("row ").count())
            .sum();
        assert_eq!(rows, 400);
    }

    #[test]
    fn a_long_code_block_names_its_language_once_per_message_and_keeps_every_line() {
        let lines: Vec<String> = (0..600).map(|i| format!("let x{i} = {i};")).collect();
        let source = format!("```rust\n{}\n```", lines.join("\n"));
        let messages = drain(&source, Form::Html);
        assert!(messages.len() > 1);
        let mut kept = Vec::new();
        for (_, payload) in &messages {
            let body = text_of(payload);
            assert_eq!(body.matches("language-rust").count(), 1);
            kept.extend(
                body.lines()
                    .filter(|line| line.starts_with("let x"))
                    .map(str::to_owned),
            );
        }
        assert_eq!(kept, lines);
    }

    #[test]
    fn units_rebuild_the_document_the_parser_produces() {
        let source = "# Title\n\nIntro with *emphasis*, `code` and [a link](https://example.com).\n\n- first\n- second\n  continued\n  - nested\n\n> quoted\n>\n> ```rust\n> let x = 1;\n> ```\n\n| a | b |\n| - | - |\n| 1 | 2 |\n\n3. three\n4. four\n\n---\n\nend";
        let rebuilt = assemble(&flatten(parse(source), source));
        assert_eq!(text::html(&rebuilt), text::html(&parse(source)));
        assert_eq!(text::plain(&rebuilt), text::plain(&parse(source)));
        assert_eq!(rich::message(&rebuilt), rich::message(&parse(source)));
    }

    #[test]
    fn a_message_of_only_empty_quotes_still_has_units() {
        // Past the depth limit the innermost empty quote used to vanish, leaving nothing to send.
        let plan = plan(&md(&">".repeat(20)));
        assert!(plan.unit_count() > 0);
    }

    #[test]
    fn the_fingerprint_follows_the_content() {
        let same = plan(&md("abc def")).fingerprint();
        assert_eq!(same, plan(&md("abc def")).fingerprint());
        assert_ne!(same, plan(&md("abc deg")).fingerprint());
    }
}

#[test]
fn the_test_message_is_one_message_in_every_format_and_shows_each_construct() {
    use crate::notify::TEST_MARKDOWN;

    let source = md(TEST_MARKDOWN);
    let planned = plan(&source);
    for form in [Form::Rich, Form::Html, Form::Plain] {
        let chunk = planned.chunk(0, form).expect("the test message fits");
        assert_eq!(chunk.units, 0..planned.unit_count(), "{form:?}");
    }
    let shown = html(&source);
    for construct in [
        "<b>bold</b>",
        "<i>italic</i>",
        "<code>inline code</code>",
        "language-rust",
        "<blockquote>",
        "Deeper item",
    ] {
        assert!(shown.contains(construct), "missing {construct}: {shown}");
    }
    assert!(plain(&source).contains("API  | ok"));
}

/// Every message of a notification in one form, joined as text. Each message is
/// planned as delivery plans it, so a unit that does not fit fails here.
fn all_text(source: &str, form: Form) -> String {
    let planned = plan(&md(source));
    let mut next = 0;
    let mut joined = String::new();
    while next < planned.unit_count() {
        let chunk = planned
            .chunk(next, form)
            .expect("every unit fits every form alone");
        assert!(chunk.units.end > next, "a message must make progress");
        next = chunk.units.end;
        match chunk.payload {
            Payload::Html(body) | Payload::Plain(body) => joined.push_str(&body),
            Payload::Rich(value) => joined.push_str(&value.to_string()),
        }
    }
    joined
}

fn without_spaces(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

#[test]
fn constructs_with_no_text_still_show_something_in_plain_text() {
    for source in [
        ">", "> >", "#", "## ", "> # ", "- \n- ", "```\n```", "|a|\n|-|",
    ] {
        assert!(
            !all_text(source, Form::Plain).trim().is_empty(),
            "{source:?}"
        );
    }
}

#[test]
fn blank_content_is_sent_as_a_marker_in_every_form() {
    // Each source shows no text in some form. Each is still offered in every
    // form, as one message, so no form is refused for it.
    for source in [">", "#", "```\n```", "- \n- ", "&nbsp;", "---"] {
        let planned = plan(&md(source));
        for form in [Form::Rich, Form::Html, Form::Plain] {
            let chunk = planned
                .chunk(0, form)
                .expect("a blank message is replaced, not refused");
            assert!(chunk.payload.shows(), "{source:?} in {form:?}");
            assert_eq!(
                chunk.units,
                0..planned.unit_count(),
                "{source:?} in {form:?}"
            );
        }
    }
}

#[test]
fn blank_code_lines_after_visible_text_keep_the_text() {
    let source = format!("visible\n\n```\n{}```", "\n".repeat(20_000));
    assert!(all_text(&source, Form::Html).contains("visible"));
    assert!(all_text(&source, Form::Plain).contains("visible"));
}

#[test]
fn an_empty_link_label_shows_its_destination() {
    let source = "[](https://example.com)";
    assert!(all_text(source, Form::Html).contains("https://example.com"));
    assert!(all_text(source, Form::Rich).contains("https://example.com"));
}

#[test]
fn a_ten_thousand_level_blockquote_is_shown_as_its_text_without_loss() {
    let source = format!("{} LEAF", ">".repeat(10_000));
    // Too deep to read as quotes, so the source is shown as written.
    assert_eq!(
        without_spaces(&all_text(&source, Form::Plain)),
        without_spaces(&source)
    );
    for form in [Form::Rich, Form::Html] {
        assert!(all_text(&source, form).contains("LEAF"), "{form:?}");
    }
}

#[test]
fn deep_lists_and_mixed_nesting_are_delivered_in_every_form() {
    let sources = [
        format!("{}LEAF", "- ".repeat(10_000)),
        format!("{}LEAF", "> - ".repeat(3_000)),
        format!("{}LEAF", "1. ".repeat(10_000)),
    ];
    for source in &sources {
        for form in [Form::Rich, Form::Html, Form::Plain] {
            assert!(all_text(source, form).contains("LEAF"), "{form:?}");
        }
    }
}

#[test]
fn long_runs_of_emphasis_and_image_markers_keep_their_content() {
    let emphasis = format!("{}LEAF{}", "*".repeat(10_000), "*".repeat(10_000));
    let images = format!("{}LEAF{}", "![".repeat(3_000), "](a)".repeat(3_000));
    for source in [&emphasis, &images] {
        for form in [Form::Rich, Form::Html, Form::Plain] {
            assert!(all_text(source, form).contains("LEAF"), "{form:?}");
        }
    }
}

#[test]
fn quotes_nested_past_the_structure_limit_keep_their_text() {
    // Deeper than the 16 levels kept as structure, but within the parser's limit.
    let source = format!("{}deep text", "> ".repeat(40));
    for form in [Form::Rich, Form::Html, Form::Plain] {
        assert!(all_text(&source, form).contains("deep text"), "{form:?}");
    }
}
