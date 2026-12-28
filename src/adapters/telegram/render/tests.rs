//! Renderer tests. Expected output is written out in full, so a change in any
//! renderer shows up as an exact text difference.

use serde_json::json;

use super::{document::parse, rich, text};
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
    use super::{html, md, plain, rich_message};
    use crate::{
        adapters::telegram::render::{
            document::Block,
            segment::{forms, plan},
        },
        messaging::DeliveryError,
    };

    fn parts_of(source: &str) -> Vec<Vec<Block>> {
        let plan = plan(&md(source)).expect("the fixture fits in the part cap");
        (0..plan.part_count())
            .map(|index| plan.part(index).expect("index is in range").to_vec())
            .collect()
    }

    fn assert_within_budgets(part: &[Block]) {
        let forms = forms(part);
        assert!(forms.html.len() <= 4096, "html part is {} bytes", forms.html.len());
        assert!(forms.plain.len() <= 4096, "plain part is {} bytes", forms.plain.len());
        let rich = serde_json::to_vec(&forms.rich).expect("rich encodes");
        assert!(rich.len() <= 32_768, "rich part is {} bytes", rich.len());
    }

    #[test]
    fn a_paragraph_that_fits_stays_one_paragraph_in_every_form() {
        let source = "one *short* paragraph with [a link](https://example.com)";
        let plan = plan(&md(source)).expect("fits");
        assert_eq!(plan.part_count(), 1);
        let forms = forms(plan.part(0).expect("one part"));
        assert_eq!(forms.html, html(&md(source)));
        assert_eq!(forms.plain, plain(&md(source)));
        assert_eq!(forms.rich, rich_message(&md(source)));
    }

    #[test]
    fn a_long_paragraph_splits_into_parts_that_fit_and_lose_no_words() {
        let source: String = (0..2000).map(|i| format!("word{i} ")).collect();
        let parts = parts_of(&source);
        assert!(parts.len() > 3, "expected several parts, got {}", parts.len());
        let mut words = Vec::new();
        for part in &parts {
            assert_within_budgets(part);
            words.extend(forms(part).plain.split_whitespace().map(str::to_owned));
        }
        let expected: Vec<String> = source.split_whitespace().map(str::to_owned).collect();
        assert_eq!(words, expected);
    }

    #[test]
    fn formatting_inside_a_split_paragraph_is_kept_in_every_part() {
        let source = "**bold** ".repeat(800);
        let parts = parts_of(&source);
        assert!(parts.len() > 1);
        let kept: usize = parts
            .iter()
            .map(|part| forms(part).html.matches("bold").count())
            .sum();
        assert_eq!(kept, 800);
        assert_eq!(kept, html(&md(&source)).matches("bold").count());
    }

    #[test]
    fn long_code_keeps_its_language_on_every_part_and_its_text_whole() {
        let body = "let x = 1;\n".repeat(600);
        let parts = parts_of(&format!("```rust\n{body}```\n"));
        assert!(parts.len() > 1);
        let mut text = String::new();
        for part in &parts {
            assert_within_budgets(part);
            match part.as_slice() {
                [Block::Code { language: Some(language), text: piece }] => {
                    assert_eq!(language, "rust");
                    text.push_str(piece);
                }
                other => panic!("expected one code block, got {other:?}"),
            }
        }
        assert_eq!(text, body);
    }

    #[test]
    fn a_long_language_is_shown_as_text_and_not_placed_in_the_code() {
        let language = "x".repeat(100);
        let parts = parts_of(&format!("```{language}\nprint(1)\n```\n"));
        assert_eq!(parts.len(), 1);
        assert!(matches!(
            parts[0].as_slice(),
            [Block::Paragraph(_), Block::Code { language: None, .. }]
        ));
    }

    #[test]
    fn a_long_table_repeats_its_head_on_every_part() {
        let mut source = String::from("| a | b |\n| - | - |\n");
        for i in 0..300 {
            source.push_str(&format!("| row {i} | value {i} |\n"));
        }
        let parts = parts_of(&source);
        assert!(parts.len() > 1);
        let Block::Table(first) = &parts[0][0] else {
            panic!("expected a table, got {:?}", parts[0]);
        };
        let mut rows = 0;
        for part in &parts {
            assert_within_budgets(part);
            let [Block::Table(table)] = part.as_slice() else {
                panic!("expected one table per part");
            };
            assert_eq!(table.head, first.head);
            rows += table.body.len();
        }
        assert_eq!(rows, 300);
    }

    #[test]
    fn a_long_ordered_list_keeps_its_numbers_across_parts() {
        let source: String = (1..=400).map(|i| format!("{i}. item {i}\n")).collect();
        let parts = parts_of(&source);
        assert!(parts.len() > 1);
        let mut seen = 0_u64;
        for part in &parts {
            assert_within_budgets(part);
            let [Block::List { start, items }] = part.as_slice() else {
                panic!("expected one list per part");
            };
            assert_eq!(*start, Some(seen + 1));
            seen += items.len() as u64;
        }
        assert_eq!(seen, 400);
    }

    #[test]
    fn a_long_quote_splits_into_quotes_that_keep_their_words() {
        let source = format!("> {}", "word ".repeat(1500));
        let parts = parts_of(&source);
        assert!(parts.len() > 1);
        let mut words = Vec::new();
        for part in &parts {
            assert_within_budgets(part);
            assert!(matches!(part.as_slice(), [Block::Quote(_)]));
            words.extend(
                forms(part)
                    .plain
                    .split_whitespace()
                    .filter(|word| *word != ">")
                    .map(str::to_owned),
            );
        }
        assert_eq!(words.len(), 1500);
    }

    #[test]
    fn a_word_longer_than_a_part_is_refused_not_cut() {
        let result = plan(&md(&"x".repeat(5000)));
        assert!(matches!(result, Err(DeliveryError::Rejected { .. })));
    }

    #[test]
    fn a_message_needing_more_parts_than_the_cap_is_refused() {
        let source: String = (0..100).map(|_| format!("{}\n\n", "y".repeat(3000))).collect();
        assert!(matches!(plan(&md(&source)), Err(DeliveryError::Rejected { .. })));
    }

    #[test]
    fn the_fingerprint_follows_the_content_and_the_cut() {
        let same = plan(&md("abc def")).expect("fits").fingerprint();
        assert_eq!(same, plan(&md("abc def")).expect("fits").fingerprint());
        assert_ne!(same, plan(&md("abc deg")).expect("fits").fingerprint());
    }
}
