//! How a connection turns a request's reasoning level ([`Reasoning`]) into
//! its server's own request fields. The level is the app's: the harness
//! picks it per step ([`crate::harness::HarnessProfile::reasoning`], a
//! policy method's `reasoning`). The control is the person's, per
//! connection (Settings › AI). No server is configured from here and no
//! model or server is named: a control is data.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
pub use sparksmith_automation::workflow::plugin::Reasoning;

/// Bytes of one custom level's JSON.
pub const MAX_CUSTOM_BYTES: usize = 4 * 1024;
/// Request fields a custom level may not set: they are the request itself.
const RESERVED: [&str; 4] = ["model", "messages", "tools", "stream"];
/// Characters of a field name or effort word a control names.
const MAX_WORD: usize = 64;

/// The request fields that carry the level, by kind of server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "control", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReasoningControl {
    /// Nothing is sent; the level is recorded only.
    None,
    /// `reasoning_effort`: the level's word, and for off `off_word` (a
    /// server's own word for none: `none` or `minimal`).
    Effort {
        #[serde(default = "none_word")]
        off_word: String,
    },
    /// `chat_template_kwargs.enable_thinking`: false at off, else true;
    /// with `budget_field`, that field of `chat_template_kwargs` gets the
    /// level's budget in tokens where one is set.
    TemplateFlag {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget_field: Option<String>,
        #[serde(default, skip_serializing_if = "Budgets::is_empty")]
        budgets: Budgets,
    },
    /// The Messages API: off sends neither; another level sends adaptive
    /// thinking (when the model takes it) and `output_config.effort`.
    Anthropic,
    /// A JSON object per level, merged into the request body last.
    Custom {
        #[serde(default)]
        off: Map<String, Value>,
        #[serde(default)]
        low: Map<String, Value>,
        #[serde(default)]
        medium: Map<String, Value>,
        #[serde(default)]
        high: Map<String, Value>,
    },
}

fn none_word() -> String {
    "none".into()
}

/// A token budget per level above off; none: the server's own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budgets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high: Option<u32>,
}

impl Budgets {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn of(&self, level: Reasoning) -> Option<u32> {
        match level {
            Reasoning::Off => None,
            Reasoning::Low => self.low,
            Reasoning::Medium => self.medium,
            Reasoning::High => self.high,
        }
    }
}

/// A connection's reasoning: its control and the level a request gets when
/// the harness names none (`None`: nothing is sent unless asked).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReasoningSetting {
    #[serde(flatten)]
    pub control: ReasoningControl,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Reasoning>,
}

impl ReasoningSetting {
    /// Sends nothing, whatever is asked.
    pub fn none() -> Self {
        Self {
            control: ReasoningControl::None,
            default: None,
        }
    }

    /// The Messages API at `default`.
    pub fn anthropic(default: Reasoning) -> Self {
        Self {
            control: ReasoningControl::Anthropic,
            default: Some(default),
        }
    }

    /// The level a request gets: the one it asks, else the default.
    pub fn level(&self, asked: Option<Reasoning>) -> Option<Reasoning> {
        asked.or(self.default)
    }

