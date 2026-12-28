//! `assist.ask`: the chat's question card (`docs/assistant-panel.md`
//! §3.4). The model asks the person what it needs to know before it
//! designs: one card with one or more questions, each a single choice
//! (options with a short plain explanation, one recommended), a multiple
//! choice, a number with its unit and range, or a short text. The card is
//! drawn with the same compact controls as a workflow's inputs; the
//! person answers on it, or in their own words in the composer, and the
//! answers come back to the model as the call's reply.
//!
//! The front door checks the card here and the window shows it; a window
//! without a chat (live MCP) answers `host.unavailable`, so an external
//! agent asks in its own conversation.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

/// The longest id, title, option value or recommended text, in bytes.
pub const MAX_LABEL: usize = 120;
/// The longest question text, explanation or `why`, in bytes.
pub const MAX_TEXT: usize = 600;
/// The most bytes the whole card may take as JSON: a bound for safe
/// handling, not a count of questions.
pub const MAX_CARD_BYTES: usize = 64 * 1024;
/// The longest short-text answer, in bytes.
pub const MAX_ANSWER: usize = 400;
/// The longest compact `specs` summary line on an option, in bytes.
pub const MAX_OPTION_SPECS: usize = 180;
/// The most `pros` or `cons` bullets allowed on one option.
pub const MAX_OPTION_BULLETS: usize = 4;
/// The longest single `pros` or `cons` bullet on an option, in bytes.
pub const MAX_OPTION_BULLET_BYTES: usize = 140;

/// `assist.ask`: put a question card in the chat and wait for the
/// person's answers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AskParams {
    /// The card's heading, a few plain words ("A few things first").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// One sentence under the heading on why these matter, in everyday
    /// words; may be left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The questions, in the order they show.
    pub questions: Vec<Question>,
}

/// One question on the card. (Its kind is flattened in, so unknown fields
/// cannot be refused here; the kind's tag is.)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Question {
    /// The key of its answer ("power").
    pub id: String,
    /// Its short label on the card ("Power").
    pub title: String,
    /// The question in plain words, shown under the label when given
    /// ("How will it get its power?").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(flatten)]
    pub kind: Kind,
}

/// What kind of answer a question takes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Kind {
    /// One of the options.
    Single {
        options: Vec<AskOption>,
        /// The option's value chosen until the person changes it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recommended: Option<String>,
    },
    /// Any of the options.
    Multiple {
        options: Vec<AskOption>,
        /// The options' values chosen until the person changes them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        recommended: Vec<String>,
    },
    /// A number, in `unit` ("minutes", "°C", "hours"), within `min` and
    /// `max` when given.
    Number {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        unit: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<Number>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<Number>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recommended: Option<Number>,
    },
    /// A short line of text.
    Text {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recommended: Option<String>,
    },
}

/// Where a candidate part option originates, rendered as a semantic pill badge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PartSourceBadge {
    LocalLibrary,
    SparksmithHub,
    ShippedLibrary,
    NewPart,
}

/// One option of a choice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AskOption {
    /// What the answer carries ("usb").
    pub value: String,
    /// What the card shows ("USB").
    pub title: String,
    /// A short plain explanation ("plugs into a phone charger").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub about: String,
    /// Compact technical specs line (e.g. `"SOT-23-5 · 5.5V/2A · 95% eff"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specs: Option<String>,
    /// Concise advantages of choosing this option (at most 4, each `<= 140` bytes).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pros: Vec<String>,
    /// Concise trade-offs or drawbacks of choosing this option (at most 4, each `<= 140` bytes).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cons: Vec<String>,
    /// Where this part comes from (`local_library`, `sparksmith_hub`, `shipped_library`, `new_part`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PartSourceBadge>,
}

impl AskOption {
    /// Whether this option carries rich part-comparison metadata beyond title & plain `about`.
    pub fn is_rich(&self) -> bool {
        self.specs.as_deref().is_some_and(|s| !s.trim().is_empty())
            || !self.pros.is_empty()
            || !self.cons.is_empty()
            || self.source.is_some()
    }
}

/// The reply of `assist.ask`: the card's id and how the person answered:
/// on the card (`answers`, by question id), in their own words in the chat
/// (`said`), or not at all (`skipped`: choose sensibly and say what).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AskReply {
    pub card: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub answers: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
}

