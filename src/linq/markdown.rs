//! Markdown in a sent message, as iMessage formatting: the text without the
//! markers of bold, italic, strikethrough, headings and animations such as
//! `:shake[text]`, and Linq `text_decorations` for what they marked.
//! Everything else (lists, links, code, quotes, tables) is sent as written.

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag};
use serde_json::{Value, json};

/// The most decorations Linq takes on one message.
const MAX_DECORATIONS: usize = 100;

/// iMessage's text animations, written `:name[text]`.
const ANIMATIONS: [&str; 8] = [
    "big", "small", "shake", "nod", "explode", "ripple", "bloom", "jitter",
];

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
    // Byte ranges of `markdown`: the markers to drop, the styled and
    // animated spans, and code, where nothing is animated.
    let mut dropped: Vec<Range<usize>> = Vec::new();
    let mut styled: Vec<(Range<usize>, &str)> = Vec::new();
    let mut animated: Vec<(Range<usize>, &str)> = Vec::new();
    let mut code: Vec<Range<usize>> = Vec::new();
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
            Event::Code(_) | Event::Start(Tag::CodeBlock(_)) => code.push(range),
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

    // `:name[text]` on one line, outside code. pulldown-cmark splits it
    // across text events at the brackets, so it is found in the source.
    for (at, _) in markdown.match_indices(':') {
        let after = &markdown[at + 1..];
        let Some(name) = ANIMATIONS
            .into_iter()
            .find(|name| after.starts_with(&format!("{name}[")))
        else {
            continue;
        };
        let start = at + name.len() + 2;
        let Some(end) = markdown[start..].find([']', '\n']).map(|end| start + end) else {
            continue;
        };
        if &markdown[end..=end] == "]" && !code.iter().any(|code| code.contains(&at)) {
            dropped.extend([at..start, end..end + 1]);
            animated.push((start..end, name));
        }
    }
    // A style overlapping an animation is dropped: animated text is only animated.
    styled.retain(|(range, _)| {
        !animated
            .iter()
            .any(|(a, _)| range.start < a.end && a.start < range.end)
    });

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

    let range = |range: Range<usize>| [units[range.start], units[range.end]];
    let styled = styled
        .into_iter()
        .map(|(r, style)| json!({"range": range(r), "style": style}));
    let animated = animated
        .into_iter()
        .map(|(r, name)| json!({"range": range(r), "animation": name}));
    let decorations = styled.chain(animated).take(MAX_DECORATIONS).collect();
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
                ":shake[whoa!] and :nod[**ok**]",
                "whoa! and ok",
                json!([[0, 5, "shake"], [10, 12, "nod"]]),
            ),
            (
                "`:shake[raw]` :wave[x]",
                "`:shake[raw]` :wave[x]",
                json!([]),
            ),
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
                .map(|d| {
                    json!([
                        d["range"][0],
                        d["range"][1],
                        d.get("style").unwrap_or(&d["animation"])
                    ])
                })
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
