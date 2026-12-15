//! KiCad-compatible rich-text span parser for schematic pin names, net labels,
//! and symbol text.
//!
//! Supported constructs (nestable and composable):
//! - `~{...}`: overline (active-low bar, e.g. `~{OE}`, `~{RESET}`, `R/~{W}`)
//! - `_{...}`: subscript (e.g. `V_{CC}`, `V_{DD}`, `I_{OUT}`, `Q_{H}`)
//! - `^{...}`: superscript (e.g. `D^{+}`, `D^{-}`, `Q_{H}^{'}`)
//! - Combinations such as `~{V_{CC}}`, `~{Q_{H}}`, `Q_{H}^{'}`, `~{CS}/~{SS}`
//!
//! Unclosed openers (`~{FOO`), bare symbols (`~RESET`, `A~1`, `SPI_MOSI`,
//! `A^B`), and literal nested braces (`~{A{B}C}`) are handled safely without
//! panicking. Empty markup (`~{}`, `_{}`, `^{}`) emits no empty span.
use std::collections::BTreeMap;

/// Relative font size of subscript (`_{...}`) and superscript (`^{...}`) spans.
pub const SCRIPT_SCALE: f64 = 0.7;
/// Downward baseline shift for subscript spans, as a multiple of cap height.
pub const SUBSCRIPT_SHIFT_RATIO: f64 = 0.24;
/// Upward baseline shift for superscript spans, as a multiple of cap height.
pub const SUPERSCRIPT_SHIFT_RATIO: f64 = 0.42;
/// Overline stroke thickness as a multiple of cap height (0.07–0.09×).
pub const OVERLINE_STROKE_RATIO: f64 = 0.08;
/// Gap between cap top and overline bar centre, as a multiple of cap height.
pub const OVERLINE_CLEARANCE_RATIO: f64 = 0.16;

/// Vertical script styling for one rich-text span.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextScript {
    #[default]
    Normal,
    /// Subscript (`_{...}`).
    Sub,
    /// Superscript (`^{...}`).
    Super,
}

impl TextScript {
    /// Font-size scale factor relative to the base text height.
    pub const fn scale(self) -> f64 {
        match self {
            Self::Normal => 1.0,
            Self::Sub | Self::Super => SCRIPT_SCALE,
        }
    }
}

/// One styled run of parsed KiCad rich text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RichTextSpan {
    pub text: String,
    pub overline: bool,
    pub script: TextScript,
}

/// Alias for callers working specifically with overline spans.
pub type OverlineSpan = RichTextSpan;

