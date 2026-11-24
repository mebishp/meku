//! Live-preview model for the single-surface editor. Pure text logic, no GPUI.
//!
//! The document is one [`Row`] per source line. Each row can be projected to
//! display text in two modes:
//!
//! - **reveal** (the caret's row): every source byte is shown, markup dimmed.
//! - **hidden** (every other row): markup disappears, headings and quotes keep
//!   only their content, list bullets become `•`/`◦`/`▪` by nesting level,
//!   task boxes disappear (the editor draws a checkbox control for them).
//!
//! [`Display`] keeps an exact source <-> display mapping in both modes, so the
//! caret and pointer land on the same character the user sees.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use meku_table::Align;

use pulldown_cmark::{Event, Parser, Tag, TagEnd};

use crate::{InlineStyle, parser_options};

/// Structural class of a source line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Blank,
    Text,
    Heading(u8),
    Quote,
    Item,
    /// Fence delimiters and fenced code lines: always shown raw.
    Code,
    /// Pipe-table lines: always shown raw.
    Table,
    /// Thematic break (`---`, `***`, `___`).
    Rule,
}

/// A source line that is exactly one image: `![alt](target)` after optional
/// leading whitespace. The target may be `<wrapped in angle brackets>` (for
/// spaces) and may carry a `"title"`; it is returned without either, and
/// otherwise verbatim (`http(s)`, `data:`, relative paths, `%20` escapes).
pub fn standalone_image(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start_matches(' ').trim_end();
    let bang = trimmed.strip_prefix("![")?;
    let alt_end = bang.find(']')?;
    let target = bang[alt_end + 1..].trim_start();
    let target = target.strip_prefix('(')?;
    let target = target.strip_suffix(')')?.trim();
    if target.is_empty() || target.contains('\n') {
        return None;
    }
    let target = if let Some(rest) = target.strip_prefix('<') {
        &rest[..rest.find('>')?]
    } else {
        // `path "title"` / `path 'title'`: the title is not part of the path.
        match target.find(" \"").or_else(|| target.find(" '")) {
            Some(i) => target[..i].trim_end(),
            None => target,
        }
    };
    (!target.is_empty()).then_some((&bang[..alt_end], target))
}

/// One image on an image-only line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    /// Byte range of the whole token (`![..](..)` / `![[..]]`) within the line.
    pub range: Range<usize>,
    pub alt: String,
    /// Path / URL / vault file name, without title or size suffix.
    pub target: String,
    /// `![[name]]` embed rather than `![alt](path)`.
    pub wiki: bool,
    /// Explicit display width from `|320` (or `|320x200`).
    pub width: Option<u32>,
}

const IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "avif", "tiff",
];

/// A line made of nothing but images — `![alt](path)` and/or Obsidian
/// `![[file.png|300]]` embeds, separated by spaces — as its tokens. Wiki
/// embeds only count when they name an image file (`![[note]]` is not one).
pub fn image_line(line: &str) -> Option<Vec<ImageRef>> {
    let mut out = Vec::new();
    let mut at = 0;
    let bytes = line.as_bytes();
    while at < line.len() {
        if bytes[at] == b' ' || bytes[at] == b'\t' {
            at += 1;
            continue;
        }
        let rest = &line[at..];
        let token = if let Some(inner) = rest.strip_prefix("![[") {
            let close = inner.find("]]")?;
            let body = &inner[..close];
            let (name, size) = match body.split_once('|') {
                Some((n, sz)) => (n.trim(), Some(sz.trim())),
                None => (body.trim(), None),
            };
            // `name#heading` / `name^block` are note links; images have none.
            let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
            if name.is_empty() || !IMAGE_EXTS.contains(&ext.as_str()) {
                return None;
            }
            let width = size
                .and_then(|sz| sz.split('x').next())
                .and_then(|w| w.parse().ok())
                .filter(|w| *w > 0);
            (
                3 + close + 2,
                ImageRef {
                    range: at..at + 3 + close + 2,
                    alt: String::new(),
                    target: name.to_string(),
                    wiki: true,
                    width,
                },
            )
        } else if rest.starts_with("![") {
            // Find the end of `![alt](target)`: the `)` closing the target.
            let alt_end = rest.find("](")?;
            let after = &rest[alt_end + 2..];
            let close = if let Some(angle) = after.strip_prefix('<') {
                // `<path with spaces>` then optionally a title, then `)`.
                let gt = angle.find('>')?;
                1 + gt + 1 + angle[gt + 1..].find(')')?
            } else {
                after.find(')')?
            };
            let token = &rest[..alt_end + 2 + close + 1];
            let (alt, target) = standalone_image(token)?;
            let (caption, width) = alt_and_width(alt);
            (
                token.len(),
                ImageRef {
                    range: at..at + token.len(),
                    alt: caption.to_string(),
                    target: target.to_string(),
                    wiki: false,
                    width,
                },
            )
        } else {
            return None;
        };
        at += token.0;
        out.push(token.1);
    }
    (!out.is_empty()).then_some(out)
}

/// Split an image alt text into its caption and an optional width hint
/// (`![photo|320](x.png)` → `("photo", Some(320))`, Obsidian style).
pub fn alt_and_width(alt: &str) -> (&str, Option<u32>) {
    match alt.rsplit_once('|') {
        Some((caption, w)) => match w.trim().parse::<u32>() {
            Ok(w) if w > 0 => (caption.trim(), Some(w)),
            _ => (alt.trim(), None),
        },
        None => (alt.trim(), None),
    }
}

/// What a byte range is, beyond its inline style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Plain,
    /// Leading indentation of a line (list nesting shows through it).
    Lead,
    /// Unordered list marker including its trailing space (`- `).
    Bullet,
    /// Ordered list marker including its trailing space (`1. `). Stays visible.
    Ordered,
    /// Task checkbox including its trailing space (`[ ] `, `[x] `).
    Task(bool),
}

/// A contiguous run of source bytes on one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub src: Range<usize>,
    pub style: InlineStyle,
    /// Markup (syntax characters) as opposed to content.
    pub markup: bool,
    pub role: Role,
}

impl Row {
    /// The task checkbox of this row: its checked state and the bytes of
    /// `[ ] ` / `[x] ` (trailing space included).
    pub fn task(&self) -> Option<(bool, Range<usize>)> {
        self.runs.iter().find_map(|run| match run.role {
            Role::Task(checked) => Some((checked, run.src.clone())),
            _ => None,
        })
    }
}

/// Part a table line plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableRole {
    Header,
    /// The `|---|---|` line.
    Delimiter,
    Body,
}

/// Visual family of a callout (`> [!note]`, `> [!warning]`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalloutKind {
    Note,
    Info,
    Tip,
    Success,
    Question,
    Warning,
    Danger,
    Bug,
    Example,
    Quote,
}

impl CalloutKind {
    /// Kind for a callout tag name (`note`, `TIP`, `caution`, ...).
    pub fn from_tag(tag: &str) -> Option<Self> {
        Some(match tag.to_ascii_lowercase().as_str() {
            "note" | "abstract" | "summary" | "tldr" | "seealso" => Self::Note,
            "info" | "todo" => Self::Info,
            "tip" | "hint" | "important" => Self::Tip,
            "success" | "check" | "done" => Self::Success,
            "question" | "help" | "faq" => Self::Question,
            "warning" | "caution" | "attention" => Self::Warning,
            "danger" | "error" | "failure" | "fail" | "missing" => Self::Danger,
            "bug" => Self::Bug,
            "example" => Self::Example,
            "quote" | "cite" => Self::Quote,
            _ => return None,
        })
    }

    /// Title shown when the callout line has none.
    pub fn default_title(self) -> &'static str {
        match self {
            Self::Note => "Note",
            Self::Info => "Info",
            Self::Tip => "Tip",
            Self::Success => "Success",
            Self::Question => "Question",
            Self::Warning => "Warning",
            Self::Danger => "Danger",
            Self::Bug => "Bug",
            Self::Example => "Example",
            Self::Quote => "Quote",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalloutRole {
    /// The `> [!type] Title` line.
    Title,
    Body,
}

/// A ``` / ~~~ delimiter line of a fenced code block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fence {
    /// `true` for the opening line, `false` for the closing one.
    pub open: bool,
    /// Info string of an opening line (`rust`, `py`, ...), empty if none.
    pub lang: String,
}

/// A quote line that belongs to a callout block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalloutRow {
    pub kind: CalloutKind,
    pub role: CalloutRole,
    /// First / last line of the block (for rounding and padding).
    pub first: bool,
    pub last: bool,
}

