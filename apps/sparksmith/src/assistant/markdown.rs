//! The bounded Markdown a reply is shown in (`docs/assistant-panel.md`
//! §7): headings, paragraphs, bullet and numbered lists, fenced code, rules,
//! and inline `code`, **bold** and *italic*. Anything else is its text.
//! A reply past [`MAX_CHARS`] or [`MAX_BLOCKS`] is cut, saying so; a model
//! never makes the chat lay out an unbounded text.

/// Characters of one reply laid out.
pub const MAX_CHARS: usize = 20_000;
/// Blocks of one reply laid out.
pub const MAX_BLOCKS: usize = 400;

/// A run of text with one look.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
}

/// One block of a reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// `#` to `######`: the level, 1 to 6.
    Heading(u8, Vec<Span>),
    Paragraph(Vec<Span>),
    /// A list item: its marker ("•" or "3.") and how deep it is indented.
    Item {
        depth: u8,
        marker: String,
        spans: Vec<Span>,
    },
    /// A fenced code block, as written.
    Code(String),
    /// A Markdown pipe table: header cells and body rows.
    Table {
        headers: Vec<Vec<Span>>,
        rows: Vec<Vec<Vec<Span>>>,
    },
    /// A lightweight blockquote (`> ...`).
    Quote(Vec<Span>),
    Rule,
}

/// The blocks of `text`, and whether it was cut at a bound.
pub fn parse(text: &str) -> (Vec<Block>, bool) {
    let mut cut = false;
    let text = if text.len() > MAX_CHARS {
        cut = true;
        let mut end = MAX_CHARS;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        &text[..end]
    } else {
        text
    };
    let mut blocks = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let mut code: Option<Vec<&str>> = None;
    let flush = |paragraph: &mut Vec<&str>, blocks: &mut Vec<Block>| {
        if !paragraph.is_empty() {
            blocks.push(Block::Paragraph(spans(&paragraph.join(" "))));
            paragraph.clear();
        }
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if let Some(lines) = code.as_mut() {
            if line.trim_start().starts_with("```") {
                blocks.push(Block::Code(lines.join("\n")));
                code = None;
            } else {
                lines.push(line);
            }
            continue;
        }
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            flush(&mut paragraph, &mut blocks);
            code = Some(Vec::new());
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut paragraph, &mut blocks);
            continue;
        }
        if let Some((level, rest)) = heading(trimmed) {
            flush(&mut paragraph, &mut blocks);
            blocks.push(Block::Heading(level, spans(rest)));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('>') {
            flush(&mut paragraph, &mut blocks);
            let mut quoted = Vec::new();
            let first = rest.trim_start();
            if !first.is_empty() {
                quoted.push(first);
            }
            while let Some(&next) = lines.get(i) {
                let next_trimmed = next.trim();
                let Some(next_rest) = next_trimmed.strip_prefix('>') else {
                    break;
                };
                i += 1;
                let next_clean = next_rest.trim_start();
                if next_clean.is_empty() {
                    break;
                }
                quoted.push(next_clean);
            }
            if !quoted.is_empty() {
                blocks.push(Block::Quote(spans(&quoted.join(" "))));
            }
            if blocks.len() >= MAX_BLOCKS {
                break;
            }
            continue;
        }
        if trimmed.len() >= 3 && trimmed.chars().all(|c| c == '-' || c == '*' || c == '_') {
            flush(&mut paragraph, &mut blocks);
            blocks.push(Block::Rule);
            continue;
        }
        if let Some(headers) = table_row(trimmed)
            && let Some(sep) = lines.get(i).copied()
            && is_table_separator(sep.trim(), headers.len())
        {
            flush(&mut paragraph, &mut blocks);
            i += 1;
            let cols = headers.len();
            let headers = headers.into_iter().map(|c| spans(&c)).collect();
            let mut rows = Vec::new();
            while let Some(&next) = lines.get(i) {
                let next_trimmed = next.trim();
                if next_trimmed.is_empty() {
                    break;
                }
                let Some(mut cells) = table_row(next_trimmed) else {
                    break;
                };
                cells.truncate(cols);
                while cells.len() < cols {
                    cells.push(String::new());
                }
                rows.push(cells.into_iter().map(|c| spans(&c)).collect());
                i += 1;
                if rows.len() >= MAX_BLOCKS {
                    break;
                }
            }
            blocks.push(Block::Table { headers, rows });
            if blocks.len() >= MAX_BLOCKS {
                break;
            }
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let depth = u8::try_from((indent / 2).min(4)).unwrap_or(4);
        if let Some(rest) = ["- ", "* ", "+ ", "• "]
            .iter()
            .find_map(|m| trimmed.strip_prefix(m))
        {
            flush(&mut paragraph, &mut blocks);
            blocks.push(Block::Item {
                depth,
                marker: "•".into(),
                spans: spans(rest),
            });
            continue;
        }
        if let Some((number, rest)) = numbered(trimmed) {
            flush(&mut paragraph, &mut blocks);
            blocks.push(Block::Item {
                depth,
                marker: format!("{number}."),
                spans: spans(rest),
            });
            continue;
        }
        paragraph.push(trimmed);
        if blocks.len() >= MAX_BLOCKS {
            break;
        }
    }
    if let Some(lines) = code {
        blocks.push(Block::Code(lines.join("\n")));
    }
    flush(&mut paragraph, &mut blocks);
    if blocks.len() > MAX_BLOCKS {
        blocks.truncate(MAX_BLOCKS);
        cut = true;
    }
    (blocks, cut)
}