impl AskParams {
    /// Whether the card can be shown: at least one question, ids unique
    /// and plain, every label and text bounded, choices with two options
    /// or more and unique values, recommended values among the options and
    /// numbers within their range. The reason names the question.
    pub fn check(&self) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_or(usize::MAX, |b| b.len());
        if bytes > MAX_CARD_BYTES {
            return Err(format!(
                "the card is {bytes} bytes; at most {MAX_CARD_BYTES}: shorten the texts"
            ));
        }
        if self.questions.is_empty() {
            return Err("give at least one question".into());
        }
        bounded(
            "title",
            self.title.as_deref().unwrap_or_default(),
            MAX_LABEL,
        )?;
        bounded("why", self.why.as_deref().unwrap_or_default(), MAX_TEXT)?;
        let mut ids: Vec<&str> = Vec::new();
        for question in &self.questions {
            let id = question.id.as_str();
            let plain = !id.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !plain || id.len() > MAX_LABEL {
                return Err(format!(
                    "question id \"{}\": use letters, digits, _ or -, at most {MAX_LABEL}",
                    cut(id)
                ));
            }
            if ids.contains(&id) {
                return Err(format!("question id \"{id}\" is used twice"));
            }
            ids.push(id);
            question.check().map_err(|why| format!("{id}: {why}"))?;
        }
        Ok(())
    }
}

impl Question {
    fn check(&self) -> Result<(), String> {
        if self.title.trim().is_empty() {
            return Err("give it a title".into());
        }
        bounded("title", &self.title, MAX_LABEL)?;
        bounded("text", self.text.as_deref().unwrap_or_default(), MAX_TEXT)?;
        match &self.kind {
            Kind::Single {
                options,
                recommended,
            } => {
                check_options(options)?;
                if let Some(value) = recommended {
                    known(options, value)?;
                }
            }
            Kind::Multiple {
                options,
                recommended,
            } => {
                check_options(options)?;
                for value in recommended {
                    known(options, value)?;
                }
            }
            Kind::Number {
                unit,
                min,
                max,
                recommended,
            } => {
                bounded("unit", unit, MAX_LABEL)?;
                let least = min.as_ref().and_then(Number::as_f64);
                let most = max.as_ref().and_then(Number::as_f64);
                if let (Some(least), Some(most)) = (least, most)
                    && least > most
                {
                    return Err(format!("min {least} is above max {most}"));
                }
                if let Some(n) = recommended.as_ref().and_then(Number::as_f64)
                    && (least.is_some_and(|l| n < l) || most.is_some_and(|m| n > m))
                {
                    return Err(format!("recommended {n} is outside min and max"));
                }
            }
            Kind::Text { recommended } => {
                bounded(
                    "recommended",
                    recommended.as_deref().unwrap_or_default(),
                    MAX_ANSWER,
                )?;
            }
        }
        Ok(())
    }
}

fn check_options(options: &[AskOption]) -> Result<(), String> {
    if options.len() < 2 {
        return Err("a choice needs two options or more".into());
    }
    let mut values: Vec<&str> = Vec::new();
    for option in options {
        if option.value.trim().is_empty() || option.title.trim().is_empty() {
            return Err("every option needs a value and a title".into());
        }
        bounded("option value", &option.value, MAX_LABEL)?;
        bounded("option title", &option.title, MAX_LABEL)?;
        bounded("option about", &option.about, MAX_TEXT)?;
        if let Some(specs) = &option.specs {
            bounded("option specs", specs, MAX_OPTION_SPECS)?;
        }
        check_bullets("option pros", &option.pros)?;
        check_bullets("option cons", &option.cons)?;
        if values.contains(&option.value.as_str()) {
            return Err(format!("option \"{}\" is listed twice", option.value));
        }
        values.push(&option.value);
    }
    Ok(())
}

fn check_bullets(what: &str, items: &[String]) -> Result<(), String> {
    if items.len() > MAX_OPTION_BULLETS {
        return Err(format!(
            "{what} has {} items; at most {MAX_OPTION_BULLETS}",
            items.len()
        ));
    }
    for item in items {
        if item.trim().is_empty() {
            return Err(format!("{what} entries must not be empty"));
        }
        bounded(what, item, MAX_OPTION_BULLET_BYTES)?;
    }
    Ok(())
}

