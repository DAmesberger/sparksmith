//! The model's question card in the chat (`assist.ask`,
//! `docs/assistant-panel.md` §3.4): one compact card with the model's
//! questions, drawn with the workflow cards' controls
//! (`sparksmith_ui::chat_cards`). Recommended values are chosen when it
//! appears, so Enter through it accepts them. ↑↓ move over the current
//! question's options, Space chooses, Enter chooses and goes on (sending
//! after the last), Esc skips; a click chooses too. The person may answer
//! in their own words in the composer instead. Once answered the card is a
//! one-line summary.
use serde_json::{Map, Number, Value};
use sparksmith_automation::workflow::ask::{
    AskParams, Kind, MAX_ANSWER, PartSourceBadge, Question,
};
use sparksmith_ui::chat_cards as cards;

/// The card's heading when the model gives none.
const DEFAULT_TITLE: &str = "A few questions";

/// One question and what the person gave so far.
#[derive(Clone, Debug, PartialEq)]
pub struct Asked {
    pub question: Question,
    pub chosen: Vec<String>,
    pub text: String,
    pub error: Option<String>,
}

/// How a card was answered.
#[derive(Clone, Debug, PartialEq)]
pub enum Answered {
    /// On the card: the summary line ("Power: USB · Where: Outdoors").
    Card(String),
    /// In the person's own words in the composer.
    Said(String),
    /// Skipped: left to the assistant.
    Skipped,
    /// The turn stopped before an answer.
    Stopped,
}

/// The card in the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct QuestionCard {
    /// Its id, as `assist.ask` answered it.
    pub card: String,
    pub title: String,
    pub why: String,
    pub questions: Vec<Asked>,
    /// The question the keys are on, and the option lit in it.
    pub current: usize,
    pub lit: usize,
    pub answer: Option<Answered>,
}

/// What the person did on the card.
#[derive(Clone, Debug, PartialEq)]
pub enum Choice {
    /// Send: the answers by question id.
    Send(Map<String, Value>),
    Skip,
}