fn heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    let rest = line.get(hashes..)?;
    (1..=6)
        .contains(&hashes)
        .then_some(())
        .and(rest.strip_prefix(' '))
        .map(|rest| (u8::try_from(hashes).unwrap_or(6), rest.trim()))
}

fn numbered(line: &str) -> Option<(u32, &str)> {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits > 4 {
        return None;
    }
    let rest = line.get(digits..)?;
    let rest = rest
        .strip_prefix(". ")
        .or_else(|| rest.strip_prefix(") "))?;
    Some((line.get(..digits)?.parse().ok()?, rest))
}

fn table_row(line: &str) -> Option<Vec<String>> {
    if !line.contains('|') {
        return None;
    }
    let inner = line.strip_prefix('|').unwrap_or(line);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '|' {
            cells.push(current.trim().to_owned());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    if escaped {
        current.push('\\');
    }
    cells.push(current.trim().to_owned());
    (cells.len() >= 2).then_some(cells)
}

fn is_table_separator(line: &str, expected_cols: usize) -> bool {
    let Some(cells) = table_row(line) else {
        return false;
    };
    if cells.len() != expected_cols {
        return false;
    }
    cells.iter().all(|cell| {
        let s = cell.trim();
        let dashes = s.chars().filter(|&c| c == '-').count();
        dashes >= 1 && s.chars().all(|c| c == '-' || c == ':')
    })
}

/// First non-empty line of `text` stripped of Markdown block prefixes (`#`,
/// `>`, bullets, numbered markers) and inline emphasis/code marks (`**`, `*`,
/// `_`, `` ` ``), suitable for collapsed disclosure headers.
pub fn preview_line(text: &str) -> String {
    let Some(first) = text.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return String::new();
    };
    let mut cleaned = first;
    loop {
        let before = cleaned;
        if let Some((_, rest)) = heading(cleaned) {
            cleaned = rest;
        } else if let Some(rest) = cleaned.strip_prefix('#') {
            cleaned = rest.trim_start_matches('#').trim_start();
        }
        if let Some(rest) = cleaned.strip_prefix('>') {
            cleaned = rest.trim_start();
        }
        if let Some(rest) = ["- ", "* ", "+ ", "• "]
            .iter()
            .find_map(|m| cleaned.strip_prefix(m))
        {
            cleaned = rest.trim_start();
        }
        if let Some((_, rest)) = numbered(cleaned) {
            cleaned = rest.trim_start();
        }
        if cleaned == before {
            break;
        }
    }
    // Trim optional ATX closing hashes (e.g. "## Title ##").
    cleaned = cleaned.trim_end_matches('#').trim();
    let plain: String = spans(cleaned).into_iter().map(|s| s.text).collect();
    // Strip stray unclosed leading/trailing emphasis or code ticks (e.g. while streaming).
    let mut out = plain.trim();
    loop {
        let prev = out;
        out = out
            .trim_start_matches("**")
            .trim_end_matches("**")
            .trim_start_matches('`')
            .trim_end_matches('`')
            .trim();
        if let Some(rest) = out.strip_prefix('*').filter(|r| !r.starts_with(' ')) {
            out = rest.trim();
        }
        if let Some(rest) = out.strip_suffix('*').filter(|r| !r.ends_with(' ')) {
            out = rest.trim();
        }
        if out == prev {
            break;
        }
    }
    out.to_owned()
}