/// `[!type]` (+ optional fold marker and spaces) at the start of `rest`:
/// returns the bytes to hide and the kind.
fn callout_tag(rest: &str) -> Option<(usize, CalloutKind)> {
    let inner = rest.strip_prefix("[!")?;
    let close = inner.find(']')?;
    let kind = CalloutKind::from_tag(&inner[..close])?;
    let mut len = 2 + close + 1;
    if matches!(rest.as_bytes().get(len), Some(b'+' | b'-')) {
        len += 1;
    }
    len += rest[len..].len() - rest[len..].trim_start_matches(' ').len();
    Some((len, kind))
}

/// A line that belongs to a GFM pipe table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRow {
    /// Row index of the table's header line (identifies the table).
    pub start: usize,
    pub role: TableRole,
    /// Column alignments from the delimiter row (shared by the whole table).
    pub aligns: Rc<Vec<Align>>,
    /// Trimmed content of each cell, as absolute source ranges.
    pub cells: Vec<Range<usize>>,
}

/// One source line and its classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Byte range of the line content, excluding the `\n` terminator.
    pub src: Range<usize>,
    pub kind: RowKind,
    /// Closed math touching this row, in document byte offsets.
    pub math: Vec<crate::math::Formula>,
    /// Number of `>` markers (0 when not quoted).
    pub quote_depth: u8,
    /// Nesting level of a list item, from its leading indentation (two spaces per level).
    pub list_depth: u8,
    /// Runs covering `src` exactly, in order.
    pub runs: Vec<Run>,
    /// Set for the lines of a pipe table.
    pub table: Option<TableRow>,
    /// Set for the lines of a callout block.
    pub callout: Option<CalloutRow>,
    /// Set on the delimiter lines of a fenced code block.
    pub fence: Option<Fence>,
}

/// One visible span of display text and the source it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispRun {
    pub range: Range<usize>,
    pub style: InlineStyle,
    pub markup: bool,
}

/// Maps a source range onto a display range. Hidden markup has an empty
/// `disp` range; replacements (bullets, checkboxes) have a glyph `disp` range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub src: Range<usize>,
    pub disp: Range<usize>,
}

/// A row projected for display in one mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Display {
    pub text: String,
    pub runs: Vec<DispRun>,
    pub pieces: Vec<Piece>,
    src_end: usize,
}

/// Inline content spans (text, code, html) with their combined style. Markup
/// is everything else. Sorted by start, non-overlapping.
pub fn content_spans(text: &str) -> Vec<(Range<usize>, InlineStyle)> {
    let mut out = Vec::new();
    let mut stack: Vec<u8> = Vec::new();
    let mut events = Parser::new_ext(text, parser_options())
        .into_offset_iter()
        .peekable();
    while let Some((event, mut range)) = events.next() {
        // The parser may split adjacent text at punctuation such as `_` in a URL.
        if matches!(event, Event::Text(_)) {
            while events
                .peek()
                .is_some_and(|(e, r)| matches!(e, Event::Text(_)) && r.start == range.end)
            {
                range.end = events.next().unwrap().1.end;
            }
        }
        match event {
            Event::Start(tag) => stack.push(match tag {
                Tag::Strong => InlineStyle::STRONG,
                Tag::Emphasis => InlineStyle::EMPHASIS,
                Tag::Strikethrough => InlineStyle::STRIKE,
                Tag::Link { .. } => InlineStyle::LINK,
                _ => 0,
            }),
            // pulldown-cmark emits balanced Start/End events.
            Event::End(
                TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link,
            )
            | Event::End(_) => {
                stack.pop();
            }
            Event::Text(_) | Event::Html(_) | Event::InlineHtml(_) | Event::Code(_) => {
                if range.is_empty() {
                    continue;
                }
                let bits = stack.iter().fold(0u8, |acc, b| acc | b);
                let style = style_from_bits(bits);
                if matches!(event, Event::Code(_)) {
                    // The span covers the backtick fences too; only the code
                    // between them is content, the ticks are markup.
                    let src = &text[range.clone()];
                    let ticks = src.bytes().take_while(|&b| b == b'`').count();
                    let inner = range.start + ticks..range.end.saturating_sub(ticks);
                    if inner.start < inner.end {
                        out.push((inner, style.with(InlineStyle::CODE)));
                    }
                    continue;
                }
                if matches!(event, Event::Text(_)) && !style.contains(InlineStyle::CODE) {
                    let mut at = range.start;
                    let urls = if style.contains(InlineStyle::LINK) {
                        Vec::new()
                    } else {
                        web_ranges(&text[range.clone()])
                    };
                    for url in urls {
                        let url = range.start + url.start..range.start + url.end;
                        split_highlights(text, at..url.start, style, &mut out);
                        out.push((url.clone(), style.with(InlineStyle::LINK)));
                        at = url.end;
                    }
                    split_highlights(text, at..range.end, style, &mut out);
                    continue;
                }
                out.push((range, style));
            }
            _ => {}
        }
    }
    out
}

/// Push `range` (a text span), carving out `==highlighted==` runs: the
/// words get the highlight style, the `==` markers stay markup.
fn split_highlights(
    text: &str,
    range: Range<usize>,
    style: InlineStyle,
    out: &mut Vec<(Range<usize>, InlineStyle)>,
) {
    let src = &text[range.clone()];
    // `scan` finds candidates; `seg` is where un-emitted plain text begins.
    let (mut scan, mut seg) = (0usize, 0usize);
    while let Some(open) = src[scan..].find("==").map(|i| i + scan) {
        let body_start = open + 2;
        let Some(close) = src[body_start..].find("==").map(|i| i + body_start) else {
            break;
        };
        let body = &src[body_start..close];
        let valid = !body.is_empty()
            && !body.starts_with(char::is_whitespace)
            && !body.ends_with(char::is_whitespace)
            && !body.starts_with('=');
        if !valid {
            // Not a highlight: keep looking after this `==`.
            scan = body_start;
            continue;
        }
        if seg < open {
            out.push((range.start + seg..range.start + open, style));
        }
        out.push((
            range.start + body_start..range.start + close,
            style.with(InlineStyle::HIGHLIGHT),
        ));
        seg = close + 2;
        scan = seg;
    }
    if seg < src.len() {
        out.push((range.start + seg..range.end, style));
    }
}

fn style_from_bits(bits: u8) -> InlineStyle {
    [
        InlineStyle::STRONG,
        InlineStyle::EMPHASIS,
        InlineStyle::STRIKE,
        InlineStyle::CODE,
        InlineStyle::LINK,
        InlineStyle::HIGHLIGHT,
    ]
    .into_iter()
    .filter(|flag| bits & flag != 0)
    .fold(InlineStyle::empty(), |style, flag| style.with(flag))
}

/// An inline link found on one source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRef {
    /// Byte range of the whole `[text](dest)` in the line.
    pub range: Range<usize>,
    pub target: String,
}

/// Web addresses in a plain text span. Keep balanced URL parentheses and
/// leave sentence punctuation outside the clickable range.
fn web_ranges(text: &str) -> Vec<Range<usize>> {
    if !text.contains("://") {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut offset = 0;
    for token in text.split_inclusive(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"')) {
        let token_len = token.len();
        let token =
            token.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'));
        let start = token.find("https://").or_else(|| token.find("http://"));
        if let Some(start) = start {
            let mut url = token[start..].trim_end_matches(['.', ',', ';', ':', '!', '?']);
            while url.ends_with(')') && url.matches(')').count() > url.matches('(').count() {
                url = &url[..url.len() - 1];
            }
            if url
                .split_once("://")
                .is_some_and(|(_, host)| !host.is_empty())
            {
                out.push(offset + start..offset + start + url.len());
            }
        }
        offset += token_len;
    }
    out
}

/// Resolve links against the entire document so reference definitions work.
pub fn links(text: &str) -> Vec<LinkRef> {
    let mut out = Vec::new();
    let mut suppressed = 0usize;
    let mut events = Parser::new_ext(text, parser_options())
        .into_offset_iter()
        .peekable();
    while let Some((event, mut range)) = events.next() {
        // The parser may split adjacent text at punctuation such as `_` in a URL.
        if matches!(event, Event::Text(_)) {
            while events
                .peek()
                .is_some_and(|(e, r)| matches!(e, Event::Text(_)) && r.start == range.end)
            {
                range.end = events.next().unwrap().1.end;
            }
        }
        match event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                if !dest_url.is_empty() {
                    out.push(LinkRef {
                        range,
                        target: dest_url.to_string(),
                    });
                }
                suppressed += 1;
            }
            Event::Start(Tag::CodeBlock(_) | Tag::Image { .. }) => suppressed += 1,
            Event::End(TagEnd::Link | TagEnd::CodeBlock | TagEnd::Image) => {
                suppressed = suppressed.saturating_sub(1)
            }
            Event::Text(_) if suppressed == 0 => {
                for r in web_ranges(&text[range.clone()]) {
                    let range = range.start + r.start..range.start + r.end;
                    out.push(LinkRef {
                        target: text[range.clone()].to_string(),
                        range,
                    });
                }
            }
            _ => {}
        }
    }
    out.sort_by_key(|l| l.range.start);
    out
}