impl QuestionCard {
    /// The card `card` for `params`, its recommended values chosen.
    pub fn new(card: String, params: &AskParams) -> Self {
        let questions = params
            .questions
            .iter()
            .map(|question| {
                let (chosen, text) = match &question.kind {
                    Kind::Single { recommended, .. } => {
                        (recommended.iter().cloned().collect(), String::new())
                    }
                    Kind::Multiple { recommended, .. } => (recommended.clone(), String::new()),
                    Kind::Number { recommended, .. } => (
                        Vec::new(),
                        recommended
                            .as_ref()
                            .map(Number::to_string)
                            .unwrap_or_default(),
                    ),
                    Kind::Text { recommended } => {
                        (Vec::new(), recommended.clone().unwrap_or_default())
                    }
                };
                Asked {
                    question: question.clone(),
                    chosen,
                    text,
                    error: None,
                }
            })
            .collect();
        let mut made = Self {
            card,
            title: params
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_TITLE.to_owned()),
            why: params.why.clone().unwrap_or_default(),
            questions,
            current: 0,
            lit: 0,
            answer: None,
        };
        made.lit = made.first_lit(0);
        made
    }

    /// The option lit when the keys come to question `index`: its first
    /// chosen one, or the first.
    fn first_lit(&self, index: usize) -> usize {
        self.questions
            .get(index)
            .and_then(|asked| {
                options(&asked.question)?
                    .iter()
                    .position(|o| asked.chosen.contains(&o.value))
            })
            .unwrap_or(0)
    }

    /// Choose option `row` of question `index`: a single choice replaces,
    /// a multiple one toggles.
    fn choose(&mut self, index: usize, row: usize) {
        let Some(asked) = self.questions.get_mut(index) else {
            return;
        };
        let (multiple, value) = match &asked.question.kind {
            Kind::Single { options, .. } => (false, options.get(row)),
            Kind::Multiple { options, .. } => (true, options.get(row)),
            _ => return,
        };
        let Some(value) = value.map(|o| o.value.clone()) else {
            return;
        };
        asked.error = None;
        if !multiple {
            asked.chosen = vec![value];
        } else if asked.chosen.contains(&value) {
            asked.chosen.retain(|c| *c != value);
        } else {
            asked.chosen.push(value);
        }
    }

    /// The answers by question id, or `None` with each problem marked on
    /// its question.
    pub fn answers(&mut self) -> Option<Map<String, Value>> {
        let mut answers = Map::new();
        let mut ok = true;
        for asked in &mut self.questions {
            match value(asked) {
                Ok(value) => {
                    asked.error = None;
                    answers.insert(asked.question.id.clone(), value);
                }
                Err(why) => {
                    asked.error = Some(why);
                    ok = false;
                }
            }
        }
        ok.then_some(answers)
    }

    /// The answered card's line: each question's title and answer.
    pub fn summary(&self) -> String {
        self.questions
            .iter()
            .filter_map(|asked| {
                let shown = shown(asked);
                (!shown.is_empty()).then(|| format!("{}: {shown}", asked.question.title))
            })
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// Whether any question on this card carries rich part-comparison metadata.
    pub fn has_rich_options(&self) -> bool {
        self.questions.iter().any(|asked| {
            options(&asked.question)
                .is_some_and(|opts| opts.iter().any(|o| o.is_rich()))
        })
    }

    /// Whether every question has a recommended default (or is optional) and at
    /// least one choice question carries a `recommended` option, enabling a
    /// 1-click "Accept recommended" action.
    pub fn can_accept_recommended(&self) -> bool {
        let mut any_choice_rec = false;
        for asked in &self.questions {
            match &asked.question.kind {
                Kind::Single {
                    recommended: Some(_),
                    ..
                } => any_choice_rec = true,
                Kind::Multiple { recommended, .. } if !recommended.is_empty() => {
                    any_choice_rec = true;
                }
                Kind::Multiple { .. } => {}
                Kind::Number {
                    recommended: Some(_),
                    ..
                } => {}
                Kind::Text {
                    recommended: Some(r),
                } if !r.trim().is_empty() => {}
                Kind::Text { .. } if is_optional_text(&asked.question) => {}
                _ => return false,
            }
        }
        any_choice_rec
    }

    /// Reset every question on this card to its recommended default.
    pub fn select_recommended(&mut self) {
        for asked in &mut self.questions {
            asked.error = None;
            match &asked.question.kind {
                Kind::Single { recommended, .. } => {
                    asked.chosen = recommended.iter().cloned().collect();
                }
                Kind::Multiple { recommended, .. } => {
                    asked.chosen = recommended.clone();
                }
                Kind::Number { recommended, .. } => {
                    asked.text = recommended
                        .as_ref()
                        .map(Number::to_string)
                        .unwrap_or_default();
                }
                Kind::Text { recommended } => {
                    asked.text = recommended.clone().unwrap_or_default();
                }
            }
        }
    }
}

fn source_badge(badge: PartSourceBadge) -> cards::OptionSourceBadge {
    match badge {
        PartSourceBadge::LocalLibrary => cards::OptionSourceBadge::LocalLibrary,
        PartSourceBadge::SparksmithHub => cards::OptionSourceBadge::SparksmithHub,
        PartSourceBadge::ShippedLibrary => cards::OptionSourceBadge::ShippedLibrary,
        PartSourceBadge::NewPart => cards::OptionSourceBadge::NewPart,
    }
}

/// A choice question's options.
fn options(question: &Question) -> Option<&[sparksmith_automation::workflow::ask::AskOption]> {
    match &question.kind {
        Kind::Single { options, .. } | Kind::Multiple { options, .. } => Some(options),
        _ => None,
    }
}

