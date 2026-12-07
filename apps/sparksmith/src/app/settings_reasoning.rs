//! Settings › AI › Advanced, a model connection's reasoning: how a
//! request's reasoning level reaches this server (its control), and the
//! level a request gets when the harness names none. Data of the
//! connection (`EndpointSetting::reasoning`); a connection that never set
//! it sends what such a connection always has. Test connection says
//! whether the control works ([`check_words`]).
use crate::kit;
use sparksmith_assist::model::ReasoningCheck;
use sparksmith_assist::model::reasoning::{Budgets, Reasoning, ReasoningControl, ReasoningSetting};
use sparksmith_assist::settings::{EndpointSetting, Wire};

/// The kind of control, for the choice row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    None,
    Effort,
    TemplateFlag,
    Anthropic,
    Custom,
}

impl Kind {
    fn of(control: &ReasoningControl) -> Self {
        match control {
            ReasoningControl::None => Self::None,
            ReasoningControl::Effort { .. } => Self::Effort,
            ReasoningControl::TemplateFlag { .. } => Self::TemplateFlag,
            ReasoningControl::Anthropic => Self::Anthropic,
            ReasoningControl::Custom { .. } => Self::Custom,
        }
    }

    /// The control this kind starts as.
    fn start(self) -> ReasoningControl {
        match self {
            Self::None => ReasoningControl::None,
            Self::Effort => ReasoningControl::Effort {
                off_word: "none".into(),
            },
            Self::TemplateFlag => ReasoningControl::TemplateFlag {
                budget_field: None,
                budgets: Budgets::default(),
            },
            Self::Anthropic => ReasoningControl::Anthropic,
            Self::Custom => ReasoningControl::Custom {
                off: Default::default(),
                low: Default::default(),
                medium: Default::default(),
                high: Default::default(),
            },
        }
    }
}

/// The setting a connection without one has: what it always sent.
pub(super) fn current(d: &EndpointSetting) -> ReasoningSetting {
    d.reasoning.clone().unwrap_or_else(|| match d.provider {
        Wire::Anthropic => ReasoningSetting::anthropic(Reasoning::High),
        Wire::Openai => ReasoningSetting::none(),
        Wire::SparksmithAccount => ReasoningSetting {
            control: ReasoningControl::Effort {
                off_word: "none".into(),
            },
            default: Some(Reasoning::Low),
        },
    })
}

/// The rows; the draft's setting changes as the person edits it.
pub(super) fn rows(ui: &mut egui::Ui, d: &mut EndpointSetting) {
    let mut setting = current(d);
    let before = setting.clone();
    let kinds: Vec<(Kind, String)> = match d.provider {
        Wire::Anthropic => vec![
            (Kind::Anthropic, "Thinking and effort".to_owned()),
            (Kind::Custom, "Fields of your own".to_owned()),
            (Kind::None, "None".to_owned()),
        ],
        Wire::Openai => vec![
            (Kind::Effort, "Reasoning effort".to_owned()),
            (
                Kind::TemplateFlag,
                "Thinking switch in the chat template".to_owned(),
            ),
            (Kind::Custom, "Fields of your own".to_owned()),
            (Kind::None, "None".to_owned()),
        ],
        Wire::SparksmithAccount => vec![
            (Kind::Effort, "Reasoning effort".to_owned()),
            (Kind::Custom, "Fields of your own".to_owned()),
            (Kind::None, "None".to_owned()),
        ],
    };
    let mut kind = Kind::of(&setting.control);
    if kit::choice_row(ui, "Reasoning control", &mut kind, &kinds) {
        setting.control = kind.start();
    }
    let levels: Vec<(Option<Reasoning>, String)> =
        std::iter::once((None, "Only when asked".to_owned()))
            .chain(
                Reasoning::ALL
                    .into_iter()
                    .map(|l| (Some(l), level_words(l).to_owned())),
            )
            .collect();
    kit::choice_row(ui, "Usual reasoning", &mut setting.default, &levels);
    match &mut setting.control {
        ReasoningControl::Effort { off_word } => {
            kit::text_row(ui, "Word for off", off_word).on_hover_text(
                "What this server calls no reasoning: often none, sometimes minimal",
            );
        }
        ReasoningControl::TemplateFlag {
            budget_field,
            budgets,
        } => {
            let mut field = budget_field.clone().unwrap_or_default();
            if kit::text_row(ui, "Budget field", &mut field)
                .on_hover_text(
                    "Optional: the chat template argument that takes a token budget; empty: none is sent",
                )
                .changed()
            {
                *budget_field = (!field.trim().is_empty()).then(|| field.trim().to_owned());
            }
            if budget_field.is_some() {
                for (label, slot) in [
                    ("Budget at low", &mut budgets.low),
                    ("Budget at medium", &mut budgets.medium),
                    ("Budget at high", &mut budgets.high),
                ] {
                    budget_row(ui, label, slot);
                }
            }
        }
        ReasoningControl::Custom {
            off,
            low,
            medium,
            high,
        } => {
            for (level, fields) in [
                (Reasoning::Off, off),
                (Reasoning::Low, low),
                (Reasoning::Medium, medium),
                (Reasoning::High, high),
            ] {
                custom_row(ui, level, fields);
            }
        }
        ReasoningControl::None | ReasoningControl::Anthropic => {}
    }
    kit::hint(
        ui,
        "How a request's reasoning level reaches this server",
        "Each step of a workflow asks for off, low, medium or high; the usual level is for requests that ask for none. Test connection says whether the control works on this server.",
    );
    if setting != before {
        d.reasoning = Some(setting);
    }
}

