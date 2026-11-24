//! Math ranges use a separate parser configuration: ordinary Markdown keeps
//! its existing semantics. Only explicitly closed dollar delimiters count.
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Formula {
    pub source: Range<usize>,
    pub body: Range<usize>,
    pub display: bool,
}

pub fn formulas(text: &str) -> Vec<Formula> {
    if !text.contains('$') {
        return Vec::new();
    }
    let mut out = display_formulas(text);
    let protected = masked(text, &out);
    if !protected.contains('$') {
        return out;
    }
    let mut suppressed = 0usize;
    for (event, range) in
        Parser::new_ext(&protected, crate::parser_options() | Options::ENABLE_MATH)
            .into_offset_iter()
    {
        match event {
            Event::Start(
                Tag::CodeBlock(_) | Tag::HtmlBlock | Tag::Image { .. } | Tag::Link { .. },
            ) => suppressed += 1,
            Event::End(TagEnd::CodeBlock | TagEnd::HtmlBlock | TagEnd::Image | TagEnd::Link) => {
                suppressed = suppressed.saturating_sub(1)
            }
            Event::InlineMath(_) if suppressed == 0 => {
                let token = &text[range.clone()];
                if token.len() <= 2
                    || !token.starts_with('$')
                    || !token.ends_with('$')
                    || token.starts_with("$$")
                {
                    continue;
                }
                let body = range.start + 1..range.end - 1;
                let content = &text[body.clone()];
                // Prices, whitespace and cross-line accidents stay literal.
                if content.trim().is_empty()
                    || content.starts_with(char::is_whitespace)
                    || content.ends_with(char::is_whitespace)
                    || content.contains('\n')
                {
                    continue;
                }
                out.push(Formula {
                    source: range,
                    body,
                    display: false,
                });
            }
            _ => {}
        }
    }
    out.sort_by_key(|m| m.source.start);
    out
}