    /// Every rule a setting keeps; the first broken one, named.
    pub fn check(&self) -> Result<(), String> {
        let word = |w: &str, what: &str| {
            let ok = !w.is_empty()
                && w.len() <= MAX_WORD
                && w.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b));
            if ok {
                Ok(())
            } else {
                Err(format!("reasoning: {what} {w:?} is not a field name"))
            }
        };
        match &self.control {
            ReasoningControl::None | ReasoningControl::Anthropic => Ok(()),
            ReasoningControl::Effort { off_word } => word(off_word, "the word for off"),
            ReasoningControl::TemplateFlag { budget_field, .. } => budget_field
                .as_deref()
                .map_or(Ok(()), |f| word(f, "the budget field")),
            ReasoningControl::Custom {
                off,
                low,
                medium,
                high,
            } => {
                for (level, fields) in [
                    ("off", off),
                    ("low", low),
                    ("medium", medium),
                    ("high", high),
                ] {
                    let bytes = serde_json::to_vec(fields).map_or(usize::MAX, |b| b.len());
                    if bytes > MAX_CUSTOM_BYTES {
                        return Err(format!(
                            "reasoning: the fields for {level} take {bytes} bytes; at most {MAX_CUSTOM_BYTES}"
                        ));
                    }
                    if let Some(key) = RESERVED.iter().find(|k| fields.contains_key(**k)) {
                        return Err(format!(
                            "reasoning: the fields for {level} may not set {key:?}, which is the request itself"
                        ));
                    }
                }
                Ok(())
            }
        }
    }

    /// Put `level` (already resolved, [`Self::level`]) into `body` as this
    /// control sends it; `adaptive`: the model takes adaptive thinking. The
    /// fields set, for the record.
    pub fn apply(&self, body: &mut Value, level: Option<Reasoning>, adaptive: bool) -> Value {
        self.apply_with_budget(body, level, adaptive, None)
    }

    /// Like [`Self::apply`], also applying an optional generic per-request
    /// `max_reasoning_tokens` cap where the server's control supports a token
    /// budget (`TemplateFlag` via `chat_template_kwargs`, non-adaptive
    /// `Anthropic` via `thinking.budget_tokens`).
    pub fn apply_with_budget(
        &self,
        body: &mut Value,
        level: Option<Reasoning>,
        adaptive: bool,
        max_reasoning_tokens: Option<u32>,
    ) -> Value {
        let Some(level) = level else {
            return Value::Object(Map::new());
        };
        let mut sent = Map::new();
        match &self.control {
            ReasoningControl::None => {}
            ReasoningControl::Effort { off_word } => {
                let word = match level {
                    Reasoning::Off => off_word.as_str(),
                    other => other.word(),
                };
                sent.insert("reasoning_effort".into(), Value::from(word));
            }
            ReasoningControl::TemplateFlag {
                budget_field,
                budgets,
            } => {
                let mut kwargs = Map::new();
                kwargs.insert(
                    "enable_thinking".into(),
                    Value::from(level != Reasoning::Off),
                );
                if level != Reasoning::Off {
                    let level_budget = budgets.of(level);
                    let effective_budget = match (level_budget, max_reasoning_tokens) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                    if let Some(n) = effective_budget {
                        let field = budget_field
                            .as_deref()
                            .unwrap_or("thinking_budget")
                            .to_owned();
                        kwargs.insert(field, Value::from(n));
                    }
                }
                sent.insert("chat_template_kwargs".into(), Value::Object(kwargs));
            }
            ReasoningControl::Anthropic => {
                if level != Reasoning::Off {
                    if adaptive {
                        sent.insert("thinking".into(), serde_json::json!({"type": "adaptive"}));
                    } else if let Some(budget) = max_reasoning_tokens {
                        sent.insert(
                            "thinking".into(),
                            serde_json::json!({"type": "enabled", "budget_tokens": budget}),
                        );
                    }
                    sent.insert(
                        "output_config".into(),
                        serde_json::json!({"effort": level.word()}),
                    );
                }
            }
            ReasoningControl::Custom {
                off,
                low,
                medium,
                high,
            } => {
                sent = match level {
                    Reasoning::Off => off,
                    Reasoning::Low => low,
                    Reasoning::Medium => medium,
                    Reasoning::High => high,
                }
                .clone();
            }
        }
        let sent = Value::Object(sent);
        merge(body, &sent);
        sent
    }
}

