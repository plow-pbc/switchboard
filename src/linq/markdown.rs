//! Markdown in a sent message, as iMessage formatting: the text without the
//! markers of bold, italic, strikethrough and headings, and Linq
//! `text_decorations` that style what they marked. Everything else (lists,
//! links, code, quotes, tables) is sent as written.

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag};
use serde_json::{Value, json};

/// The most decorations Linq takes on one message.
const MAX_DECORATIONS: usize = 100;

/// A styled element whose end hasn't been read yet.
struct Open {
    style: &'static str,
    /// The whole element, markers included.
    range: Range<usize>,
    /// What it holds: from where its first inner event starts to the
    /// furthest any ends, once there is one.
    contents: Option<Range<usize>>,
}

/// `markdown` as plain text and its decorations, whose ranges count UTF-16
/// code units, as Linq's do.
pub fn format(markdown: &str) -> (String, Vec<Value>) {
    // Byte ranges of `markdown`: the markers to drop and the styled spans.
    let mut dropped: Vec<Range<usize>> = Vec::new();
    let mut styled: Vec<(Range<usize>, &str)> = Vec::new();
    let mut open: Vec<Open> = Vec::new();

    let parser = Parser::new_ext(markdown, Options::ENABLE_STRIKETHROUGH);
    for (event, range) in parser.into_offset_iter() {
        if !matches!(event, Event::End(_)) {
            for element in &mut open {
                let contents = element.contents.get_or_insert(range.clone());
                contents.end = contents.end.max(range.end);
            }
        }
        match event {
            Event::Start(tag) => {
                let style = match tag {
                    Tag::Strong | Tag::Heading { .. } => "bold",
                    Tag::Emphasis => "italic",
                    Tag::Strikethrough => "strikethrough",
                    _ => continue,
                };
                open.push(Open {
                    style,
                    range,
                    contents: None,
                });
            }
            Event::End(_) if open.last().is_some_and(|element| element.range == range) => {
                let Open {
                    style,
                    range,
                    contents,
                } = open.pop().expect("checked just above");
                let Some(contents) = contents else {
                    continue;
                };
                dropped.push(range.start..contents.start);
                // Only closing `*`, `_` or `~` go: a heading's line ending stays.
                if markdown[contents.end..range.end]
                    .chars()
                    .all(|c| "*_~".contains(c))
                {
                    dropped.push(contents.end..range.end);
                }
                styled.push((contents, style));
            }
            // `\*` arrives as the text `*`, just after the backslash.
            Event::Text(text)
                if markdown[..range.start].ends_with('\\')
                    && text.starts_with(|c: char| c.is_ascii_punctuation()) =>
            {
                dropped.push(range.start - 1..range.start);
            }
            _ => {}
        }
    }

    // `units[i]`: where byte `i` of `markdown` lands in `text`, in UTF-16.
    let mut text = String::new();
    let mut units = vec![0; markdown.len() + 1];
    let mut count = 0;
    for (i, c) in markdown.char_indices() {
        units[i] = count;
        if !dropped.iter().any(|range| range.contains(&i)) {
            text.push(c);
            count += c.len_utf16();
        }
    }
    units[markdown.len()] = count;

    let decorations = styled
        .into_iter()
        .map(|(range, style)| json!({"range": [units[range.start], units[range.end]], "style": style}))
        .take(MAX_DECORATIONS)
        .collect();
    (text, decorations)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::format;

    #[test]
    fn markdown_becomes_text_and_decorations() {
        let cases = [
            ("hello **world**", "hello world", json!([[6, 11, "bold"]])),
            (
                "*a* ~~b~~",
                "a b",
                json!([[0, 1, "italic"], [2, 3, "strikethrough"]]),
            ),
            ("## Summary\nnext", "Summary\nnext", json!([[0, 7, "bold"]])),
            ("👋 **hello**", "👋 hello", json!([[3, 8, "bold"]])),
            (
                "- 🔴 **CI failing** now",
                "- 🔴 CI failing now",
                json!([[5, 15, "bold"]]),
            ),
            (
                "See [**docs**](https://example.com)",
                "See [docs](https://example.com)",
                json!([[5, 9, "bold"]]),
            ),
            (
                "`**raw**` and **b**",
                "`**raw**` and b",
                json!([[14, 15, "bold"]]),
            ),
            ("```\n**x**\n```", "```\n**x**\n```", json!([])),
            (
                "***both***",
                "both",
                json!([[0, 4, "bold"], [0, 4, "italic"]]),
            ),
            (r"2 \* 3 = 6", "2 * 3 = 6", json!([])),
            (
                "Title\n===\n__b__ _i_",
                "Title\n===\nb i",
                json!([[0, 5, "bold"], [10, 11, "bold"], [12, 13, "italic"]]),
            ),
        ];
        for (markdown, text, decorations) in cases {
            let (formatted, got) = format(markdown);
            let got: Vec<Value> = got
                .iter()
                .map(|d| json!([d["range"][0], d["range"][1], d["style"]]))
                .collect();
            assert_eq!(
                (formatted.as_str(), json!(got)),
                (text, decorations),
                "{markdown}"
            );
        }
    }

    #[test]
    fn decorations_stop_at_linq_s_limit() {
        let (text, decorations) = format(&"**b** ".repeat(150));
        assert_eq!(text, "b ".repeat(150));
        assert_eq!(decorations.len(), 100);
        assert_eq!(decorations[99]["range"], json!([198, 199]));
    }
}