/// Link at a source byte offset; code and image destinations aren't links.
pub fn link_at(text: &str, col: usize) -> Option<LinkRef> {
    links(text).into_iter().find(|l| l.range.contains(&col))
}

/// What a link destination points at, resolved against the note holding it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    /// `http(s)://`, `mailto:` — handed to the system.
    External(String),
    /// `#heading` inside the current note.
    Anchor(String),
    /// A path relative to the mekuto root (never escapes it), with an
    /// optional `#heading`.
    Path {
        rel: PathBuf,
        anchor: Option<String>,
    },
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Classify `dest` as written in the note at `note_rel` (root-relative).
/// `None` for empty destinations and paths that climb out of the root.
pub fn classify_link(dest: &str, note_rel: &Path) -> Option<LinkTarget> {
    let dest = dest.trim();
    if dest.is_empty() {
        return None;
    }
    let lower = dest.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        return Some(LinkTarget::External(dest.to_string()));
    }
    if let Some(anchor) = dest.strip_prefix('#') {
        return Some(LinkTarget::Anchor(percent_decode(anchor)));
    }
    if lower.contains("://") {
        return None; // unknown scheme: never guess
    }
    let (path, anchor) = match dest.split_once('#') {
        Some((p, a)) => (p, Some(percent_decode(a))),
        None => (dest, None),
    };
    let path = percent_decode(path);
    let mut parts: Vec<std::ffi::OsString> = if path.starts_with('/') {
        Vec::new()
    } else {
        note_rel
            .parent()
            .map(|d| d.iter().map(|c| c.to_os_string()).collect())
            .unwrap_or_default()
    };
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c.into()),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(LinkTarget::Path {
        rel: parts.iter().collect(),
        anchor,
    })
}

/// GitHub-style heading slug: lowercase, spaces to `-`, punctuation dropped.
pub fn heading_slug(title: &str) -> String {
    title
        .trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            c if c.is_alphanumeric() => Some(c),
            _ => None,
        })
        .collect()
}