/// Recognize complete display blocks before Markdown block parsing. TeX may
/// contain headings, blank lines, pipes or fence-looking text, so Markdown's
/// inline math events alone cannot establish these boundaries.
fn display_formulas(text: &str) -> Vec<Formula> {
    let mut lines = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        lines.push((offset, line.trim_end_matches(['\n', '\r'])));
        offset += line.len();
    }
    let protected: Vec<_> = if text.contains(['<', '`', '~']) {
        Parser::new_ext(text, crate::parser_options())
            .into_offset_iter()
            .filter_map(|(event, range)| {
                matches!(
                    event,
                    Event::Code(_) | Event::Start(Tag::CodeBlock(_) | Tag::HtmlBlock)
                )
                .then_some(range)
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut fence: Option<(u8, usize)> = None;
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(&(offset, line)) = lines.get(i) {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        i += 1;
        if indent >= 4 || trimmed.starts_with('\t') {
            continue;
        }
        let mark = trimmed.as_bytes().first().copied().unwrap_or(0);
        let count = trimmed.bytes().take_while(|b| *b == mark).count();
        if let Some((open, len)) = fence {
            if mark == open && count >= len && trimmed[count..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if matches!(mark, b'`' | b'~') && count >= 3 {
            fence = Some((mark, count));
            continue;
        }
        if !trimmed.starts_with("$$")
            || protected.iter().any(|range| {
                range.contains(&offset)
                    && !out
                        .iter()
                        .any(|m: &Formula| m.source.start < range.end && m.source.end > range.start)
            })
        {
            continue;
        }
        let start = offset + indent;
        let trimmed = trimmed.trim_end();
        if trimmed.len() > 4 && trimmed.ends_with("$$") {
            let end = start + trimmed.len();
            if !text[start + 2..end - 2].trim().is_empty() {
                out.push(Formula {
                    source: start..end,
                    body: start + 2..end - 2,
                    display: true,
                });
            }
        } else if trimmed == "$$"
            && let Some(close) = (i..lines.len()).find(|&j| lines[j].1.trim() == "$$")
        {
            let (end_offset, end_line) = lines[close];
            let end = end_offset + end_line.len() - end_line.trim_start().len() + 2;
            if !text[start + 2..end - 2].trim().is_empty() {
                out.push(Formula {
                    source: start..end,
                    body: start + 2..end - 2,
                    display: true,
                });
                i = close + 1;
            }
        }
    }
    out
}

/// Mask math before the ordinary row classifier so `*`, `_`, pipes and
/// headings inside a formula cannot change any neighbouring Markdown.
/// Byte lengths and newlines are preserved, including Unicode and CRLF.
pub fn masked(text: &str, formulas: &[Formula]) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for formula in formulas {
        for byte in &mut bytes[formula.source.clone()] {
            if !matches!(*byte, b'\n' | b'\r') {
                *byte = b'x';
            }
        }
    }
    String::from_utf8(bytes).expect("math boundaries are UTF-8 boundaries")
}

#[cfg(test)]
mod tests {
    use super::{formulas, masked};
    #[test]
    fn delimiters_code_currency_and_unclosed_math_are_isolated() {
        let text = "before $x_1^2$ after\n\n$$\n\\frac{α}{b} + |x|\n$$\n\n`$code$`\n\n```latex\n$$x$$\n```\n\nprice $5 and $10\n\n$$ unfinished\n\n# Heading\n";
        let math = formulas(text);
        assert_eq!(math.len(), 2, "{math:?}");
        assert_eq!(&text[math[0].body.clone()], "x_1^2");
        let mask = masked(text, &math);
        assert_eq!(mask.len(), text.len());
        assert_eq!(mask.matches('\n').count(), text.matches('\n').count());
        assert!(mask.ends_with("# Heading\n"));
    }
    #[test]
    fn ignores_links_images_escaped_dollars_and_plain_prices() {
        assert!(
            formulas(r"\$x\$ `$x$` [label $x$](https://e.test/$z$) ![alt $x$](a.png) prices $12.50 and $20.00")
                .is_empty()
        );
        assert!(formulas("$$\nnot closed\n\n# next").is_empty());
    }
    #[test]
    fn displays_stay_literal_in_multiline_code_and_html() {
        for text in [
            "``literal\n$$x$$\n`` after",
            "<div>\n$$x$$\n</div>",
            "    $$x$$",
            "~~~latex\n$$x$$\n~~~",
        ] {
            assert!(formulas(text).is_empty(), "{text:?}");
        }
        assert_eq!(formulas("$$2$$").len(), 1);
        assert_eq!(formulas("$2$").len(), 1);
        assert_eq!(formulas("$$\r\nα^2\r\n$$\r\n").len(), 1);
    }

    #[test]
    fn math_cannot_reclassify_neighbouring_markdown() {
        use crate::live::{RowKind, build_rows, project};
        let text = "# Heading\n\n$$\n# not a heading\n| not | a table |\n* underscore_a*\n$$\n\n- [ ] Task\n\n> [!note] Title\n> Body\n\n| A | B |\n| - | - |\n| x | y |\n";
        let rows = build_rows(text);
        assert_eq!(rows[0].kind, RowKind::Heading(1));
        for row in &rows[2..=6] {
            assert_eq!(row.kind, RowKind::Text);
        }
        assert!(rows[8].task().is_some());
        assert!(rows[10].callout.is_some());
        assert!(rows[14].table.is_some());
        assert_eq!(project(&rows[5], text, false).text, "* underscore_a*");
    }

    #[test]
    fn incremental_edits_keep_formula_ranges_and_match_full_parse() {
        use crate::live::{build_rows, rebuild_rows};
        let text = "prose before\n\n$x_1$ and **bold**\n\n$$\n\\frac{α}{b}\n$$\n\nafter\n";
        let rows = build_rows(text);
        for at in text.char_indices().map(|(i, _)| i) {
            for insert in ["z", "λ", "\n", "$", "*"] {
                let mut edited = text.to_string();
                edited.insert_str(at, insert);
                if let Some(rebuilt) = rebuild_rows(text, &rows, &edited) {
                    assert_eq!(rebuilt.rows, build_rows(&edited), "at {at}, {insert:?}");
                }
            }
        }
        let edited = text.replacen("prose", "new prose", 1);
        assert!(
            rebuild_rows(text, &rows, &edited).is_some(),
            "math elsewhere must preserve incremental prose editing"
        );
        let edited = text.replace("frac{α}", "frac{β}");
        assert!(
            rebuild_rows(text, &rows, &edited).is_some(),
            "closed formula bodies can be reparsed locally"
        );
    }
}