/// `patch` merged into `body`: objects field by field, anything else
/// replaced.
fn merge(body: &mut Value, patch: &Value) {
    match (body, patch) {
        (Value::Object(body), Value::Object(patch)) => {
            for (key, value) in patch {
                match body.get_mut(key) {
                    Some(old) if old.is_object() && value.is_object() => merge(old, value),
                    _ => {
                        body.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (body, patch) => *body = patch.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body() -> Value {
        json!({"model": "m", "messages": [], "chat_template_kwargs": {"keep": 1}})
    }

    fn sent(setting: &ReasoningSetting, level: Option<Reasoning>, adaptive: bool) -> Value {
        let mut b = body();
        setting.apply(&mut b, setting.level(level), adaptive);
        b
    }

    #[test]
    fn each_control_puts_each_level_where_its_server_reads_it() {
        use Reasoning::*;
        let effort = ReasoningSetting {
            control: ReasoningControl::Effort {
                off_word: "minimal".into(),
            },
            default: None,
        };
        assert_eq!(
            sent(&effort, None, false),
            body(),
            "nothing asked, no default"
        );
        assert_eq!(
            sent(&effort, Some(Off), false)["reasoning_effort"],
            "minimal"
        );
        for l in [Low, Medium, High] {
            assert_eq!(sent(&effort, Some(l), false)["reasoning_effort"], l.word());
        }

        let flag = ReasoningSetting {
            control: ReasoningControl::TemplateFlag {
                budget_field: Some("thinking_budget".into()),
                budgets: Budgets {
                    low: Some(512),
                    medium: None,
                    high: Some(8192),
                },
            },
            default: Some(Medium),
        };
        // The template's other arguments are kept.
        assert_eq!(
            sent(&flag, Some(Off), false)["chat_template_kwargs"],
            json!({"keep": 1, "enable_thinking": false})
        );
        assert_eq!(
            sent(&flag, None, false)["chat_template_kwargs"],
            json!({"keep": 1, "enable_thinking": true}),
            "the default, medium, without a budget"
        );
        assert_eq!(
            sent(&flag, Some(High), false)["chat_template_kwargs"],
            json!({"keep": 1, "enable_thinking": true, "thinking_budget": 8192})
        );

        let anthropic = ReasoningSetting::anthropic(High);
        let at_high = sent(&anthropic, None, true);
        assert_eq!(at_high["thinking"], json!({"type": "adaptive"}));
        assert_eq!(at_high["output_config"], json!({"effort": "high"}));
        assert!(sent(&anthropic, None, false).get("thinking").is_none());
        let off = sent(&anthropic, Some(Off), true);
        assert!(off.get("thinking").is_none() && off.get("output_config").is_none());

        assert_eq!(sent(&ReasoningSetting::none(), Some(High), true), body());

        let custom = ReasoningSetting {
            control: ReasoningControl::Custom {
                off: Map::new(),
                low: Map::new(),
                medium: Map::new(),
                high: json!({"chat_template_kwargs": {"enable_thinking": true}, "top_k": 20})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            },
            default: None,
        };
        let high = sent(&custom, Some(High), false);
        assert_eq!(
            high["chat_template_kwargs"],
            json!({"keep": 1, "enable_thinking": true})
        );
        assert_eq!(high["top_k"], 20);
        assert_eq!(sent(&custom, Some(Low), false), body());
    }

    #[test]
    fn a_custom_level_is_bounded_and_may_not_be_the_request() {
        let with = |high: Value| ReasoningSetting {
            control: ReasoningControl::Custom {
                off: Map::new(),
                low: Map::new(),
                medium: Map::new(),
                high: high.as_object().cloned().unwrap_or_default(),
            },
            default: None,
        };
        assert_eq!(with(json!({"top_k": 20})).check(), Ok(()));
        for key in RESERVED {
            let why = with(json!({key: 1})).check().err().unwrap_or_default();
            assert!(why.contains(key), "{why}");
        }
        let big = with(json!({"x": "y".repeat(MAX_CUSTOM_BYTES)}));
        assert!(big.check().is_err_and(|w| w.contains("at most 4096")));
        let bad_word = ReasoningSetting {
            control: ReasoningControl::Effort {
                off_word: "no ne".into(),
            },
            default: None,
        };
        assert!(bad_word.check().is_err());
    }

    #[test]
    fn a_setting_reads_as_written() -> Result<(), serde_json::Error> {
        let text = r#"{"control": "template_flag", "default": "medium"}"#;
        let setting: ReasoningSetting = serde_json::from_str(text)?;
        assert_eq!(
            setting,
            ReasoningSetting {
                control: ReasoningControl::TemplateFlag {
                    budget_field: None,
                    budgets: Budgets::default(),
                },
                default: Some(Reasoning::Medium),
            }
        );
        let effort: ReasoningSetting = serde_json::from_str(r#"{"control": "effort"}"#)?;
        assert_eq!(
            effort.control,
            ReasoningControl::Effort {
                off_word: "none".into()
            }
        );
        assert!(serde_json::from_str::<ReasoningSetting>(r#"{"control": "magic"}"#).is_err());
        Ok(())
    }
}