fn parse_with_flag(input: &str) -> (Vec<RichTextSpan>, bool) {
    if input.is_empty() {
        return (Vec::new(), false);
    }
    if !input.contains('{') || !input.contains('}') {
        return (
            vec![RichTextSpan {
                text: input.to_owned(),
                overline: false,
                script: TextScript::Normal,
            }],
            false,
        );
    }
    // Pass 1: pair every `{` with its matching `}` in O(N).
    let mut brace_stack: Vec<usize> = Vec::new();
    let mut matching_close: BTreeMap<usize, usize> = BTreeMap::new();
    for (idx, ch) in input.char_indices() {
        if ch == '{' {
            brace_stack.push(idx);
        } else if ch == '}'
            && let Some(open) = brace_stack.pop()
        {
            matching_close.insert(open, idx);
        }
    }
    // Pass 2: walk iteratively with a style stack, coalescing adjacent spans
    // that share identical styling.
    let bytes = input.as_bytes();
    let mut spans: Vec<RichTextSpan> = Vec::new();
    let mut style_stack: Vec<(usize, bool, TextScript)> = Vec::new();
    let mut overline = false;
    let mut script = TextScript::Normal;
    let mut saw_markup = false;
    let mut i = 0usize;
    while i < input.len() {
        if let Some(&(close_idx, prev_overline, prev_script)) = style_stack.last()
            && i == close_idx
        {
            style_stack.pop();
            overline = prev_overline;
            script = prev_script;
            i += 1;
            continue;
        }
        let next_open = i + 1;
        if next_open < bytes.len()
            && bytes[next_open] == b'{'
            && let Some(&close_idx) = matching_close.get(&next_open)
        {
            let next_style = match bytes[i] {
                b'~' => Some((true, script)),
                b'_' => Some((overline, TextScript::Sub)),
                b'^' => Some((overline, TextScript::Super)),
                _ => None,
            };
            if let Some((new_overline, new_script)) = next_style {
                style_stack.push((close_idx, overline, script));
                overline = new_overline;
                script = new_script;
                saw_markup = true;
                i += 2;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        if let Some(last) = spans.last_mut()
            && last.overline == overline
            && last.script == script
        {
            last.text.push(ch);
        } else {
            let mut text = String::new();
            text.push(ch);
            spans.push(RichTextSpan {
                text,
                overline,
                script,
            });
        }
        i += ch.len_utf8();
    }
    (spans, saw_markup)
}

/// Parse KiCad rich-text markup (`~{...}`, `_{...}`, `^{...}`) into coalesced
/// styled spans.
pub fn parse_rich_text(input: &str) -> Vec<RichTextSpan> {
    parse_with_flag(input).0
}

/// Parse KiCad rich-text / overline markup into styled spans.
pub fn parse_overline_spans(input: &str) -> Vec<OverlineSpan> {
    parse_rich_text(input)
}

/// Visible plain text with valid `~{...}`, `_{...}`, and `^{...}` delimiters
/// stripped.
pub fn plain_rich_text(input: &str) -> String {
    let (spans, saw_markup) = parse_with_flag(input);
    if !saw_markup {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    for span in spans {
        out.push_str(&span.text);
    }
    out
}

/// Visible plain text with valid overline / rich-text delimiters stripped.
pub fn plain_overline_text(input: &str) -> String {
    plain_rich_text(input)
}

/// Whether `input` contains any valid `~{...}`, `_{...}`, or `^{...}` markup.
pub fn has_rich_text_markup(input: &str) -> bool {
    parse_with_flag(input).1
}

/// Whether `input` produces at least one overlined span (`overline == true`).
pub fn has_overline_markup(input: &str) -> bool {
    parse_rich_text(input).iter().any(|s| s.overline)
}

/// Whether the entire visible label is overlined (e.g. `~{OE}`, `~{RESET}`,
/// `~{V_{CC}}`; false for `R/~{W}`, `OE`, and empty strings).
pub fn is_full_overline(input: &str) -> bool {
    let spans = parse_rich_text(input.trim());
    !spans.is_empty() && spans.iter().all(|s| s.overline)
}

/// Exact visual width in character-tenths (`10` per normal char, `7` per
/// sub/superscript char) so integer arithmetic avoids floating-point drift.
fn visual_tenths(input: &str) -> usize {
    let (spans, saw_markup) = parse_with_flag(input);
    if !saw_markup {
        return input.chars().count().saturating_mul(10);
    }
    spans.iter().fold(0usize, |acc, span| {
        let weight = match span.script {
            TextScript::Normal => 10usize,
            TextScript::Sub | TextScript::Super => 7usize,
        };
        acc.saturating_add(span.text.chars().count().saturating_mul(weight))
    })
}

/// Effective visible character-column count of `input`, counting `Sub`/`Super`
/// glyphs at [`SCRIPT_SCALE`] (`0.7×`) and omitting markup delimiters.
pub fn visual_columns(input: &str) -> f64 {
    visual_tenths(input) as f64 / 10.0
}

/// Ceiling of [`visual_columns`] as a whole column count for `TextSize`.
pub fn visual_columns_ceil(input: &str) -> usize {
    visual_tenths(input).div_ceil(10)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str, overline: bool, script: TextScript) -> RichTextSpan {
        RichTextSpan {
            text: text.to_owned(),
            overline,
            script,
        }
    }

    #[test]
    fn parses_overline_variants_and_plain_text() {
        assert_eq!(
            parse_overline_spans("~{OE}"),
            vec![span("OE", true, TextScript::Normal)]
        );
        assert_eq!(plain_overline_text("~{OE}"), "OE");
        assert!(has_overline_markup("~{OE}"));
        assert!(is_full_overline("~{OE}"));

        assert_eq!(
            parse_overline_spans("R/~{W}"),
            vec![
                span("R/", false, TextScript::Normal),
                span("W", true, TextScript::Normal),
            ]
        );
        assert_eq!(plain_overline_text("R/~{W}"), "R/W");
        assert!(has_overline_markup("R/~{W}"));
        assert!(!is_full_overline("R/~{W}"));

        assert_eq!(
            parse_overline_spans("~{CS}/~{SS}"),
            vec![
                span("CS", true, TextScript::Normal),
                span("/", false, TextScript::Normal),
                span("SS", true, TextScript::Normal),
            ]
        );
        assert_eq!(plain_overline_text("~{CS}/~{SS}"), "CS/SS");
        assert!(has_overline_markup("~{CS}/~{SS}"));
        assert!(!is_full_overline("~{CS}/~{SS}"));
    }

    #[test]
    fn parses_subscript_superscript_and_combinations() {
        assert_eq!(
            parse_rich_text("V_{CC}"),
            vec![
                span("V", false, TextScript::Normal),
                span("CC", false, TextScript::Sub),
            ]
        );
        assert_eq!(plain_rich_text("V_{CC}"), "VCC");
        assert!(has_rich_text_markup("V_{CC}"));
        assert!(!has_overline_markup("V_{CC}"));

        assert_eq!(
            parse_rich_text("D^{+}"),
            vec![
                span("D", false, TextScript::Normal),
                span("+", false, TextScript::Super),
            ]
        );
        assert_eq!(plain_rich_text("D^{+}"), "D+");

        assert_eq!(
            parse_rich_text("D^{-}"),
            vec![
                span("D", false, TextScript::Normal),
                span("-", false, TextScript::Super),
            ]
        );

        assert_eq!(
            parse_rich_text("Q_{H}^{'}"),
            vec![
                span("Q", false, TextScript::Normal),
                span("H", false, TextScript::Sub),
                span("'", false, TextScript::Super),
            ]
        );
        assert_eq!(plain_rich_text("Q_{H}^{'}"), "QH'");

        assert_eq!(
            parse_rich_text("~{V_{CC}}"),
            vec![
                span("V", true, TextScript::Normal),
                span("CC", true, TextScript::Sub),
            ]
        );
        assert_eq!(plain_rich_text("~{V_{CC}}"), "VCC");
        assert!(has_overline_markup("~{V_{CC}}"));
        assert!(is_full_overline("~{V_{CC}}"));
    }

    #[test]
    fn handles_empty_unclosed_plain_nested_and_utf8_safely() {
        assert_eq!(parse_overline_spans(""), Vec::<OverlineSpan>::new());
        assert_eq!(parse_overline_spans("~{}"), Vec::<OverlineSpan>::new());
        assert_eq!(plain_overline_text("~{}"), "");
        assert!(!has_overline_markup("~{}"));
        assert!(has_rich_text_markup("~{}"));
        assert!(!is_full_overline("~{}"));

        // Unclosed openers stay literal and never panic.
        assert_eq!(
            parse_overline_spans("~{FOO"),
            vec![span("~{FOO", false, TextScript::Normal)]
        );
        assert!(!has_overline_markup("~{FOO"));
        assert!(!has_rich_text_markup("~{FOO"));

        // Outer unclosed, inner closed.
        assert_eq!(
            parse_rich_text("~{V_{CC}"),
            vec![
                span("~{V", false, TextScript::Normal),
                span("CC", false, TextScript::Sub),
            ]
        );

        // Bare ~, _, ^ stay literal (important for SPI_MOSI, A~1, ~RESET, harness names).
        for literal in ["A~1", "~RESET", "SPI_MOSI", "A^B", "SPI1{SCK,MOSI}"] {
            assert_eq!(
                parse_rich_text(literal),
                vec![span(literal, false, TextScript::Normal)],
                "{literal}"
            );
            assert!(!has_rich_text_markup(literal), "{literal}");
            assert_eq!(plain_rich_text(literal), literal);
        }

        // Nested literal braces inside ~{...} stay intact.
        assert_eq!(
            parse_overline_spans("~{A{B}C}"),
            vec![span("A{B}C", true, TextScript::Normal)]
        );
        assert_eq!(plain_overline_text("~{A{B}C}"), "A{B}C");

        // Nested overlines coalesce cleanly.
        assert_eq!(
            parse_overline_spans("~{R/~{W}}"),
            vec![span("R/W", true, TextScript::Normal)]
        );

        // Multibyte UTF-8 characters.
        assert_eq!(
            parse_rich_text("~{Ω}_{μ}^{Δ}"),
            vec![
                span("Ω", true, TextScript::Normal),
                span("μ", false, TextScript::Sub),
                span("Δ", false, TextScript::Super),
            ]
        );
        assert_eq!(plain_rich_text("~{Ω}_{μ}^{Δ}"), "ΩμΔ");
    }

    #[test]
    fn visual_columns_measures_visible_scaled_width() {
        assert_eq!(visual_columns("~{OE}"), 2.0);
        assert_eq!(visual_columns_ceil("~{OE}"), 2);
        assert_eq!(visual_columns("R/~{W}"), 3.0);
        assert_eq!(visual_columns_ceil("R/~{W}"), 3);
        assert!((visual_columns("V_{CC}") - 2.4).abs() < 1e-12);
        assert_eq!(visual_columns_ceil("V_{CC}"), 3);
        assert!((visual_columns("D^{+}") - 1.7).abs() < 1e-12);
        assert_eq!(visual_columns_ceil("D^{+}"), 2);
        assert!((visual_columns("V_{DDIO}") - 3.8).abs() < 1e-12);
        assert_eq!(visual_columns_ceil("V_{DDIO}"), 4);
        assert_eq!(visual_columns("~{}"), 0.0);
        assert_eq!(visual_columns_ceil("~{}"), 0);
    }
}