/// Inline spans: `code`, **bold**, *italic* and _italic_. An unclosed
/// marker is its text.
pub fn spans(text: &str) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let mut current = Span::default();
    let mut bold = false;
    let mut italic = false;
    let mut rest = text;
    let push = |out: &mut Vec<Span>, current: &mut Span, bold: bool, italic: bool| {
        if !current.text.is_empty() {
            out.push(std::mem::take(current));
        }
        current.bold = bold;
        current.italic = italic;
    };
    while let Some(c) = rest.chars().next() {
        if c == '`'
            && let Some(end) = rest[1..].find('`')
        {
            push(&mut out, &mut current, bold, italic);
            out.push(Span {
                text: rest[1..1 + end].to_owned(),
                code: true,
                ..Span::default()
            });
            rest = &rest[end + 2..];
            continue;
        }
        if rest.starts_with("**") && (bold || rest[2..].contains("**")) {
            push(&mut out, &mut current, !bold, italic);
            bold = !bold;
            current.bold = bold;
            rest = &rest[2..];
            continue;
        }
        if (c == '*' || c == '_')
            && (italic || rest[1..].contains(c))
            && !(c == '_' && !italic && current.text.ends_with(char::is_alphanumeric))
        {
            push(&mut out, &mut current, bold, !italic);
            italic = !italic;
            current.italic = italic;
            rest = &rest[1..];
            continue;
        }
        current.text.push(c);
        rest = &rest[c.len_utf8()..];
    }
    if !current.text.is_empty() {
        out.push(current);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str) -> Span {
        Span {
            text: text.into(),
            ..Span::default()
        }
    }

    #[test]
    fn blocks_are_read_as_written() {
        let (blocks, cut) = parse(
            "# Board\nTwo vias were\nadded.\n\n- U1 moved\n  - by 1 mm\n2. Done\n```\nquery x\n```\n---",
        );
        assert!(!cut);
        assert_eq!(
            blocks,
            [
                Block::Heading(1, vec![plain("Board")]),
                Block::Paragraph(vec![plain("Two vias were added.")]),
                Block::Item {
                    depth: 0,
                    marker: "•".into(),
                    spans: vec![plain("U1 moved")]
                },
                Block::Item {
                    depth: 1,
                    marker: "•".into(),
                    spans: vec![plain("by 1 mm")]
                },
                Block::Item {
                    depth: 0,
                    marker: "2.".into(),
                    spans: vec![plain("Done")]
                },
                Block::Code("query x".into()),
                Block::Rule,
            ]
        );
    }

    #[test]
    fn inline_marks_and_unclosed_markers() {
        assert_eq!(
            spans("Net **GND** has `3` _open_ ends"),
            [
                plain("Net "),
                Span {
                    text: "GND".into(),
                    bold: true,
                    ..Span::default()
                },
                plain(" has "),
                Span {
                    text: "3".into(),
                    code: true,
                    ..Span::default()
                },
                plain(" "),
                Span {
                    text: "open".into(),
                    italic: true,
                    ..Span::default()
                },
                plain(" ends"),
            ]
        );
        assert_eq!(
            spans("2 * 3 = 6 and snake_case"),
            [plain("2 * 3 = 6 and snake_case")]
        );
    }

    #[test]
    fn pipe_tables_parse_as_table_blocks() {
        let (blocks, cut) = parse(
            "Summary:\n| Item | Status |\n| --- | :--- |\n| **USB-C** | `OK` |\n| LDO | Ready |\n\nDone.",
        );
        assert!(!cut);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0], Block::Paragraph(vec![plain("Summary:")]));
        assert_eq!(
            blocks[1],
            Block::Table {
                headers: vec![vec![plain("Item")], vec![plain("Status")]],
                rows: vec![
                    vec![
                        vec![Span {
                            text: "USB-C".into(),
                            bold: true,
                            ..Span::default()
                        }],
                        vec![Span {
                            text: "OK".into(),
                            code: true,
                            ..Span::default()
                        }],
                    ],
                    vec![vec![plain("LDO")], vec![plain("Ready")]],
                ],
            }
        );
        assert_eq!(blocks[2], Block::Paragraph(vec![plain("Done.")]));
    }

    #[test]
    fn a_long_reply_is_cut_and_says_so() {
        let long = "word ".repeat(MAX_CHARS);
        let (blocks, cut) = parse(&long);
        assert!(cut);
        assert_eq!(blocks.len(), 1);
        let many = "- x\n".repeat(MAX_BLOCKS * 2);
        let (blocks, cut) = parse(&many);
        assert!(cut);
        assert_eq!(blocks.len(), MAX_BLOCKS);
    }

    #[test]
    fn unicode_bullets_parse_as_list_items() {
        let (blocks, cut) = parse("• **Parts:** ESP32 + AP2112K-3.3\n• **Board:** 30x45 mm 2L");
        assert!(!cut);
        assert_eq!(blocks.len(), 2);
        assert!(matches!(blocks[0], Block::Item { .. }));
        assert!(matches!(blocks[1], Block::Item { .. }));
    }

    #[test]
    fn blockquotes_parse_as_quote_blocks() {
        let (blocks, cut) = parse("> **Note:** keep `GND` unbroken\n> under `USB_DP`.\n\nDone.");
        assert!(!cut);
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0],
            Block::Quote(vec![
                Span {
                    text: "Note:".into(),
                    bold: true,
                    ..Span::default()
                },
                plain(" keep "),
                Span {
                    text: "GND".into(),
                    code: true,
                    ..Span::default()
                },
                plain(" unbroken under "),
                Span {
                    text: "USB_DP".into(),
                    code: true,
                    ..Span::default()
                },
                plain("."),
            ])
        );
        assert_eq!(blocks[1], Block::Paragraph(vec![plain("Done.")]));
    }

    #[test]
    fn preview_line_strips_markdown_markers_and_prefixes() {
        assert_eq!(
            preview_line("\n\n**Gathering Initial Requirements**\nMore details below."),
            "Gathering Initial Requirements"
        );
        assert_eq!(
            preview_line("### **Stage 1:** Check `USB_DP` *impedance*"),
            "Stage 1: Check USB_DP impedance"
        );
        assert_eq!(
            preview_line("> - **Selected** `AP2112K-3.3` for 3V3 rail"),
            "Selected AP2112K-3.3 for 3V3 rail"
        );
        assert_eq!(
            preview_line("1. **Verify** `snake_case` and 2 * 3 = 6"),
            "Verify snake_case and 2 * 3 = 6"
        );
        // Unclosed streaming bold marker.
        assert_eq!(
            preview_line("**Placing decoupling capacitors"),
            "Placing decoupling capacitors"
        );
        assert_eq!(preview_line("   \n\t\n"), "");
    }
}