/// A file stem for `title`: path separators and characters Windows/Linux
/// tools dislike are dropped, edges trimmed, length capped. `None` when
/// nothing usable is left.
pub fn title_to_stem(title: &str) -> Option<String> {
    let cleaned: String = title
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned: String = cleaned.chars().take(100).collect();
    let cleaned = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

/// Build one row per `\n`-separated line. An empty text yields one blank row.
pub fn build_rows(text: &str) -> Vec<Row> {
    build_math_window(text, &mut Vec::new())
}

fn build_math_window(text: &str, levels: &mut Vec<usize>) -> Vec<Row> {
    let math = crate::math::formulas(text);
    if math.is_empty() {
        return build_window(text, levels);
    }
    let mut rows = build_window(&crate::math::masked(text, &math), levels);
    for row in &mut rows {
        let lo = math.partition_point(|m| m.source.end <= row.src.start);
        let hi = lo + math[lo..].partition_point(|m| m.source.start <= row.src.end);
        row.math = math[lo..hi].to_vec();
    }
    rows
}

/// Rows for `text` given the list levels open before its first line; `levels`
/// ends as the levels open after its last.
fn build_window(text: &str, levels: &mut Vec<usize>) -> Vec<Row> {
    let spans = content_spans(text);
    let mut rows = Vec::new();
    let mut in_fence = false;
    let mut offset = 0usize;
    for line in text.split('\n') {
        let start = offset;
        let end = start + line.len();
        offset = end + 1;
        let mut row = classify(text, start..end, &mut in_fence, &spans);
        let indent = line.len() - line.trim_start().len();
        if row.kind == RowKind::Item {
            row.list_depth = nest_depth(levels, indent);
        } else {
            clear_levels(levels, row.kind, indent);
        }
        rows.push(row);
    }
    mark_tables(text, &mut rows);
    mark_callouts(&mut rows);
    rows
}

/// Blank lines keep a loose list going; flush-left prose, headings and the
/// like end it. Indented continuation lines belong to it.
fn clear_levels(levels: &mut Vec<usize>, kind: RowKind, indent: usize) {
    if kind != RowKind::Blank && indent == 0 {
        levels.clear();
    }
}

fn indent_of(text: &str, row: &Row) -> usize {
    let line = &text[row.src.clone()];
    line.len() - line.trim_start().len()
}

/// Replay finished `rows` (whose lines are in `text`) over `levels`. `None`
/// if a table row is met: its pre-table kind, which drove the levels, is gone.
fn replay_levels(levels: &mut Vec<usize>, text: &str, rows: &[Row]) -> Option<()> {
    for row in rows {
        if row.kind == RowKind::Table {
            return None;
        }
        let indent = indent_of(text, row);
        if row.kind == RowKind::Item {
            nest_depth(levels, indent);
        } else {
            clear_levels(levels, row.kind, indent);
        }
    }
    Some(())
}

fn shift_row(row: &mut Row, bytes: isize, rows: isize) {
    let by = |x: usize, d: isize| x.wrapping_add_signed(d);
    let range = |r: &mut Range<usize>| *r = by(r.start, bytes)..by(r.end, bytes);
    range(&mut row.src);
    for formula in &mut row.math {
        range(&mut formula.source);
        range(&mut formula.body);
    }
    for run in &mut row.runs {
        range(&mut run.src);
    }
    if let Some(table) = row.table.as_mut() {
        table.start = by(table.start, rows);
        table.cells.iter_mut().for_each(range);
    }
}

/// True when `text` has constructs whose meaning reaches across blank lines
/// (HTML blocks, link reference definitions): a block cannot be re-parsed
/// alone then.
fn parses_across_blocks(text: &str) -> bool {
    let bytes = text.as_bytes();
    memchr::memmem::find(bytes, b"]:").is_some()
        || memchr::memchr_iter(b'<', bytes).any(|i| {
            matches!(
                bytes.get(i + 1),
                Some(b'!' | b'?' | b's' | b'S' | b'p' | b'P' | b't' | b'T')
            )
        })
}

/// A window the incremental path leaves to a full rebuild: fences, and
/// indented lines that could be code or a list continuation by context.
fn window_is_context_dependent(window: &str) -> bool {
    window.contains("```")
        || window.contains("~~~")
        || window
            .split('\n')
            .any(|l| l.starts_with("    ") || l.starts_with('\t'))
}

/// True when every fence in `rows` (a prefix of a note) is closed exactly as
/// the markdown parser would close it, so the text after them starts outside
/// any code block. Lines are classified by their own fence rules; the parser
/// is stricter (a closing fence takes no info string), and they must agree.
fn fences_agree(text: &str, rows: &[Row]) -> bool {
    let mut open: Option<(char, usize)> = None;
    for row in rows.iter().filter(|r| r.fence.is_some()) {
        let line = &text[row.src.clone()];
        let trimmed = line.trim_start();
        if line.len() - trimmed.len() >= 4 {
            return false;
        }
        let mark = trimmed.chars().next().unwrap_or(' ');
        let len = trimmed.chars().take_while(|&c| c == mark).count();
        let rest = trimmed[len..].trim();
        match open {
            None => {
                if len < 3 || (mark == '`' && rest.contains('`')) {
                    return false;
                }
                open = Some((mark, len));
            }
            Some((m, n)) => {
                if mark != m || len < n || !rest.is_empty() {
                    return false;
                }
                open = None;
            }
        }
    }
    open.is_none()
}

/// The rows of a note after an edit, plus the rows that were re-parsed.
pub struct Rebuilt {
    pub rows: Vec<Row>,
    /// Rows in this range are new; the rest are the old rows, shifted.
    pub window: Range<usize>,
}

/// Rebuild the rows after `old_text` became `new_text` by re-parsing only the
/// blank-line separated block around the edit. Returns `None` whenever that
/// cannot be proven identical to [`build_rows`] (the caller rebuilds fully).
pub fn rebuild_rows(old_text: &str, old_rows: &[Row], new_text: &str) -> Option<Rebuilt> {
    let (ob, nb) = (old_text.as_bytes(), new_text.as_bytes());
    let mut p = ob.iter().zip(nb).take_while(|(a, b)| a == b).count();
    while !new_text.is_char_boundary(p) || !old_text.is_char_boundary(p) {
        p -= 1;
    }
    let max_suffix = ob.len().min(nb.len()) - p;
    let mut suffix = ob
        .iter()
        .rev()
        .zip(nb.iter().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    while !new_text.is_char_boundary(nb.len() - suffix)
        || !old_text.is_char_boundary(ob.len() - suffix)
    {
        suffix -= 1;
    }
    let q = ob.len() - suffix; // end of the edit in the old text
    let delta = nb.len() as isize - ob.len() as isize;

    let first = old_rows.partition_point(|r| r.src.end < p);
    let last = old_rows.partition_point(|r| r.src.end < q);
    if last >= old_rows.len() || old_rows.last()?.src.end != ob.len() {
        return None;
    }
    let a = old_rows[..first]
        .iter()
        .rposition(|r| r.kind == RowKind::Blank)
        .map_or(0, |i| i + 1);
    let b = old_rows[last + 1..]
        .iter()
        .position(|r| r.kind == RowKind::Blank)
        .map_or(old_rows.len(), |i| last + 1 + i);
    let old_start = old_rows[a].src.start;
    let old_end = old_rows[b - 1].src.end;
    let new_end = old_end.checked_add_signed(delta)?;
    let (old_window, new_window) = (
        old_text.get(old_start..old_end)?,
        new_text.get(old_start..new_end)?,
    );

    // Delimiter edits may pair with a distant dollar; body/prose edits keep
    // the existing block boundary. Never reparse only half a display block.
    let math_in_window = old_rows[a..b].iter().flat_map(|r| &r.math);
    if math_in_window
        .clone()
        .any(|m| m.source.start < old_start || m.source.end > old_end)
        || old_text[p..q].contains('$')
        || new_text[p..q.checked_add_signed(delta)?].contains('$')
        || (old_window.contains('$') && math_in_window.count() == 0)
    {
        return None;
    }

    if window_is_context_dependent(old_window)
        || window_is_context_dependent(new_window)
        || parses_across_blocks(old_text)
        || parses_across_blocks(new_text)
    {
        return None;
    }
    let flush = |w: &str| {
        w.split('\n')
            .find(|l| !l.trim().is_empty())
            .is_none_or(|l| !l.starts_with(char::is_whitespace))
    };
    if !flush(old_window) || !flush(new_window) || !fences_agree(old_text, &old_rows[..a]) {
        return None;
    }
    // The block after the window must not be one that an edit above could
    // turn into a list continuation (or back).
    if let Some(next) = old_rows[b..].iter().find(|r| r.kind != RowKind::Blank)
        && indent_of(old_text, next) > 0
    {
        return None;
    }

    let mut before = Vec::new();
    let clear = old_rows[..a].iter().rposition(|r| {
        r.kind != RowKind::Blank && r.kind != RowKind::Item && indent_of(old_text, r) == 0
    });
    replay_levels(
        &mut before,
        old_text,
        &old_rows[clear.map_or(0, |i| i + 1)..a],
    )?;
    let mut old_after = before.clone();
    replay_levels(&mut old_after, old_text, &old_rows[a..b])?;
    let mut levels = before;
    let mut fresh = build_math_window(new_window, &mut levels);
    if levels != old_after {
        return None;
    }
    fresh
        .iter_mut()
        .for_each(|r| shift_row(r, old_start as isize, a as isize));
    let row_delta = fresh.len() as isize - (b - a) as isize;

    let mut rows = Vec::with_capacity((old_rows.len() as isize + row_delta) as usize);
    rows.extend_from_slice(&old_rows[..a]);
    let window = a..a + fresh.len();
    rows.extend(fresh);
    let tail = rows.len();
    rows.extend_from_slice(&old_rows[b..]);
    rows[tail..]
        .iter_mut()
        .for_each(|r| shift_row(r, delta, row_delta));
    Some(Rebuilt { rows, window })
}

/// Quote lines right below a callout title join its block.
fn mark_callouts(rows: &mut [Row]) {
    let mut i = 0;
    while i < rows.len() {
        let Some(title) = rows[i].callout else {
            i += 1;
            continue;
        };
        let mut end = i + 1;
        while end < rows.len() && rows[end].kind == RowKind::Quote && rows[end].callout.is_none() {
            rows[end].callout = Some(CalloutRow {
                kind: title.kind,
                role: CalloutRole::Body,
                first: false,
                last: false,
            });
            end += 1;
        }
        if let Some(last) = rows[end - 1].callout.as_mut() {
            last.last = true;
        }
        i = end;
    }
}

/// Turn header + delimiter (+ body) line groups into table rows.
fn mark_tables(text: &str, rows: &mut [Row]) {
    let line = |r: &Row| &text[r.src.clone()];
    let is_text = |r: &Row| matches!(r.kind, RowKind::Text | RowKind::Item | RowKind::Quote);
    let mut i = 0;
    while i + 1 < rows.len() {
        let (head, delim) = (&rows[i], &rows[i + 1]);
        if is_text(head) && is_text(delim) && meku_table::starts_table(line(head), line(delim)) {
            let aligns = Rc::new(meku_table::parse_aligns(line(delim)));
            let mut end = i + 2;
            while end < rows.len() && is_text(&rows[end]) && line(&rows[end]).contains('|') {
                end += 1;
            }
            for (k, row) in rows[i..end].iter_mut().enumerate() {
                let src = row.src.clone();
                let cells = meku_table::split_cells(&text[src.clone()])
                    .into_iter()
                    .map(|r| src.start + r.start..src.start + r.end)
                    .collect();
                let role = match k {
                    0 => TableRole::Header,
                    1 => TableRole::Delimiter,
                    _ => TableRole::Body,
                };
                *row = raw_row(src, RowKind::Table);
                row.table = Some(TableRow {
                    start: i,
                    role,
                    aligns: aligns.clone(),
                    cells,
                });
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

/// Deepest list nesting shown (0-based): three levels, `•` `◦` `▪`.
pub const MAX_LIST_DEPTH: u8 = 2;

/// Nesting level of an item indented `indent` columns, given the indents of
/// the levels still open above it (updated). An item is one level deeper than
/// the nearest shallower open item, whatever the exact indent step was, so
/// 2-space bullets and 3-space ordered lists nest the same way.
pub fn nest_depth(levels: &mut Vec<usize>, indent: usize) -> u8 {
    while levels.last().is_some_and(|&top| top > indent) {
        levels.pop();
    }
    if levels.last().is_none_or(|&top| top < indent) {
        levels.push(indent);
    }
    (levels.len() - 1).min(usize::from(MAX_LIST_DEPTH)) as u8
}

fn classify(
    text: &str,
    src: Range<usize>,
    in_fence: &mut bool,
    spans: &[(Range<usize>, InlineStyle)],
) -> Row {
    let line = &text[src.clone()];
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        // An empty line inside a fence is still code, or the block would
        // split into two containers.
        if *in_fence {
            return raw_row(src, RowKind::Code);
        }
        return Row {
            src,
            kind: RowKind::Blank,
            math: Vec::new(),
            quote_depth: 0,
            list_depth: 0,
            runs: Vec::new(),
            table: None,
            callout: None,
            fence: None,
        };
    }
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        *in_fence = !*in_fence;
        let mut row = raw_row(src, RowKind::Code);
        let lang = trimmed
            .trim_start_matches(['`', '~'])
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string();
        row.fence = Some(Fence {
            open: *in_fence,
            lang: if *in_fence { lang } else { String::new() },
        });
        return row;
    }
    if *in_fence {
        return raw_row(src, RowKind::Code);
    }
    if is_rule(trimmed) {
        return raw_row(src, RowKind::Rule);
    }

    let lead_len = line.len() - trimmed.len();
    let lead = src.start..src.start + lead_len;
    let mut specials: Vec<(Range<usize>, Role)> = Vec::new();
    if lead_len > 0 {
        specials.push((lead.clone(), Role::Lead));
    }

    // Quote markers first, so `> - item` is a quoted list item.
    let mut p = src.start + lead_len;
    let mut quote_depth = 0u8;
    while text[p..src.end].starts_with('>') {
        quote_depth = quote_depth.saturating_add(1);
        p += 1;
        if text[p..src.end].starts_with(' ') {
            p += 1;
        }
    }

    let rest = &text[p..src.end];
    // A line of equals can be parsed as a setext underline, leaving no
    // content spans. We render source lines independently (including inside
    // callouts), so keep the symbols visible while they are being typed.
    if !rest.is_empty() && rest.trim_end().bytes().all(|b| b == b'=') {
        specials.push((p..src.end, Role::Plain));
    }
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    let heading = ((1..=6).contains(&hashes)
        && (rest.len() == hashes || rest.as_bytes()[hashes] == b' '))
        .then_some(hashes as u8);

    let mut kind = if let Some(level) = heading {
        RowKind::Heading(level)
    } else if quote_depth > 0 {
        RowKind::Quote
    } else {
        RowKind::Text
    };
    let mut list_depth = 0u8;

    let bullet = if heading.is_none() {
        bullet_len(rest)
    } else {
        None
    };
    if let Some((marker_len, ordered)) = bullet {
        kind = RowKind::Item;
        list_depth = (lead_len / 2).min(255) as u8;
        let marker = p..p + marker_len;
        if let Some((task_len, checked)) = task_len(&rest[marker_len..]) {
            // A task item shows its checkbox instead of a bullet; the bullet
            // bytes stay plain markup, so they hide off the caret row.
            let task = marker.end..marker.end + task_len;
            specials.push((task, Role::Task(checked)));
        } else {
            specials.push((marker, if ordered { Role::Ordered } else { Role::Bullet }));
        }
    }

    // A marker that is not (yet) a list marker stays literal text, though the
    // parser may already treat it as one and hide its bytes.
    if bullet.is_none()
        && heading.is_none()
        && let Some(len) = unfinished_marker_len(rest)
    {
        specials.push((p..p + len, Role::Plain));
    }

    // `> [!note] Title`: the tag is markup; the row opens a callout block.
    let mut callout = None;
    if kind == RowKind::Quote
        && let Some((len, ckind)) = callout_tag(rest)
    {
        specials.push((p..p + len, Role::Lead));
        callout = Some(CalloutRow {
            kind: ckind,
            role: CalloutRole::Title,
            first: true,
            last: false,
        });
    }

    // Trailing spaces are not content to the parser (a hard break), so it
    // would hide them, and a typed space would not show until the next letter.
    let line_end = src.start + line.trim_end_matches([' ', '\t']).len();
    let from = specials
        .iter()
        .map(|(r, _)| r.end)
        .fold(line_end, usize::max);
    if from < src.end {
        specials.push((from..src.end, Role::Plain));
    }
    let runs = make_runs(src.clone(), spans, &specials);
    Row {
        src,
        kind,
        math: Vec::new(),
        quote_depth,
        list_depth,
        runs,
        table: None,
        callout,
        fence: None,
    }
}

fn raw_row(src: Range<usize>, kind: RowKind) -> Row {
    let style = if kind == RowKind::Code {
        InlineStyle::empty().with(InlineStyle::CODE)
    } else {
        InlineStyle::empty()
    };
    let runs = if src.is_empty() {
        Vec::new()
    } else {
        vec![Run {
            src: src.clone(),
            style,
            markup: false,
            role: Role::Plain,
        }]
    };
    Row {
        src,
        kind,
        math: Vec::new(),
        quote_depth: 0,
        list_depth: 0,
        runs,
        table: None,
        callout: None,
        fence: None,
    }
}

fn is_rule(trimmed: &str) -> bool {
    let mut chars = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(first) = chars.next() else {
        return false;
    };
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    let mut count = 1;
    for c in chars {
        if c != first {
            return false;
        }
        count += 1;
    }
    count >= 3
}

/// Bytes of a list-looking marker that is not a bullet in Meku: `-`, `+`,
/// `1.` or `1)` still being typed (no space yet), and `*` markers, which are
/// emphasis rather than bullets.
fn unfinished_marker_len(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    match bytes.first()? {
        b'-' | b'+' => (bytes.len() == 1).then_some(1),
        b'*' => (bytes.len() == 1 || bytes[1] == b' ').then_some(bytes.len().min(2)),
        b'0'..=b'9' => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            (digits <= 9
                && matches!(bytes.get(digits), Some(b'.' | b')'))
                && bytes.len() == digits + 1)
                .then_some(digits + 1)
        }
        _ => None,
    }
}

/// Length of a *completed* list marker (including its following space) and
/// whether it is ordered. A marker still being typed (`-`, `1.`) stays plain
/// text until the space arrives, and `*` is never a bullet: it belongs to
/// emphasis.
fn bullet_len(rest: &str) -> Option<(usize, bool)> {
    let bytes = rest.as_bytes();
    match bytes.first()? {
        b'-' | b'+' => (bytes.get(1) == Some(&b' ')).then_some((2, false)),
        b'0'..=b'9' => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits > 9 || !matches!(bytes.get(digits), Some(b'.' | b')')) {
                return None;
            }
            (bytes.get(digits + 1) == Some(&b' ')).then_some((digits + 2, true))
        }
        _ => None,
    }
}

/// Length of a completed task checkbox (`[ ] `, with its following space)
/// and its checked state; `[ ]` without the space is still plain text.
fn task_len(after_marker: &str) -> Option<(usize, bool)> {
    let bytes = after_marker.as_bytes();
    if bytes.len() < 4 || bytes[0] != b'[' || bytes[2] != b']' || bytes[3] != b' ' {
        return None;
    }
    match bytes[1] {
        b' ' => Some((4, false)),
        b'x' | b'X' => Some((4, true)),
        _ => None,
    }
}

fn span_style_at(spans: &[(Range<usize>, InlineStyle)], at: usize) -> Option<InlineStyle> {
    let idx = spans.partition_point(|(r, _)| r.start <= at);
    let (range, style) = spans.get(idx.checked_sub(1)?)?;
    (at < range.end).then_some(*style)
}

/// Split `row` into runs: special ranges keep their role, content spans carry
/// their style, every other byte is markup.
fn make_runs(
    row: Range<usize>,
    spans: &[(Range<usize>, InlineStyle)],
    specials: &[(Range<usize>, Role)],
) -> Vec<Run> {
    if row.is_empty() {
        return Vec::new();
    }
    let mut cuts = vec![row.start, row.end];
    let first = spans.partition_point(|(r, _)| r.end <= row.start);
    for (r, _) in spans[first..].iter().take_while(|(r, _)| r.start < row.end) {
        cuts.push(r.start.max(row.start));
        cuts.push(r.end.min(row.end));
    }
    for (r, _) in specials {
        cuts.push(r.start);
        cuts.push(r.end);
    }
    cuts.retain(|c| *c >= row.start && *c <= row.end);
    cuts.sort_unstable();
    cuts.dedup();

    let mut runs: Vec<Run> = Vec::new();
    for pair in cuts.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if a == b {
            continue;
        }
        let run = if let Some((_, role)) = specials.iter().find(|(r, _)| r.start <= a && b <= r.end)
        {
            let markup = !matches!(role, Role::Lead | Role::Plain);
            Run {
                src: a..b,
                style: InlineStyle::empty(),
                markup,
                role: *role,
            }
        } else if let Some(style) = span_style_at(spans, a) {
            Run {
                src: a..b,
                style,
                markup: false,
                role: Role::Plain,
            }
        } else {
            Run {
                src: a..b,
                style: InlineStyle::empty(),
                markup: true,
                role: Role::Plain,
            }
        };
        match runs.last_mut() {
            Some(prev)
                if prev.src.end == run.src.start
                    && prev.style == run.style
                    && prev.markup == run.markup
                    && prev.role == run.role =>
            {
                prev.src.end = run.src.end;
            }
            _ => runs.push(run),
        }
    }
    runs
}

/// Project a row for display. `reveal` shows the source verbatim (caret row).
pub fn project(row: &Row, text: &str, reveal: bool) -> Display {
    let mut out = Display {
        text: String::new(),
        runs: Vec::new(),
        pieces: Vec::new(),
        src_end: row.src.end,
    };
    if row.kind == RowKind::Rule && !reveal {
        return out;
    }
    for run in &row.runs {
        let raw = &text[run.src.clone()];
        let shown: &str = if reveal {
            raw
        } else {
            match run.role {
                Role::Lead => "",
                Role::Bullet => match row.list_depth {
                    0 => "• ",
                    1 => "◦ ",
                    _ => "▪ ",
                },
                Role::Ordered => raw,
                // The checkbox is a real control drawn by the editor in the
                // gap before the text, so it adds no text here.
                Role::Task(_) => "",
                Role::Plain if run.markup => "",
                Role::Plain => raw,
            }
        };
        let start = out.text.len();
        out.text.push_str(shown);
        let disp = start..out.text.len();
        out.pieces.push(Piece {
            src: run.src.clone(),
            disp: disp.clone(),
        });
        if !disp.is_empty() {
            out.runs.push(DispRun {
                range: disp,
                style: if shown == raw {
                    run.style
                } else {
                    InlineStyle::empty()
                },
                markup: run.markup || (!reveal && shown != raw),
            });
        }
    }
    out
}

impl Display {
    /// Source byte offset for a display byte offset (clamped to the row).
    pub fn to_src(&self, disp: usize) -> usize {
        for piece in &self.pieces {
            if piece.disp.is_empty() {
                continue;
            }
            if disp < piece.disp.end {
                return if piece.disp.len() == piece.src.len() {
                    piece.src.start + disp.saturating_sub(piece.disp.start)
                } else if disp <= piece.disp.start {
                    piece.src.start
                } else {
                    piece.src.end
                };
            }
        }
        self.src_end
    }

    /// Display byte offset for a source byte offset. Positions inside hidden
    /// markup resolve to where that markup would have started.
    pub fn to_disp(&self, src: usize) -> usize {
        for piece in &self.pieces {
            if src < piece.src.start {
                return piece.disp.start;
            }
            if src < piece.src.end {
                return if piece.disp.len() == piece.src.len() {
                    piece.disp.start + (src - piece.src.start)
                } else {
                    piece.disp.start
                };
            }
        }
        self.text.len()
    }
}

/// Index of the row containing source offset `caret` (the last row starting at or before it).
pub fn row_at(rows: &[Row], caret: usize) -> usize {
    rows.partition_point(|r| r.src.start <= caret)
        .saturating_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<RowKind> {
        build_rows(text).iter().map(|r| r.kind).collect()
    }

    fn shown(text: &str, ix: usize, reveal: bool) -> String {
        let rows = build_rows(text);
        project(&rows[ix], text, reveal).text
    }

    #[test]
    fn empty_text_is_one_blank_row() {
        let rows = build_rows("");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, RowKind::Blank);
        assert_eq!(rows[0].src, 0..0);
    }

    #[test]
    fn one_row_per_line_including_trailing_newline() {
        assert_eq!(build_rows("a\nb\n").len(), 3);
        assert_eq!(
            kinds("# T\n\n- a\n> q\n---\n"),
            vec![
                RowKind::Heading(1),
                RowKind::Blank,
                RowKind::Item,
                RowKind::Quote,
                RowKind::Rule,
                RowKind::Blank,
            ]
        );
    }

    #[test]
    fn heading_marker_hidden_off_caret_shown_on_caret() {
        let text = "## Title";
        assert_eq!(shown(text, 0, false), "Title");
        assert_eq!(shown(text, 0, true), "## Title");
    }

    #[test]
    fn emphasis_markers_hidden_and_content_styled() {
        let text = "a **bold** b";
        assert_eq!(shown(text, 0, false), "a bold b");
        let rows = build_rows(text);
        let d = project(&rows[0], text, false);
        let bold = d
            .runs
            .iter()
            .find(|r| r.style.contains(InlineStyle::STRONG))
            .expect("bold run");
        assert_eq!(&d.text[bold.range.clone()], "bold");
    }

    #[test]
    fn link_shows_text_only() {
        assert_eq!(shown("[site](https://x.dev)", 0, false), "site");
        assert_eq!(
            shown("[site](https://x.dev)", 0, true),
            "[site](https://x.dev)"
        );
    }

    #[test]
    fn bullets_become_glyphs_and_ordered_markers_stay() {
        assert_eq!(shown("- a", 0, false), "• a");
        assert_eq!(shown("1. a", 0, false), "1. a");
        assert_eq!(shown("- a", 0, true), "- a");
    }

    #[test]
    fn markers_become_lists_only_once_completed_with_a_space() {
        let kind = |t: &str| build_rows(t)[0].kind;
        // Still being typed: plain text, shown exactly as typed.
        for typing in ["-", "+", "1.", "12)", "*"] {
            assert_eq!(shown(typing, 0, false), typing, "{typing:?} stays literal");
        }
        // After "- " the bullet shows; the half-typed box after it does not.
        for typing in ["- [", "- [ ]", "- [x]"] {
            assert!(build_rows(typing)[0].task().is_none(), "{typing:?}");
        }
        assert_eq!(kind("-"), RowKind::Text);
        assert_eq!(kind("1."), RowKind::Text);
        assert_eq!(
            kind("- [ ]"),
            RowKind::Item,
            "the dash is complete, the box is not"
        );
        assert!(build_rows("- [ ]")[0].task().is_none());
        // The space completes them.
        assert_eq!(kind("- "), RowKind::Item);
        assert_eq!(kind("1. "), RowKind::Item);
        assert!(build_rows("- [ ] ")[0].task().is_some());
        // `*` is emphasis, never a bullet.
        assert_eq!(kind("* a"), RowKind::Text);
        assert_eq!(shown("* a", 0, false), "* a");
        assert_eq!(kind("*a*"), RowKind::Text);
    }

    #[test]
    fn task_boxes_leave_room_for_the_checkbox_control() {
        assert_eq!(shown("- [ ] todo", 0, false), "todo");
        assert_eq!(shown("- [x] done", 0, false), "done");
        assert_eq!(shown("- [ ] todo", 0, true), "- [ ] todo");
        let rows = build_rows("- [x] done\n- [ ] todo\ntext");
        assert_eq!(rows[0].task(), Some((true, 2..6)));
        assert_eq!(rows[1].task(), Some((false, 13..17)));
        assert_eq!(rows[2].task(), None);
    }

    #[test]
    fn nesting_is_by_level_and_capped_at_three() {
        let depths = |t: &str| -> Vec<u8> {
            build_rows(t)
                .iter()
                .filter(|r| r.kind == RowKind::Item)
                .map(|r| r.list_depth)
                .collect()
        };
        assert_eq!(
            depths("- a\n  - b\n    - c\n      - d\n- e\n"),
            [0, 1, 2, 2, 0]
        );
        // Ordered lists nest by three, bullets by two — same levels.
        assert_eq!(depths("1. a\n   - b\n      - c\n2. d\n"), [0, 1, 2, 0]);
        // A blank line keeps the list, prose ends it.
        assert_eq!(depths("- a\n\n  - b\ntext\n  - c\n"), [0, 1, 0]);
        assert_eq!(depths("- a\n    - b\n  - c\n"), [0, 1, 1]);
    }

    #[test]
    fn bullet_glyph_follows_the_level() {
        let t = "- a\n  - b\n    - c\n";
        assert_eq!(shown(t, 0, false), "• a");
        assert_eq!(shown(t, 1, false), "◦ b");
        assert_eq!(shown(t, 2, false), "▪ c");
    }

    #[test]
    fn nested_items_record_depth_and_hide_indent_off_caret() {
        let rows = build_rows("- a\n  - b\n");
        assert_eq!(rows[1].list_depth, 1);
        assert_eq!(shown("- a\n  - b\n", 1, false), "◦ b");
    }

    #[test]
    fn quote_markers_hidden_depth_recorded() {
        let rows = build_rows("> > deep");
        assert_eq!(rows[0].kind, RowKind::Quote);
        assert_eq!(rows[0].quote_depth, 2);
        assert_eq!(shown("> > deep", 0, false), "deep");
    }

    #[test]
    fn fenced_code_and_tables_are_always_raw() {
        let text = "```rs\nlet x = 1;\n```\n| a | b |\n|---|---|\n";
        let rows = build_rows(text);
        assert_eq!(rows[0].kind, RowKind::Code);
        assert_eq!(rows[1].kind, RowKind::Code);
        assert_eq!(rows[2].kind, RowKind::Code);
        assert_eq!(rows[3].kind, RowKind::Table);
        assert_eq!(shown(text, 1, false), "let x = 1;");
        assert_eq!(shown(text, 3, true), "| a | b |");
    }

    #[test]
    fn rule_hidden_as_empty_text_and_raw_on_caret() {
        assert_eq!(shown("---", 0, false), "");
        assert_eq!(shown("---", 0, true), "---");
    }

    #[test]
    fn hash_without_space_is_not_a_heading() {
        assert_eq!(kinds("#tag"), vec![RowKind::Text]);
    }

    #[test]
    fn mapping_round_trips_content_in_hidden_mode() {
        let text = "x **bold** y";
        let rows = build_rows(text);
        let d = project(&rows[0], text, false);
        // Display "x bold y": every display offset maps to a source offset
        // that displays back to the same offset.
        for disp in 0..=d.text.len() {
            let src = d.to_src(disp);
            assert_eq!(d.to_disp(src), disp, "disp {disp} via src {src}");
        }
        // Display offset 2 is the `b` of `bold`, which sits at source 4.
        assert_eq!(d.to_src(2), 4);
        assert_eq!(&text[d.to_src(2)..d.to_src(2) + 1], "b");
    }

    #[test]
    fn mapping_in_reveal_is_identity() {
        let text = "## hi";
        let rows = build_rows(text);
        let d = project(&rows[0], text, true);
        for i in 0..=text.len() {
            assert_eq!(d.to_src(i), i);
            assert_eq!(d.to_disp(i), i);
        }
    }

    #[test]
    fn bullet_glyph_maps_back_to_marker_start() {
        let text = "- item";
        let rows = build_rows(text);
        let d = project(&rows[0], text, false);
        assert_eq!(d.to_src(0), 0);
        assert_eq!(d.to_src(d.text.len()), text.len());
        // Caret after the glyph lands on the content.
        assert_eq!(&text[d.to_src("• ".len())..], "item");
    }

    #[test]
    fn row_lookup_finds_row_for_any_caret() {
        let rows = build_rows("ab\ncd\n");
        assert_eq!(row_at(&rows, 0), 0);
        assert_eq!(row_at(&rows, 2), 0); // end of "ab"
        assert_eq!(row_at(&rows, 3), 1); // start of "cd"
        assert_eq!(row_at(&rows, 6), 2); // after final newline
    }

    #[test]
    fn multiline_emphasis_split_per_row() {
        let text = "*a\nb*";
        let rows = build_rows(text);
        let first = project(&rows[0], text, false);
        let second = project(&rows[1], text, false);
        assert_eq!(first.text, "a");
        assert_eq!(second.text, "b");
        assert!(first.runs[0].style.contains(InlineStyle::EMPHASIS));
        assert!(second.runs[0].style.contains(InlineStyle::EMPHASIS));
    }

    #[test]
    fn content_spans_cover_text_not_markup() {
        let text = "a *b* c";
        let spans = content_spans(text);
        let covered: String = spans.iter().map(|(r, _)| &text[r.clone()]).collect();
        assert_eq!(covered, "a b c");
    }

    #[test]
    fn standalone_image_lines_parse() {
        assert_eq!(
            standalone_image("![alt](assets/x.png)"),
            Some(("alt", "assets/x.png"))
        );
        assert_eq!(standalone_image("  ![](y.png)"), Some(("", "y.png")));
        // Not a standalone image, not an image at all, empty target.
        assert_eq!(standalone_image("text ![x](y.png)"), None);
        assert_eq!(standalone_image("[link](x.png)"), None);
        assert_eq!(standalone_image("![x]()"), None);
    }

    #[test]
    fn web_and_reference_links_resolve_without_linking_code_or_images() {
        let text = "See https://example.com/a_(b). and [docs][site].\n\n[site]: https://example.org\n\n`https://code.test` ![https://alt.test](image.png)\n\n```\nhttps://fenced.test\n```\n";
        let found = links(text);
        assert_eq!(
            found.iter().map(|l| l.target.as_str()).collect::<Vec<_>>(),
            vec!["https://example.com/a_(b)", "https://example.org"]
        );
        assert_eq!(&text[found[0].range.clone()], "https://example.com/a_(b)");
        let rows = build_rows("Visit https://example.com now");
        assert!(
            rows[0]
                .runs
                .iter()
                .any(|r| r.style.contains(crate::InlineStyle::LINK))
        );
        assert!(link_at("https://example.com, next", 20).is_none());
    }

    #[test]
    fn link_at_finds_the_link_under_a_column() {
        let line = "see [docs](a/b.md#top) now";
        let hit = link_at(line, 6).unwrap();
        assert_eq!(hit.target, "a/b.md#top");
        assert_eq!(&line[hit.range.clone()], "[docs](a/b.md#top)");
        assert!(link_at(line, 1).is_none(), "outside the link");
        assert!(link_at(line, 23).is_none(), "after the link");
        assert_eq!(link_at("<https://x.io>", 3).unwrap().target, "https://x.io");
        assert!(link_at("[[x]]", 2).is_none(), "wikilinks stay literal");
    }

    #[test]
    fn classify_resolves_against_the_note() {
        let note = Path::new("notes/day.md");
        assert_eq!(
            classify_link("https://a.dev/x", note),
            Some(LinkTarget::External("https://a.dev/x".into()))
        );
        assert_eq!(
            classify_link("#My%20Part", note),
            Some(LinkTarget::Anchor("My Part".into()))
        );
        assert_eq!(
            classify_link("../top.md#intro", note),
            Some(LinkTarget::Path {
                rel: PathBuf::from("top.md"),
                anchor: Some("intro".into())
            })
        );
        assert_eq!(
            classify_link("sub/a%20b.md", note),
            Some(LinkTarget::Path {
                rel: PathBuf::from("notes/sub/a b.md"),
                anchor: None
            })
        );
        assert_eq!(
            classify_link("/abs.md", note),
            Some(LinkTarget::Path {
                rel: PathBuf::from("abs.md"),
                anchor: None
            })
        );
        assert_eq!(
            classify_link("../../out.md", note),
            None,
            "cannot leave the root"
        );
        assert_eq!(classify_link("ftp://h/f", note), None);
        assert_eq!(classify_link("  ", note), None);
    }

    #[test]
    fn slugs_follow_github_rules() {
        assert_eq!(heading_slug("My Part: 2!"), "my-part-2");
        assert_eq!(heading_slug("  snake_case-ok "), "snake_case-ok");
    }

    #[test]
    fn titles_become_safe_stems() {
        assert_eq!(title_to_stem("Plan: Q1/Q2?").as_deref(), Some("Plan Q1Q2"));
        assert_eq!(title_to_stem("  a   b  ").as_deref(), Some("a b"));
        assert_eq!(title_to_stem("..hidden.").as_deref(), Some("hidden"));
        assert_eq!(title_to_stem("///"), None);
    }

    #[test]
    fn pipe_tables_are_grouped_with_roles_and_cells() {
        let text = "intro\n| Name | Score |\n|:--|--:|\n| Ada | 42 |\n\n| lone | pipes |\n";
        let rows = build_rows(text);
        assert_eq!(rows[0].kind, RowKind::Text);
        let t: Vec<_> = rows
            .iter()
            .map(|r| r.table.as_ref().map(|t| t.role))
            .collect();
        assert_eq!(
            t,
            vec![
                None,
                Some(TableRole::Header),
                Some(TableRole::Delimiter),
                Some(TableRole::Body),
                None,
                None,
                None
            ]
        );
        let head = rows[1].table.as_ref().unwrap();
        assert_eq!(head.start, 1);
        assert_eq!(head.aligns.as_slice(), &[Align::Left, Align::Right]);
        let cells: Vec<&str> = head.cells.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(cells, ["Name", "Score"]);
        assert_eq!(rows[3].table.as_ref().unwrap().start, 1, "same table id");
        assert_eq!(
            rows[5].kind,
            RowKind::Text,
            "pipes without a delimiter are prose"
        );
    }

    #[test]
    fn tables_need_matching_header_and_delimiter_and_skip_fences() {
        assert!(build_rows("| a | b |\n|---|\n")[0].table.is_none());
        let fenced = build_rows("```\n| a |\n|---|\n```\n");
        assert!(fenced.iter().all(|r| r.table.is_none()));
        let no_edges = build_rows("a | b\n--- | ---\n1 | 2\n");
        assert_eq!(no_edges[2].table.as_ref().unwrap().role, TableRole::Body);
    }

    #[test]
    fn callouts_group_title_and_body_lines() {
        let text =
            "> [!warning]- Careful\n> body one\n> body two\n\n> plain quote\n> [!tip] later\n";
        let rows = build_rows(text);
        let c0 = rows[0].callout.unwrap();
        assert_eq!(
            (c0.kind, c0.role, c0.first, c0.last),
            (CalloutKind::Warning, CalloutRole::Title, true, false)
        );
        assert_eq!(rows[2].callout.unwrap().role, CalloutRole::Body);
        assert!(rows[2].callout.unwrap().last);
        assert!(rows[4].callout.is_none(), "an ordinary quote stays a quote");
        // A tag inside an existing quote block starts its own callout.
        assert_eq!(rows[5].callout.unwrap().kind, CalloutKind::Tip);
        assert!(rows[5].callout.unwrap().first && rows[5].callout.unwrap().last);
        // The tag (and fold marker) are hidden; only the title shows.
        assert_eq!(shown(text, 0, false), "Careful");
        assert_eq!(shown(text, 0, true), "> [!warning]- Careful");
        assert_eq!(shown(text, 1, false), "body one");
    }

    #[test]
    fn callout_equals_stay_visible_during_typing() {
        for symbols in ["=", "==", "===", "====", "== ", "==x", "==é", "a = b"] {
            let text = format!("> [!note]\n> {symbols}");
            let rows = build_rows(&text);
            assert_eq!(rows[1].callout.unwrap().role, CalloutRole::Body);
            assert_eq!(project(&rows[1], &text, false).text, symbols, "{text:?}");
        }
        assert_eq!(shown("> [!note]\n> ==marked==", 1, false), "marked");
        assert_eq!(shown("paragraph\n==", 1, false), "==");
        assert_eq!(shown("```\n==\n```", 1, false), "==");
    }

    #[test]
    fn callout_tags_cover_aliases_and_reject_unknown() {
        assert_eq!(CalloutKind::from_tag("CAUTION"), Some(CalloutKind::Warning));
        assert_eq!(CalloutKind::from_tag("tldr"), Some(CalloutKind::Note));
        assert_eq!(CalloutKind::from_tag("nonsense"), None);
        assert!(build_rows("> [!nonsense] x")[0].callout.is_none());
        assert_eq!(
            shown("> [!note]", 0, false),
            "",
            "title-less callout shows the default title elsewhere"
        );
    }

    #[test]
    fn fence_lines_are_marked_with_their_language() {
        let rows = build_rows("```rust title=x\nfn a() {}\n```\ntext\n~~~\nraw\n~~~\n");
        let f0 = rows[0].fence.as_ref().unwrap();
        assert!(f0.open);
        assert_eq!(f0.lang, "rust");
        assert!(rows[1].fence.is_none(), "content is not a delimiter");
        assert!(!rows[2].fence.as_ref().unwrap().open);
        assert_eq!(rows[4].fence.as_ref().unwrap().lang, "");
        assert!(rows[3].fence.is_none());
    }

    #[test]
    fn inline_code_ticks_and_highlight_markers_are_markup() {
        assert_eq!(shown("use `code` here", 0, false), "use code here");
        assert_eq!(shown("use `code` here", 0, true), "use `code` here");
        assert_eq!(
            shown("a ``co`de`` b", 0, false),
            "a co`de b",
            "double-tick fence"
        );
        assert_eq!(
            shown("see ==marked text== now", 0, false),
            "see marked text now"
        );
        assert_eq!(
            shown("see ==marked text== now", 0, true),
            "see ==marked text== now"
        );
        let spans = content_spans("x ==hi== y");
        assert!(
            spans.iter().any(
                |(r, s)| &"x ==hi== y"[r.clone()] == "hi" && s.contains(InlineStyle::HIGHLIGHT)
            )
        );
        // Not highlights: spaces inside, lone markers, code.
        assert_eq!(shown("a == b == c", 0, false), "a == b == c");
        assert_eq!(shown("a ==b", 0, false), "a ==b");
        assert_eq!(
            shown("`==x==`", 0, false),
            "==x==",
            "inside code it is literal"
        );
        assert_eq!(shown("**==both==**", 0, false), "both");
    }

    /// Rough timing, run with `cargo test -p meku-markdown --release perf -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn perf_build_rows_on_a_large_note() {
        let mut text = String::new();
        for i in 0..2500 {
            text.push_str(&format!(
                "## Section {i}\n\nSome **bold** and *italic* text with a [link](a.md) and `code` in it.\n\n- item one\n  - nested item\n- [ ] task\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n```rust\nfn x() {{}}\n```\n\n> [!note] Title\n> body\n\n"
            ));
        }
        let lines = text.lines().count();
        let t0 = std::time::Instant::now();
        let rows = build_rows(&text);
        let dt = t0.elapsed();
        eprintln!("build_rows: {lines} lines, {} rows in {dt:?}", rows.len());
        let t1 = std::time::Instant::now();
        let spans = content_spans(&text);
        eprintln!(
            "content_spans alone: {} spans in {:?}",
            spans.len(),
            t1.elapsed()
        );
    }

    /// Tiny deterministic generator (no rand dependency).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    #[test]
    fn incremental_rebuild_matches_a_full_build() {
        const LINES: &[&str] = &[
            "# Heading",
            "plain text with **bold** and `code`",
            "",
            "",
            "- item",
            "  - nested",
            "1. one",
            "- [ ] task",
            "> quote",
            "> [!note] Title",
            "| a | b |",
            "|---|---|",
            "| 1 | 2 |",
            "text *em* and ==mark==",
            "---",
            "    indented",
            "```rust",
            "[ref]: http://x",
            "<b>html</b>",
            "  continued",
        ];
        const EDITS: &[&str] = &[
            "a", "*", " ", "\n", "-", "[", "]", "|", ">", "`", "#", "x y", "\n\n", "- ", "==",
        ];
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut used, mut total) = (0, 0);
        for _ in 0..4000 {
            let n = 1 + rng.next(14);
            let old: String = (0..n)
                .map(|_| LINES[rng.next(LINES.len())])
                .collect::<Vec<_>>()
                .join("\n");
            let mut new = old.clone();
            for _ in 0..1 + rng.next(2) {
                let mut at = rng.next(new.len() + 1);
                while !new.is_char_boundary(at) {
                    at -= 1;
                }
                if rng.next(3) == 0 && at < new.len() {
                    let mut end = (at + 1 + rng.next(3)).min(new.len());
                    while !new.is_char_boundary(end) {
                        end += 1;
                    }
                    new.replace_range(at..end, "");
                } else {
                    new.insert_str(at, EDITS[rng.next(EDITS.len())]);
                }
            }
            let rows = build_rows(&old);
            total += 1;
            if let Some(got) = rebuild_rows(&old, &rows, &new) {
                used += 1;
                assert_eq!(got.rows, build_rows(&new), "old {old:?}\nnew {new:?}");
            }
        }
        assert!(
            used * 4 > total,
            "the fast path is taken often: {used}/{total}"
        );
    }

    #[test]
    fn standalone_images_parse_titles_brackets_and_widths() {
        assert_eq!(standalone_image("![a](x.png)"), Some(("a", "x.png")));
        assert_eq!(
            standalone_image("  ![](dir/x.png \"A title\")"),
            Some(("", "dir/x.png"))
        );
        assert_eq!(
            standalone_image("![a](<my pic.png>)"),
            Some(("a", "my pic.png"))
        );
        assert_eq!(standalone_image("![a](x.png) trailing"), None);
        assert_eq!(standalone_image("text ![a](x.png)"), None);
        assert_eq!(alt_and_width("photo|320"), ("photo", Some(320)));
        assert_eq!(alt_and_width("plain alt"), ("plain alt", None));
        assert_eq!(alt_and_width("a|b"), ("a|b", None));
        assert_eq!(alt_and_width("|500"), ("", Some(500)));
    }

    #[test]
    fn blank_lines_inside_a_fence_stay_code() {
        let rows = build_rows("```\na\n\nb\n```\n\nafter\n");
        let kinds: Vec<RowKind> = rows.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            [
                RowKind::Code,
                RowKind::Code,
                RowKind::Code,
                RowKind::Code,
                RowKind::Code,
                RowKind::Blank,
                RowKind::Text,
                RowKind::Blank
            ]
        );
    }

    #[test]
    fn image_lines_hold_markdown_and_wiki_images() {
        let line = "![[Pasted image 20260813201248.png]]![[b.jpg|320]] ![alt|100](x y.png \"t\")"
            .replace("x y.png", "<x y.png>");
        let imgs = image_line(&line).unwrap();
        assert_eq!(imgs.len(), 3);
        assert_eq!(
            (imgs[0].target.as_str(), imgs[0].wiki, imgs[0].width),
            ("Pasted image 20260813201248.png", true, None)
        );
        assert_eq!(
            (imgs[1].target.as_str(), imgs[1].width),
            ("b.jpg", Some(320))
        );
        assert_eq!(
            (
                imgs[2].target.as_str(),
                imgs[2].alt.as_str(),
                imgs[2].wiki,
                imgs[2].width
            ),
            ("x y.png", "alt", false, Some(100))
        );
        assert_eq!(&line[imgs[1].range.clone()], "![[b.jpg|320]]");
        assert_eq!(
            image_line("![[a.png|200x100]]").unwrap()[0].width,
            Some(200)
        );
        assert!(
            image_line("![[some note]]").is_none(),
            "a note embed is not an image"
        );
        assert!(image_line("![[a.png]] and text").is_none());
        assert!(image_line("text ![[a.png]]").is_none());
        assert!(image_line("![[a.png").is_none());
        assert!(image_line("").is_none());
    }
}