/// A level in the person's words.
pub(super) fn level_words(level: Reasoning) -> &'static str {
    match level {
        Reasoning::Off => "Off",
        Reasoning::Low => "Low",
        Reasoning::Medium => "Medium",
        Reasoning::High => "High",
    }
}

/// An optional budget in tokens: empty for none.
fn budget_row(ui: &mut egui::Ui, label: &str, slot: &mut Option<u32>) {
    let mut text = slot.map(|n| n.to_string()).unwrap_or_default();
    let invalid = !text.trim().is_empty() && text.trim().parse::<u32>().is_err();
    let response = kit::checked_text_row(ui, label, &mut text, "tokens", invalid);
    if response.changed() {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            *slot = None;
        } else if let Ok(n) = trimmed.parse::<u32>() {
            *slot = Some(n);
        }
    }
}

/// One level's own fields as a JSON object; text that is not an object is
/// kept in the field, marked, and not stored.
fn custom_row(
    ui: &mut egui::Ui,
    level: Reasoning,
    fields: &mut serde_json::Map<String, serde_json::Value>,
) {
    let key = ui.scope_id().with(("reasoning-custom", level.word()));
    let stored = serde_json::to_string(fields).unwrap_or_default();
    let mut text: String = ui
        .data(|d| d.get_temp(key))
        .unwrap_or_else(|| stored.clone());
    let parsed = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.as_object().cloned());
    let label = format!("Fields at {}", level.word());
    kit::multiline_row(ui, &label, &mut text, parsed.is_none());
    match serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.as_object().cloned())
    {
        Some(object) => {
            *fields = object;
            ui.data_mut(|d| d.remove::<String>(key));
        }
        None => {
            kit::note(
                ui,
                "Write one JSON object, such as {\"top_k\": 20}; it is not kept until it is one.",
            );
            ui.data_mut(|d| d.insert_temp(key, text));
        }
    }
}

/// What Test connection says of the reasoning check.
pub(super) fn check_words(check: ReasoningCheck) -> (String, kit::Tone) {
    match check {
        ReasoningCheck::Works => (
            "Reasoning: works. None at off, some at high.".into(),
            kit::Tone::Note,
        ),
        ReasoningCheck::NoEffect => (
            "Reasoning: had no effect. The same at off and at high; try another reasoning control under Advanced.".into(),
            kit::Tone::Warning,
        ),
        ReasoningCheck::AlwaysOn => (
            "Reasoning: always on. The model reasoned even at off; try another reasoning control under Advanced.".into(),
            kit::Tone::Warning,
        ),
        ReasoningCheck::Refused(status) => (
            format!(
                "Reasoning: the server refused a request with this control ({status}); try another reasoning control under Advanced."
            ),
            kit::Tone::Warning,
        ),
    }
}