/// What the person gave for `asked`, as its answer.
fn value(asked: &Asked) -> Result<Value, String> {
    let text = asked.text.trim();
    match &asked.question.kind {
        Kind::Single { .. } => asked
            .chosen
            .first()
            .map(|v| Value::String(v.clone()))
            .ok_or_else(|| "choose one".to_owned()),
        Kind::Multiple { .. } => Ok(Value::Array(
            asked.chosen.iter().cloned().map(Value::String).collect(),
        )),
        Kind::Number { min, max, unit, .. } => {
            let word = text.split_whitespace().next().unwrap_or_default();
            let n: f64 = word.parse().map_err(|_| "give a number".to_owned())?;
            if !n.is_finite() {
                return Err("give a number".into());
            }
            let unit = if unit.is_empty() {
                String::new()
            } else {
                format!(" {unit}")
            };
            if let Some(least) = min.as_ref().and_then(Number::as_f64)
                && n < least
            {
                return Err(format!("at least {least}{unit}"));
            }
            if let Some(most) = max.as_ref().and_then(Number::as_f64)
                && n > most
            {
                return Err(format!("at most {most}{unit}"));
            }
            let whole = n.fract() == 0.0 && n.abs() < 9.0e15;
            let number = if whole {
                Some(Number::from(n as i64))
            } else {
                Number::from_f64(n)
            };
            number
                .map(Value::Number)
                .ok_or_else(|| "give a number".into())
        }
        Kind::Text { .. } => {
            if text.is_empty() {
                if is_optional_text(&asked.question) {
                    Ok(Value::String(String::new()))
                } else {
                    Err("write a few words".into())
                }
            } else if text.len() > MAX_ANSWER {
                Err(format!("at most {MAX_ANSWER} characters"))
            } else {
                Ok(Value::String(text.to_owned()))
            }
        }
    }
}

/// Whether a short-text question may be left blank: either its `recommended`
/// value is explicitly empty (`""`) or its title/text marks it optional or
/// conditional ("optional", "leave blank", "if enclosing", "if any", etc.).
fn is_optional_text(question: &Question) -> bool {
    if matches!(&question.kind, Kind::Text { recommended: Some(r) } if r.trim().is_empty()) {
        return true;
    }
    let hay = match &question.text {
        Some(text) => format!("{} {text}", question.title).to_ascii_lowercase(),
        None => question.title.to_ascii_lowercase(),
    };
    const MARKERS: [&str; 9] = [
        "optional",
        "leave blank",
        "leave empty",
        "if any",
        "if applicable",
        "if needed",
        "if so",
        "(if ",
        "if you ",
    ];
    MARKERS.iter().any(|m| hay.contains(m))
}