fn known(options: &[AskOption], value: &str) -> Result<(), String> {
    if options.iter().any(|o| o.value == value) {
        Ok(())
    } else {
        Err(format!(
            "recommended \"{}\" is not one of its options",
            cut(value)
        ))
    }
}

fn bounded(what: &str, text: &str, most: usize) -> Result<(), String> {
    if text.len() > most {
        Err(format!("{what} is {} bytes; at most {most}", text.len()))
    } else {
        Ok(())
    }
}

/// `text` cut for an error message.
fn cut(text: &str) -> String {
    text.chars().take(40).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn params(value: Value) -> Result<AskParams, String> {
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    fn three() -> Value {
        json!({"title": "A few things first", "questions": [
            {"id": "power", "title": "Power", "type": "single",
             "options": [{"value": "usb", "title": "USB", "about": "plugs into a phone charger"},
                         {"value": "battery", "title": "Battery"}],
             "recommended": "usb"},
            {"id": "place", "title": "Where", "type": "multiple",
             "options": [{"value": "indoor", "title": "Indoors"}, {"value": "outdoor", "title": "Outdoors"}]},
            {"id": "every", "title": "How often", "type": "number", "unit": "minutes",
             "min": 1, "max": 1440, "recommended": 10}
        ]})
    }

    #[test]
    fn a_card_of_three_kinds_passes() -> Result<(), String> {
        params(three())?.check()
    }

    #[test]
    fn any_number_of_questions_passes_within_the_byte_bound() -> Result<(), String> {
        let questions: Vec<Value> = (0..40)
            .map(|i| json!({"id": format!("q{i}"), "title": "Name", "type": "text"}))
            .collect();
        params(json!({"questions": questions}))?.check()
    }

    #[test]
    fn a_bad_card_is_refused_naming_what() -> Result<(), String> {
        let cases = [
            (json!({"questions": []}), "at least one question"),
            (
                json!({"questions": [{"id": "a b", "title": "X", "type": "text"}]}),
                "letters, digits",
            ),
            (
                json!({"questions": [{"id": "a", "title": "X", "type": "text"},
                                     {"id": "a", "title": "Y", "type": "text"}]}),
                "used twice",
            ),
            (
                json!({"questions": [{"id": "a", "title": "X", "type": "single",
                    "options": [{"value": "x", "title": "X"}]}]}),
                "two options",
            ),
            (
                json!({"questions": [{"id": "a", "title": "X", "type": "single",
                    "options": [{"value": "x", "title": "X"}, {"value": "y", "title": "Y"}],
                    "recommended": "z"}]}),
                "not one of its options",
            ),
            (
                json!({"questions": [{"id": "a", "title": "X", "type": "number",
                    "min": 5, "max": 1}]}),
                "above max",
            ),
            (
                json!({"questions": [{"id": "a", "title": "X", "type": "number",
                    "min": 1, "max": 5, "recommended": 9}]}),
                "outside min and max",
            ),
        ];
        for (value, expected) in cases {
            let why = params(value.clone())?
                .check()
                .err()
                .ok_or(format!("{value} passed"))?;
            assert!(why.contains(expected), "{value}: {why}");
        }
        Ok(())
    }

    #[test]
    fn an_unknown_type_is_refused_by_its_schema() {
        assert!(
            params(json!({"questions": [{"id": "a", "title": "X", "type": "slider"}]})).is_err()
        );
    }

    #[test]
    fn rich_part_options_round_trip_and_pass_validation() -> Result<(), String> {
        let value = json!({
            "title": "Select key parts",
            "why": "Choose the preferred MCU and 3.3V buck regulator before schematic capture.",
            "questions": [
                {
                    "id": "buck",
                    "title": "3.3 V Buck Regulator",
                    "text": "Step down 5 V USB VBUS to 3.3 V (up to 1.5 A).",
                    "type": "single",
                    "recommended": "tps62840",
                    "options": [
                        {
                            "value": "tps62840",
                            "title": "TPS62840DLCR",
                            "about": "Ultra-low quiescent current buck already verified in your library",
                            "specs": "SOT-23-5 · 5.5V/2A · 95% eff",
                            "pros": ["In stock & verified footprint", "60 nA Iq for battery life"],
                            "cons": ["Higher unit cost than AP63203"],
                            "source": "local_library"
                        },
                        {
                            "value": "ap63203",
                            "title": "AP63203WU-7",
                            "about": "Compact synchronous buck from Sparksmith Hub",
                            "specs": "TSOT-26 · 32V/2A · 1.1 MHz",
                            "pros": ["Wide 32V input margin", "Low BOM cost"],
                            "cons": ["Higher quiescent current"],
                            "source": "sparksmith_hub"
                        },
                        {
                            "value": "ldo_shipped",
                            "title": "AMS1117-3.3",
                            "specs": "SOT-223 · 15V/1A · linear",
                            "pros": ["Simple 2-cap layout"],
                            "cons": ["~1.7W heat at 1A load"],
                            "source": "shipped_library"
                        },
                        {
                            "value": "custom_new",
                            "title": "MP2359DJ-LF-Z",
                            "specs": "TSOT-23-6 · 24V/1.2A · 1.4 MHz",
                            "pros": ["Small footprint"],
                            "cons": ["Needs new part generation"],
                            "source": "new_part"
                        }
                    ]
                }
            ]
        });
        let parsed = params(value)?;
        parsed.check()?;
        let round_trip: AskParams =
            serde_json::from_str(&serde_json::to_string(&parsed).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        assert_eq!(round_trip, parsed);
        let Kind::Single { options, .. } = &round_trip.questions[0].kind else {
            return Err("expected Single question".into());
        };
        assert_eq!(options[0].source, Some(PartSourceBadge::LocalLibrary));
        assert_eq!(options[1].source, Some(PartSourceBadge::SparksmithHub));
        assert_eq!(options[2].source, Some(PartSourceBadge::ShippedLibrary));
        assert_eq!(options[3].source, Some(PartSourceBadge::NewPart));
        assert!(options.iter().all(AskOption::is_rich));
        Ok(())
    }

    #[test]
    fn rich_option_bounds_are_enforced() -> Result<(), String> {
        let too_long_bullet = "a".repeat(MAX_OPTION_BULLET_BYTES + 1);
        let too_long_specs = "s".repeat(MAX_OPTION_SPECS + 1);
        let cases = [
            (
                json!({"questions": [{"id": "p", "title": "Part", "type": "single", "options": [
                    {"value": "a", "title": "A", "pros": ["1", "2", "3", "4", "5"]},
                    {"value": "b", "title": "B"}
                ]}]}),
                "at most 4",
            ),
            (
                json!({"questions": [{"id": "p", "title": "Part", "type": "single", "options": [
                    {"value": "a", "title": "A", "cons": ["1", "2", "3", "4", "5"]},
                    {"value": "b", "title": "B"}
                ]}]}),
                "at most 4",
            ),
            (
                json!({"questions": [{"id": "p", "title": "Part", "type": "single", "options": [
                    {"value": "a", "title": "A", "pros": [too_long_bullet]},
                    {"value": "b", "title": "B"}
                ]}]}),
                "at most 140",
            ),
            (
                json!({"questions": [{"id": "p", "title": "Part", "type": "single", "options": [
                    {"value": "a", "title": "A", "cons": [too_long_bullet]},
                    {"value": "b", "title": "B"}
                ]}]}),
                "at most 140",
            ),
            (
                json!({"questions": [{"id": "p", "title": "Part", "type": "single", "options": [
                    {"value": "a", "title": "A", "pros": ["   "]},
                    {"value": "b", "title": "B"}
                ]}]}),
                "must not be empty",
            ),
            (
                json!({"questions": [{"id": "p", "title": "Part", "type": "single", "options": [
                    {"value": "a", "title": "A", "specs": too_long_specs},
                    {"value": "b", "title": "B"}
                ]}]}),
                "option specs",
            ),
        ];
        for (value, expected) in cases {
            let why = params(value.clone())?
                .check()
                .err()
                .ok_or_else(|| format!("{value} passed"))?;
            assert!(why.contains(expected), "{value}: {why}");
        }
        assert!(
            params(
                json!({"questions": [{"id": "p", "title": "Part", "type": "single", "options": [
                    {"value": "a", "title": "A", "source": "unknown_origin"},
                    {"value": "b", "title": "B"}
                ]}]})
            )
            .is_err()
        );
        Ok(())
    }
}
