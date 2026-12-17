//! `fields`: a form over the object at `at`, each field read from and
//! answered by its id. Typed text commits when the field gives up the
//! keyboard (Enter, Tab, a click elsewhere), checked against its kind:
//! refused text is marked under the field and never answered.
use super::{Draw, read, shown};
use crate::chat_cards::{ChoiceOption, Field};
use egui::Ui;
use serde_json::Value;
use sparksmith_items::{Column, ItemAnswer, ValueKind};

/// Bytes of a text value a field takes.
const MAX_TEXT: usize = 2000;

pub(super) fn show(ui: &mut Ui, draw: &mut Draw<'_, '_>, at: &str, fields: &[Column], data: &Value, suffix: &str) {
    let object = read(data, at);
    for column in fields {
        let key = format!("{}{suffix}", column.id);
        let held = draw.state.answer.fields.get(&key).cloned().unwrap_or_else(|| object[&column.id].clone());
        let editable = column.editable && draw.live();
        let error = draw.state.refused.get(&key).cloned();
        let heading = Field { title: &column.title, help: "", optional: false };
        // A toggle is its own label; every other field has its title above.
        let changed = if column.kind == ValueKind::Toggle {
            ui.add_enabled_ui(editable, |ui| control(ui, draw, column, &key, &held)).inner
        } else {
            crate::chat_cards::field(ui, &heading, error.as_deref(), |ui| {
                ui.add_enabled_ui(editable, |ui| control(ui, draw, column, &key, &held)).inner
            })
        };
        if let Some(value) = changed {
            let mut change = ItemAnswer::default();
            change.fields.insert(key.clone(), value);
            draw.change(&key, change);
        }
    }
}

/// One field's control; the value it commits this frame.
fn control(ui: &mut Ui, draw: &mut Draw<'_, '_>, column: &Column, key: &str, held: &Value) -> Option<Value> {
    let id = ui.make_persistent_id(("field", key));
    match column.kind {
        ValueKind::Toggle => {
            let mut on = held.as_bool().unwrap_or(false);
            let changed = crate::kit::checkbox(ui, &column.title, &mut on).changed();
            changed.then_some(Value::Bool(on))
        }
        ValueKind::Choice => {
            let options: Vec<ChoiceOption<'_>> = column.options.iter().map(|o| ChoiceOption { value: o, title: o }).collect();
            let mut chosen: Vec<String> = held.as_str().map(|s| vec![s.to_owned()]).unwrap_or_default();
            let changed = crate::chat_cards::choice_input(ui, id, &options, &mut chosen, false, false);
            changed.then(|| chosen.first().map_or(Value::Null, |c| Value::String(c.clone())))
        }
        ValueKind::Text | ValueKind::Number => {
            let mut text = draw.state.typed.get(key).cloned().unwrap_or_else(|| shown(held));
            let invalid = draw.state.refused.contains_key(key);
            let response = if column.kind == ValueKind::Number {
                crate::chat_cards::number_input(ui, id, &mut text, "", invalid)
            } else {
                crate::chat_cards::text_input(ui, id, &mut text, false, MAX_TEXT, invalid)
            };
            if draw.item.active && !draw.state.focused {
                draw.state.focused = true;
                response.request_focus();
            }
            draw.state.typed.insert(key.to_owned(), text.clone());
            if !response.lost_focus() || text == shown(held) {
                return None;
            }
            match checked(column, &text) {
                Ok(value) => {
                    draw.state.refused.remove(key);
                    draw.state.typed.remove(key);
                    Some(value)
                }
                Err(why) => {
                    draw.state.refused.insert(key.to_owned(), why);
                    None
                }
            }
        }
        // Its host, a link the person opens in their own browser.
        ValueKind::Link => {
            match held.as_str().and_then(|url| super::table::link_host(url).map(|host| (url, host))) {
                Some((url, host)) => {
                    let name = format!("{}: {host}", column.title);
                    let response = ui.link(host);
                    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, &name));
                    if response.on_hover_text(url).clicked() {
                        draw.host.open_link(url);
                    }
                }
                None => {
                    crate::chat_cards::line(ui, &shown(held));
                }
            }
            None
        }
        // Shown, never edited.
        ValueKind::State | ValueKind::Evidence | ValueKind::Object => {
            crate::chat_cards::line(ui, &shown(held));
            None
        }
    }
}

/// `text` as a value of `column`'s kind, or why it is not one.
pub(super) fn checked(column: &Column, text: &str) -> Result<Value, String> {
    let text = text.trim();
    match column.kind {
        ValueKind::Number => {
            let n = crate::kit::fields::parse_number(text).ok_or_else(|| format!("{}: give a number", column.title))?;
            Ok(number(n))
        }
        ValueKind::Choice => column
            .options
            .iter()
            .find(|o| o.as_str() == text)
            .map(|o| Value::String(o.clone()))
            .ok_or_else(|| format!("{}: one of {}", column.title, column.options.join(", "))),
        ValueKind::Toggle => match text {
            "on" | "yes" | "true" => Ok(Value::Bool(true)),
            "off" | "no" | "false" => Ok(Value::Bool(false)),
            _ => Err(format!("{}: on or off", column.title)),
        },
        ValueKind::Text if text.is_empty() => Err(format!("{}: give some text", column.title)),
        ValueKind::Text if text.len() > MAX_TEXT => Err(format!("{}: at most {MAX_TEXT} bytes", column.title)),
        ValueKind::Text => Ok(Value::String(text.to_owned())),
        ValueKind::State | ValueKind::Evidence | ValueKind::Object | ValueKind::Link => Err(format!("{} is not edited", column.title)),
    }
}

/// A number as the contract carries it: an integer as an integer, any
/// other as the text of its shortest decimal form.
fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 { Value::from(n as i64) } else { Value::String(format!("{n}")) }
}