/// `asked`'s answer as the summary shows it.
fn shown(asked: &Asked) -> String {
    match &asked.question.kind {
        Kind::Single { options, .. } | Kind::Multiple { options, .. } => options
            .iter()
            .filter(|o| asked.chosen.contains(&o.value))
            .map(|o| o.title.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        Kind::Number { unit, .. } => {
            let text = asked.text.trim();
            if text.is_empty() || unit.is_empty() || text.ends_with(unit.as_str()) {
                text.to_owned()
            } else {
                format!("{text} {unit}")
            }
        }
        Kind::Text { .. } => asked.text.trim().to_owned(),
    }
}

/// The field id of question `index` on `card`.
fn field_id(card: &str, index: usize) -> egui::Id {
    egui::Id::unique(("assistant-question", card, index))
}

/// Draw `card` inline in the chat sidebar; returns `(choice, expand_clicked)`.
/// `active`: the card the turn waits on.
pub fn show_inline(ui: &mut egui::Ui, card: &mut QuestionCard, active: bool) -> (Option<Choice>, bool) {
    if let Some(answer) = &card.answer {
        let (how, line) = match answer {
            Answered::Card(line) => ("Answered", line.clone()),
            Answered::Said(text) => ("Answered in the chat", text.clone()),
            Answered::Skipped => ("Skipped", "Left to the assistant".to_owned()),
            Answered::Stopped => ("Stopped", String::new()),
        };
        cards::card(ui, &card.title, how, |ui| {
            if !line.is_empty() {
                cards::note(ui, &line);
            }
        });
        return (None, false);
    }
    let title = card.title.clone();
    let variant = if card.has_rich_options() {
        cards::CardVariant::Decision
    } else {
        cards::CardVariant::Plain
    };
    cards::card_with_expand(ui, variant, &title, "", true, |ui| {
        show_body(ui, card, active, false)
    })
}

/// Draw `card` inside a spacious expanded [`sparksmith_ui::ui_kit::Window`]:
/// uses wide side-by-side comparison cards for rich part options and leaves
/// `Esc` to the enclosing window so pressing `Esc` returns cleanly to chat.
pub fn show_expanded_body(
    ui: &mut egui::Ui,
    card: &mut QuestionCard,
    active: bool,
) -> Option<Choice> {
    if card.answer.is_some() {
        return None;
    }
    show_body(ui, card, active, true)
}

fn show_body(
    ui: &mut egui::Ui,
    card: &mut QuestionCard,
    active: bool,
    wide: bool,
) -> Option<Choice> {
    let ctx = ui.ctx().clone();
    let fields: Vec<egui::Id> = (0..card.questions.len())
        .map(|i| field_id(&card.card, i))
        .collect();
    let first_wait_key = egui::Id::unique(("assistant-question-shown", &card.card));
    let first_wait = active && !ctx.data(|d| d.get_temp::<bool>(first_wait_key).unwrap_or(false));
    if first_wait {
        ctx.data_mut(|d| d.insert_temp(first_wait_key, true));
        focus_current(&ctx, card, &fields);
    }
    let focused = ctx.memory(|m| m.focused());
    let mut choice = None;
    let mut advance = false;
    if active && !wide {
        match focused {
            None => {
                let nav = cards::QuestionNav::take(ui);
                if nav.escape {
                    choice = Some(Choice::Skip);
                }
                let count = card
                    .questions
                    .get(card.current)
                    .and_then(|a| options(&a.question))
                    .map_or(0, <[_]>::len);
                if count > 0 {
                    if nav.up {
                        card.lit = card.lit.saturating_sub(1);
                    }
                    if nav.down {
                        card.lit = (card.lit + 1).min(count - 1);
                    }
                    let single = card
                        .questions
                        .get(card.current)
                        .is_some_and(|a| matches!(a.question.kind, Kind::Single { .. }));
                    if nav.space || (nav.enter && single) {
                        card.choose(card.current, card.lit);
                    }
                }
                advance |= nav.enter;
            }
            Some(id) if fields.contains(&id) => {
                if cards::QuestionNav::escape(ui) {
                    choice = Some(Choice::Skip);
                }
            }
            // The composer, or another field: the person types elsewhere.
            Some(_) => {}
        }
    }
    let mut send = false;
    let mut accept_recommended = false;
    if !card.why.is_empty() {
        let formatted = format_why_bullets(&card.why);
        crate::assistant::markdown(ui, &formatted);
    }
    let current = card.current;
    let lit = card.lit;
    let mut clicked = None;
    for (index, asked) in card.questions.iter_mut().enumerate() {
        let id = fields[index];
        let error = asked.error.clone();
        let invalid = error.is_some();
        let Asked {
            question,
            chosen,
            text,
            error: own_error,
        } = asked;
        cards::question_row(ui, &question.title, error.as_deref(), |ui| {
            ui.vertical(|ui| {
                if let Some(words) = question.text.as_deref().filter(|w| !w.is_empty()) {
                    cards::note(ui, words);
                }
                let response = match &question.kind {
                    Kind::Single { options, .. } | Kind::Multiple { options, .. } => {
                        let multiple = matches!(question.kind, Kind::Multiple { .. });
                        let recommended_many: Vec<String> = match &question.kind {
                            Kind::Multiple { recommended, .. } => recommended.clone(),
                            Kind::Single { recommended, .. } => {
                                recommended.iter().cloned().collect()
                            }
                            _ => Vec::new(),
                        };
                        let rows: Vec<cards::QuestionOption<'_>> = options
                            .iter()
                            .map(|o| cards::QuestionOption {
                                value: &o.value,
                                title: &o.title,
                                about: &o.about,
                                specs: o.specs.as_deref(),
                                pros: &o.pros,
                                cons: &o.cons,
                                source: o.source.map(source_badge),
                                recommended: recommended_many.contains(&o.value),
                            })
                            .collect();
                        let lit = (active && !wide && index == current).then_some(lit);
                        let row = if wide {
                            cards::question_options_wide(ui, &rows, chosen, multiple, lit)
                        } else {
                            cards::question_options(ui, &rows, chosen, multiple, lit)
                        };
                        if let Some(row) = row {
                            clicked = Some((index, row));
                        }
                        None
                    }
                    Kind::Number { unit, .. } => {
                        Some(cards::number_input(ui, id, text, unit, invalid))
                    }
                    Kind::Text { .. } => {
                        Some(cards::text_input(ui, id, text, false, MAX_ANSWER, invalid))
                    }
                };
                if let Some(response) = response {
                    if response.changed() {
                        *own_error = None;
                    }
                    if response.gained_focus() {
                        clicked = Some((index, usize::MAX));
                    }
                    if active && !wide && cards::entered(ui, &response) {
                        advance = true;
                    }
                }
            });
        });
    }
    if let Some((index, row)) = clicked {
        card.current = index;
        if row != usize::MAX {
            card.lit = row;
            card.choose(index, row);
        }
    }
    let show_accept_rec = card.has_rich_options() && card.can_accept_recommended();
    if show_accept_rec {
        match cards::footer(
            ui,
            &[
                cards::FooterButton::new("Skip"),
                cards::FooterButton::new("Accept recommended"),
                cards::FooterButton::primary("Answer"),
            ],
        ) {
            Some(0) => choice = Some(Choice::Skip),
            Some(1) => accept_recommended = true,
            Some(2) => send = true,
            _ => {}
        }
    } else {
        match cards::footer(
            ui,
            &[
                cards::FooterButton::new("Skip"),
                cards::FooterButton::primary("Answer"),
            ],
        ) {
            Some(0) => choice = Some(Choice::Skip),
            Some(1) => send = true,
            _ => {}
        }
    }
    if accept_recommended && choice.is_none() {
        card.select_recommended();
        send = true;
    }
    if advance && choice.is_none() {
        if card.current + 1 < card.questions.len() {
            card.current += 1;
            card.lit = card.first_lit(card.current);
            focus_current(&ctx, card, &fields);
        } else {
            send = true;
        }
    }
    if send && choice.is_none() {
        match card.answers() {
            Some(answers) => {
                card.answer = Some(Answered::Card(card.summary()));
                choice = Some(Choice::Send(answers));
            }
            // Go to the first question to fix.
            None => {
                if let Some(bad) = card.questions.iter().position(|a| a.error.is_some()) {
                    card.current = bad;
                    card.lit = card.first_lit(bad);
                    focus_current(&ctx, card, &fields);
                }
            }
        }
    }
    if choice == Some(Choice::Skip) {
        card.answer = Some(Answered::Skipped);
    }
    choice
}

/// Give the keyboard to the current question: its field, or else the card
/// itself (out of the composer), so the keys reach its options.
fn focus_current(ctx: &egui::Context, card: &QuestionCard, fields: &[egui::Id]) {
    let typed = card
        .questions
        .get(card.current)
        .is_some_and(|a| options(&a.question).is_none());
    match fields.get(card.current) {
        Some(id) if typed => ctx.memory_mut(|m| m.request_focus(*id)),
        _ => {
            if let Some(id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
        }
    }
}

/// Expand inline ` • ` separators in a question card's `why` summary into
/// newline-separated markdown bullets so plans scan cleanly one item per line.
fn format_why_bullets(why: &str) -> std::borrow::Cow<'_, str> {
    if !why.contains(" • ") {
        return std::borrow::Cow::Borrowed(why);
    }
    let mut out = String::with_capacity(why.len() + 16);
    let mut in_code = false;
    for (idx, line) in why.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            out.push_str(line);
            continue;
        }
        if in_code || !line.contains(" • ") {
            out.push_str(line);
            continue;
        }
        let mut first = true;
        for part in line.split(" • ") {
            let item = part
                .trim()
                .strip_prefix("• ")
                .or_else(|| part.trim().strip_prefix("- "))
                .unwrap_or_else(|| part.trim())
                .trim();
            if item.is_empty() {
                continue;
            }
            if !first {
                out.push('\n');
            }
            if first && item.ends_with(':') {
                out.push_str(item);
            } else {
                out.push_str("- ");
                out.push_str(item);
            }
            first = false;
        }
    }
    std::borrow::Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn card() -> Result<QuestionCard, serde_json::Error> {
        let params: AskParams = serde_json::from_value(json!({"questions": [
            {"id": "power", "title": "Power", "type": "single",
             "options": [{"value": "usb", "title": "USB"}, {"value": "battery", "title": "Battery"}],
             "recommended": "usb"},
            {"id": "place", "title": "Where", "type": "multiple",
             "options": [{"value": "in", "title": "Indoors"}, {"value": "out", "title": "Outdoors"}],
             "recommended": ["out"]},
            {"id": "every", "title": "How often", "type": "number", "unit": "minutes",
             "min": 1, "max": 60, "recommended": 10},
            {"id": "name", "title": "Name", "type": "text"}
        ]}))?;
        Ok(QuestionCard::new("card-1".into(), &params))
    }

    #[test]
    fn recommended_values_are_chosen_and_answers_read_back() -> Result<(), serde_json::Error> {
        let mut card = card()?;
        assert_eq!(card.title, DEFAULT_TITLE);
        // The text question has no recommendation: it must be filled.
        assert!(card.answers().is_none());
        assert_eq!(
            card.questions[3].error.as_deref(),
            Some("write a few words")
        );
        card.questions[3].text = "Greenhouse".into();
        card.choose(1, 0);
        let answers = card.answers();
        assert_eq!(
            answers.map(Value::Object),
            Some(
                json!({"power": "usb", "place": ["out", "in"], "every": 10, "name": "Greenhouse"})
            )
        );
        assert_eq!(
            card.summary(),
            "Power: USB · Where: Indoors, Outdoors · How often: 10 minutes · Name: Greenhouse"
        );
        Ok(())
    }

    #[test]
    fn a_number_outside_its_range_is_marked() -> Result<(), serde_json::Error> {
        let mut card = card()?;
        card.questions[2].text = "90".into();
        card.questions[3].text = "x".into();
        assert!(card.answers().is_none());
        assert_eq!(
            card.questions[2].error.as_deref(),
            Some("at most 60 minutes")
        );
        card.questions[2].text = "2.5 minutes".into();
        assert_eq!(
            card.answers().and_then(|a| a.get("every").cloned()),
            Some(json!(2.5))
        );
        Ok(())
    }

    #[test]
    fn optional_and_conditional_text_questions_allow_blank() -> Result<(), serde_json::Error> {
        let params: AskParams = serde_json::from_value(json!({"questions": [
            {"id": "mount", "title": "Mounting", "type": "single",
             "options": [{"value": "bare", "title": "Bare PCB"}, {"value": "box", "title": "Box"}],
             "recommended": "bare"},
            {"id": "size", "title": "Box size (if boxed)", "type": "text"},
            {"id": "notes", "title": "Notes", "type": "text", "recommended": ""}
        ]}))?;
        let mut card = QuestionCard::new("card-2".into(), &params);
        let answers = card.answers();
        assert_eq!(
            answers.map(Value::Object),
            Some(json!({"mount": "bare", "size": "", "notes": ""}))
        );
        assert_eq!(card.summary(), "Mounting: Bare PCB");
        Ok(())
    }

    #[test]
    fn format_why_bullets_splits_inline_bullet_runs() {
        let plain = "- Parts: ESP32\n- Board: 30x45 mm";
        assert_eq!(format_why_bullets(plain).as_ref(), plain);

        let inline = "Parts: AP2112K-3.3, USB-C • Power: 5V → 3.3V • Board: 30×45 mm 2-layer";
        assert_eq!(
            format_why_bullets(inline).as_ref(),
            "- Parts: AP2112K-3.3, USB-C\n- Power: 5V → 3.3V\n- Board: 30×45 mm 2-layer"
        );

        let prefixed = "Plan summary: • Parts: U1 • Layers: 2L";
        assert_eq!(
            format_why_bullets(prefixed).as_ref(),
            "Plan summary:\n- Parts: U1\n- Layers: 2L"
        );
    }
}
