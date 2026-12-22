//! What the model is sent of a conversation (`docs/assistant-panel.md`
//! §6.5, slice K1). The person's transcript never changes; only the
//! history the model reads shrinks, deterministically and without a model
//! request except for the last resort.
//!
//! - **Small replies.** A tool reply over [`Policy::reply_chars`] is
//!   shortened as JSON ([`shrink`]): long lists keep their first items and
//!   say how many more, long texts are cut, deep objects are counted. The
//!   reply says it was shortened and how to ask for less.
//! - **No re-sending of bulky replies.** A reply over
//!   [`Policy::bulky_chars`] that the model has read and moved past (older
//!   than the last [`Policy::keep_rounds`] rounds of calls) is replaced by
//!   a stub naming the call that made it, so the model asks again if it
//!   needs it. They are cleared together once [`Policy::batch_chars`] have
//!   piled up, so the prompt cache is rebuilt rarely.
//! - **Condensing (K1).** When the estimated prompt passes
//!   [`Policy::trigger`] of the model's context, every earlier reply is
//!   cleared the same way and a kept record ([`record`]) of what was asked
//!   and built (ids, designators, revisions) is put in front. At a turn
//!   boundary, if the prompt is still above [`Policy::target`], the earlier
//!   turns' prose is summarised by the model into that record
//!   ([`summarise`]).
use crate::model::{Message, ModelReply, ModelRequest, Part, Role, StopReason};
use serde_json::{Map, Value};

/// Marks a cleared reply; never cleared again.
pub const STUB: &str = "[Cleared";
/// Marks the kept record at the head of the history.
pub const RECORD: &str = "[Kept record";
/// Threshold (bytes) above which a `describe` (especially `detail: "full"`)
/// reply is capped/summarized with a warning to use `detail: "input"` or `def`.
pub const DESCRIBE_FULL_WARN_BYTES: usize = 20_000;
/// Default message stride (2 tool-call rounds = 4 messages) between KV-cache
/// prefix-watermark advances in [`clear_settled_with_watermark`].
pub const DEFAULT_WATERMARK_STRIDE_MESSAGES: usize = 4;

/// How much of the conversation the model is sent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Policy {
    /// Characters of one tool reply the model reads, at most.
    pub reply_chars: usize,
    /// Within [`Policy::reply_chars`], what the model's context leaves room
    /// for; none: the characters alone.
    pub reply_context: Option<ReplyContext>,
    /// The last rounds of calls (a request's calls and their replies) whose
    /// replies always stay.
    pub keep_rounds: usize,
    /// A reply at least this long is cleared once it is older.
    pub bulky_chars: usize,
    /// Older bulky replies are cleared together once their JSON strings occupy this many bytes.
    pub batch_chars: usize,
    /// Condense when the prompt passes this share of the context.
    pub trigger: f64,
    /// Summarise earlier prose when, cleared, it is still above this share.
    pub target: f64,
    /// The context the shares are of, at most: every request re-sends the
    /// conversation, so on a model with a very large context the trigger
    /// is of this working size, not of the whole context.
    pub window_tokens: u64,
    /// Tokens a turn may spend after its last change (or its start, or the
    /// last nudge) with no edit or action succeeding before the harness
    /// nudges the model to act or ask the person. The turn goes on.
    pub nudge_tokens: u64,
}

/// How much of the context's free room one tool reply may take, so several
/// large replies in a row still leave room to answer.
#[derive(Clone, Copy, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyContext {
    /// Share of the context kept free of replies for the model's answer.
    pub answer_share: f64,
    /// Share of the room left beside it that one reply may take.
    pub reply_share: f64,
    /// A reply may always take this many characters (a datasheet page),
    /// while that leaves the next request its least room to answer and the
    /// margin for text denser than the estimate.
    pub least_chars: usize,
}

impl Policy {
    /// Characters the next tool reply may have on a model with
    /// `context_tokens`, when the conversation already takes `used_tokens`.
    /// A reply over it is shortened by the profile's strategy; the note
    /// that says so always fits.
    pub fn reply_limit(&self, context_tokens: u64, used_tokens: u64) -> usize {
        let Some(share) = self.reply_context else {
            return self.reply_chars;
        };
        let room = context_tokens.saturating_sub(used_tokens);
        let answer = (context_tokens as f64 * share.answer_share) as u64;
        let part = (room.saturating_sub(answer) as f64 * share.reply_share) as u64;
        let chars =
            |tokens| usize::try_from(crate::usage::estimated_bytes(tokens)).unwrap_or(usize::MAX);
        let kept = crate::run::MIN_OUTPUT_ROOM.saturating_add(crate::run::ESTIMATE_MARGIN);
        let most = chars(room.saturating_sub(kept));
        self.reply_chars
            .min(chars(part).max(share.least_chars))
            .min(most.max(CUT_NOTE.len()))
    }

    /// The tokens the notes of `calls` more replies take at least.
    pub(crate) fn notes_tokens(calls: usize) -> u64 {
        crate::usage::estimated_tokens((CUT_NOTE.len() as u64).saturating_mul(calls as u64))
    }

    /// Nothing shortened or cleared: the conversation as it grew (what the
    /// chat did before K1), for comparisons.
    pub const KEEP_ALL: Self = Self {
        reply_chars: crate::MAX_RESULT_CHARS,
        reply_context: None,
        keep_rounds: usize::MAX,
        bulky_chars: usize::MAX,
        batch_chars: usize::MAX,
        trigger: f64::INFINITY,
        target: f64::INFINITY,
        window_tokens: u64::MAX,
        nudge_tokens: u64::MAX,
    };

    /// The context the trigger and the target are shares of.
    pub fn window(&self, context_tokens: u64) -> u64 {
        context_tokens.min(self.window_tokens)
    }
}

/// What one condensing did, for the chat's divider row.
#[derive(Clone, Debug, PartialEq)]
pub struct Condensed {
    /// Tool replies cleared.
    pub cleared: usize,
    /// Earlier person turns summarised (0 when only replies were cleared).
    pub turns: usize,
    /// Estimated prompt tokens before and after.
    pub before_tokens: u64,
    pub after_tokens: u64,
    /// The kept record, when one was written.
    pub record: Option<String>,
}

// ---------------------------------------------------------------------------
// Shortening one reply

/// Catalog pages already have server-side pagination. Keep their contracts
/// and approvals whole when a profile shortens other tool replies — EXCEPT
/// giant `describe(detail: "full")` schema bombs (> [`DESCRIBE_FULL_WARN_BYTES`]),
/// which are capped with an actionable warning to use `detail: "input"` or `def`.
pub(crate) fn reply_text(verb: &str, args: &Value, mut value: Value, budget: usize) -> String {
    match verb {
        crate::verbs::DESCRIBE => {
            complete_permissions(&mut value);
            let whole = value.to_string();
            if whole.len() > DESCRIBE_FULL_WARN_BYTES {
                let cap = budget.clamp(4_000, DESCRIBE_FULL_WARN_BYTES);
                if let Value::Object(map) = &mut value {
                    map.insert(
                        "_warning".into(),
                        Value::String(format!(
                            "describe response exceeded {} bytes ({} bytes); capped to save context. Use detail: \"input\" or request a single \"def\" name instead of detail: \"full\".",
                            DESCRIBE_FULL_WARN_BYTES,
                            whole.len()
                        )),
                    );
                }
                return shrink(&value, cap);
            }
            return whole;
        }
        crate::verbs::FIND => {}
        crate::verbs::QUERY if args["name"] == "project.schema" => {
            if let Some(entries) = value.get_mut("matches").and_then(Value::as_array_mut) {
                for entry in entries {
                    complete_permissions(entry);
                }
            }
        }
        _ => return shrink(&value, budget),
    }
    value.to_string()
}

/// Append actionable recovery hints to common malformed/invalid tool error
/// payloads so models fix argument errors in 1 turn instead of stalling.
pub(crate) fn enrich_tool_error(verb: &str, input: &Value, error: &mut Value) {
    let Some(map) = error.as_object_mut() else {
        return;
    };
    if map.contains_key("hint") {
        return;
    }
    let code = map
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let msg = map
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    let mut hint: Option<&'static str> = None;

    if verb == crate::verbs::APPLY
        && let Some(ops) = input.get("operations").and_then(Value::as_array)
    {
        for op in ops {
            let op_name = op.get("op").and_then(Value::as_str).unwrap_or_default();
            let params = &op["params"];
            if op_name == "library.generate_part" {
                if params.get("scope").and_then(Value::as_str) == Some("project")
                    || msg.contains("scope")
                {
                    hint = Some(
                        "Invalid GeneratorScope: use \"scope\": \"component\" (full schematic symbol + footprint) or \"scope\": \"package\" (footprint only); \"project\" is not valid.",
                    );
                    break;
                }
                if params.get("generator").and_then(Value::as_str) == Some("wire-to-board")
                    || msg.contains("wire-to-board")
                    || code.contains("invalid_input")
                {
                    hint = Some(
                        "Query library.generators {\"text\": \"wire-to-board\"} (or matching family) and use a shipped \"preset\" instead of hand-guessing pitch/tab/tail dimensions.",
                    );
                    break;
                }
            } else if op_name == "layout.autoroute"
                && (params.get("prefer_floorplan").is_some() || params.get("profile").is_some())
            {
                hint = Some(
                    "Pass {\"behavior\": {\"prefer_floorplan\": true}} (never top-level prefer_floorplan or profile) and send layout.autoroute alone.",
                );
                break;
            }
        }
    } else if verb == crate::verbs::QUERY
        && input.get("name").and_then(Value::as_str) == Some("project.issues")
    {
        let scope_kind = input["params"]["scope"]["kind"].as_str();
        if matches!(scope_kind, Some("schematic" | "board")) || msg.contains("scope") {
            hint = Some(
                "Use {\"scope\": {\"kind\": \"all\"}} or {\"scope\": {\"kind\": \"area\", \"area\": \"schematic\"|\"board\"}} (not {\"kind\": \"schematic\"}).",
            );
        }
    } else if verb == crate::verbs::QUERY
        && input.get("name").and_then(Value::as_str) == Some("project.inspect")
        && input["params"].get("path").is_some()
    {
        hint = Some("project.inspect takes {\"at\": \"/project/instances\"} (not \"path\").");
    }

    if let Some(hint_text) = hint {
        map.insert("hint".into(), Value::String(hint_text.to_owned()));
    }
}

/// Older full contracts omit some gate metadata. Show the catalog's own
/// declarations on those model-facing views, leaving definition pages and
/// ordinary tool results alone.
fn complete_permissions(entry: &mut Value) {
    if entry.get("schema").is_none() || entry.get("class").is_none() || entry.get("reach").is_some()
    {
        return;
    }
    let Some(meta) = entry["name"]
        .as_str()
        .and_then(sparksmith_automation::session::metadata::find)
    else {
        return;
    };
    entry["person"] = serde_json::json!(meta.person);
    entry["reach"] = serde_json::json!(meta.reach.iter().collect::<Vec<_>>());
    if meta.takes_path {
        entry["asks_with_path"] = Value::Bool(true);
    }
}

/// Ends a reply no shortening made fit.
const CUT_NOTE: &str =
    "… [cut: the reply exceeded the chat's reply limit; ask for a narrower view]";

/// `value` as text of at most `budget` characters: as it is when it fits,
/// else shortened as JSON, saying so.
pub fn shrink(value: &Value, budget: usize) -> String {
    let whole = value.to_string();
    if whole.len() <= budget {
        return whole;
    }
    // Ever tighter: items per list, characters per text, depth.
    const STEPS: [(usize, usize, usize); 6] = [
        (12, 400, 8),
        (6, 200, 6),
        (4, 120, 5),
        (3, 80, 4),
        (2, 60, 3),
        (1, 40, 2),
    ];
    let note = |shown: usize| {
        format!(
            "shortened from {} to about {shown} characters: lists keep their first items, long texts and deep objects are cut. Ask a narrower query (a filter, a limit, project.inspect {{\"at\": \"/path\"}}) for the rest",
            whole.len()
        )
    };
    for (items, chars, depth) in STEPS {
        let mut cut = cut_value(value, items, chars, depth);
        let shown = cut.to_string().len();
        mark(&mut cut, note(shown));
        let text = cut.to_string();
        if text.len() <= budget {
            return text;
        }
    }
    let (prefix_bytes, suffix) = if budget >= CUT_NOTE.len() {
        (budget.saturating_sub(200), CUT_NOTE)
    } else {
        // Preserve a prefix even when the profile leaves room only for an ellipsis.
        let marker = match budget {
            0 => "",
            1 | 2 => ".",
            _ => "…",
        };
        (budget - marker.len(), marker)
    };
    let mut text = whole;
    text.truncate(text.floor_char_boundary(prefix_bytes));
    text.push_str(suffix);
    text
}

fn mark(value: &mut Value, note: String) {
    match value {
        Value::Object(map) => {
            map.insert("_shortened".into(), Value::String(note));
        }
        other => {
            let inner = std::mem::take(other);
            let mut map = Map::new();
            map.insert("_shortened".into(), Value::String(note));
            map.insert("value".into(), inner);
            *other = Value::Object(map);
        }
    }
}

fn cut_value(value: &Value, items: usize, chars: usize, depth: usize) -> Value {
    match value {
        Value::String(text) if text.len() > chars => {
            let mut end = chars;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            Value::String(format!("{}… ({} characters)", &text[..end], text.len()))
        }
        Value::Array(list) => {
            if depth == 0 {
                return Value::String(format!("[{} items]", list.len()));
            }
            let mut out: Vec<Value> = list
                .iter()
                .take(items)
                .map(|v| cut_value(v, items, chars, depth - 1))
                .collect();
            if list.len() > items {
                out.push(Value::String(format!("… {} more", list.len() - items)));
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            if depth == 0 {
                return Value::String(format!("{{{} keys}}", map.len()));
            }
            Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), cut_value(v, items, chars, depth - 1)))
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// Clearing older replies

/// The index from which replies always stay: the start of the last
/// `keep_rounds` rounds of calls.
fn kept_from(history: &[Message], keep_rounds: usize) -> usize {
    if keep_rounds == usize::MAX {
        return 0;
    }
    let mut rounds = 0;
    for (i, message) in history.iter().enumerate().rev() {
        let calls = message.role == Role::Assistant
            && message
                .content
                .iter()
                .any(|p| matches!(p, Part::ToolCall { .. }));
        if calls {
            rounds += 1;
            if rounds >= keep_rounds {
                return i;
            }
        }
    }
    0
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    Rehearsed,
    Committed,
    Performed,
    Unconfirmed,
}

impl Effect {
    fn label(self) -> &'static str {
        match self {
            Self::Rehearsed => "Rehearsed",
            Self::Committed => "Committed",
            Self::Performed => "Performed",
            Self::Unconfirmed => "No change confirmed",
        }
    }
}

fn revision(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

#[derive(Clone, Copy)]
struct Intent {
    edit_or_action: bool,
    dry_run: bool,
    expected: Option<u64>,
    asked: bool,
}

impl Intent {
    fn new(verb: &str, input: &Value) -> Self {
        Self {
            edit_or_action: matches!(verb, "apply" | "act"),
            dry_run: input["dry_run"] == true,
            expected: revision(&input["expected_revision"]),
            asked: verb == "show"
                && matches!(input["name"].as_str(), Some("assist.ask" | "assist.offer")),
        }
    }

    fn effect(self, result: &Value) -> Effect {
        if self.dry_run || result["dry_run"] == true {
            return Effect::Rehearsed;
        }
        if self.asked {
            return Effect::Performed;
        }
        if !self.edit_or_action {
            return Effect::Unconfirmed;
        }
        let changes = &result["changes"];
        let changed_objects = ["added", "removed", "changed"].iter().any(|key| {
            changes[*key].as_object().is_some_and(|map| {
                map.values()
                    .any(|ids| ids.as_array().is_some_and(|list| !list.is_empty()))
            })
        });
        if changed_objects
            || changes["fields"]
                .as_array()
                .is_some_and(|fields| !fields.is_empty())
            || self
                .expected
                .zip(revision(&result["revision"]))
                .is_some_and(|(before, after)| after > before)
        {
            Effect::Committed
        } else if result["saved_path"].is_string()
            || result["exported_path"].is_string()
            || result["records_written"]
                .as_u64()
                .is_some_and(|count| count > 0)
            || (result["output"].is_string()
                && result["files"]
                    .as_array()
                    .is_some_and(|files| !files.is_empty()))
        {
            Effect::Performed
        } else {
            Effect::Unconfirmed
        }
    }
}

pub(super) fn made_progress(verb: &str, input: &Value, result: &Value) -> bool {
    matches!(
        Intent::new(verb, input).effect(result),
        Effect::Committed | Effect::Performed
    )
}

struct RecordedCall {
    label: String,
    intent: Intent,
}

fn calls_by_id(history: &[Message]) -> std::collections::HashMap<String, RecordedCall> {
    let mut calls = std::collections::HashMap::new();
    for message in history {
        for part in &message.content {
            if let Part::ToolCall {
                id, name, input, ..
            } = part
            {
                calls.insert(
                    id.clone(),
                    RecordedCall {
                        label: format!("{name} {}", clip(input.to_string(), 240)),
                        intent: Intent::new(name, input),
                    },
                );
            }
        }
    }
    calls
}

const KEPT: &str = "It gave:";

fn stub(call: Option<&RecordedCall>, reply: &str) -> String {
    let chars = reply.len();
    let mut kept = String::new();
    if let Some(call) = call.filter(|c| c.intent.edit_or_action) {
        let value = serde_json::from_str(reply).unwrap_or(Value::Null);
        let effect = call.intent.effect(&value);
        let mut facts = Vec::new();
        facts_of(&value, 0, &mut facts);
        kept = format!(" {}. {KEPT} {}.", effect.label(), facts.join(", "));
    }
    let label = call.map_or("a call", |c| c.label.as_str());
    format!(
        "{STUB}: the reply to {label} ({chars} characters) was read and cleared to save context.{kept} Call it again if you need it.]"
    )
}

/// Clear the replies before `from` that `clear` picks; how many, and the
/// characters saved.
fn clear_before(
    history: &mut [Message],
    from: usize,
    clear: impl Fn(&str) -> bool,
) -> (usize, usize) {
    let calls = calls_by_id(history);
    let (mut count, mut saved) = (0, 0);
    for message in history.iter_mut().take(from) {
        for part in &mut message.content {
            if let Part::ToolResult {
                call_id,
                text,
                images,
                ..
            } = part
                && !text.starts_with(STUB)
                && clear(text)
            {
                let replaced = stub(calls.get(call_id.as_str()), text);
                saved += text.len().saturating_sub(replaced.len());
                *text = replaced;
                images.clear();
                count += 1;
            }
        }
    }
    (count, saved)
}

/// Bytes that a plain UTF-8 string occupies in the request JSON,
/// including its quotes. Count escapes without allocating another string.
fn json_string_bytes(text: &str) -> usize {
    text.bytes().fold(2usize, |bytes, byte| {
        let encoded = match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0x00..=0x1f => 6,
            _ => 1,
        };
        bytes.saturating_add(encoded)
    })
}

/// Canonical key for a `describe` tool input so identical schema requests match
/// regardless of JSON object key order.
fn canonical_describe_key(input: &Value) -> String {
    fn canonical(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut pairs: Vec<(&String, &Value)> = map.iter().collect();
                pairs.sort_by_key(|(a, _)| *a);
                let mut out = Map::new();
                for (k, v) in pairs {
                    out.insert(k.clone(), canonical(v));
                }
                Value::Object(out)
            }
            Value::Array(list) => Value::Array(list.iter().map(canonical).collect()),
            other => other.clone(),
        }
    }
    canonical(input).to_string()
}

/// Replace earlier duplicate `describe` replies when the same canonical schema
/// query appears again later in `history`, regardless of JSON key order.
fn dedup_repeated_describes(history: &mut [Message]) -> usize {
    let mut describe_keys: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut last_for_key: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for message in history.iter() {
        for part in &message.content {
            if let Part::ToolCall {
                id, name, input, ..
            } = part
                && name == "describe"
            {
                let key = canonical_describe_key(input);
                describe_keys.insert(id.clone(), key.clone());
                last_for_key.insert(key, id.clone());
            }
        }
    }
    if describe_keys.len() <= last_for_key.len() {
        return 0;
    }
    let mut cleared = 0usize;
    for message in history.iter_mut() {
        for part in &mut message.content {
            if let Part::ToolResult {
                call_id,
                text,
                images,
                error,
            } = part
                && !*error
                && !text.starts_with(STUB)
                && let Some(key) = describe_keys.get(call_id.as_str())
                && last_for_key.get(key.as_str()) != Some(call_id)
            {
                let chars = text.len();
                *text = format!(
                    "{STUB}: earlier duplicate describe {} ({chars} characters) superseded by a later identical call.]",
                    clip(key.clone(), 160)
                );
                images.clear();
                cleared += 1;
            }
        }
    }
    cleared
}

struct DocumentCall {
    entry: &'static str,
    document: Option<String>,
    page_spec: Option<String>,
    outline: bool,
}

fn document_call(verb: &str, input: &Value) -> Option<DocumentCall> {
    let (entry, params) = if verb == "query" {
        let entry = match input["name"].as_str()? {
            "assist.document_text" => "assist.document_text",
            "assist.document_page" => "assist.document_page",
            _ => return None,
        };
        (entry, &input["params"])
    } else {
        let entry = match verb {
            "assist.document_text" => "assist.document_text",
            "assist.document_page" => "assist.document_page",
            _ => return None,
        };
        (entry, input)
    };
    let document = params["document"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let outline = entry == "assist.document_text" && params["outline"] == true;
    let page_spec = if entry == "assist.document_page" {
        params["page"].as_u64().map(|p| format!("page {p}"))
    } else if outline {
        Some("outline".to_owned())
    } else if let Some(pages) = params["pages"].as_str().filter(|s| !s.trim().is_empty()) {
        Some(format!("pages {pages}"))
    } else if let Some(arr) = params["pages"].as_array().filter(|a| !a.is_empty()) {
        let list: Vec<String> = arr.iter().map(|v| v.to_string()).collect();
        Some(format!("pages {}", list.join(", ")))
    } else {
        None
    };
    Some(DocumentCall {
        entry,
        document,
        page_spec,
        outline,
    })
}

fn document_stub(call: &DocumentCall, reply: &str, image_count: usize) -> String {
    let parsed = serde_json::from_str::<Value>(reply).ok();
    let doc = call
        .document
        .as_deref()
        .or_else(|| parsed.as_ref().and_then(|v| v["document"].as_str()))
        .filter(|s| !s.trim().is_empty());
    let fallback_page = parsed
        .as_ref()
        .and_then(|v| v["page"].as_u64())
        .map(|p| format!("page {p}"));
    let page_spec = call.page_spec.as_deref().or(fallback_page.as_deref());
    let what = match (doc, page_spec) {
        (Some(doc), Some(pages)) => format!("datasheet {doc} ({pages})"),
        (Some(doc), None) => format!("datasheet {doc}"),
        (None, Some(pages)) => format!("datasheet ({pages})"),
        (None, None) => "datasheet page".to_owned(),
    };
    let size = match image_count {
        0 => format!("{} characters", reply.len()),
        1 => format!("{} characters, 1 image", reply.len()),
        n => format!("{} characters, {n} images", reply.len()),
    };
    format!(
        "{STUB}: {what} ({size}) was read and cleared to save context. Call {} again if you need it.]",
        call.entry
    )
}

/// Clear read-only datasheet page replies (`assist.document_text`,
/// `assist.document_page`) once the model has already read them and moved on
/// to a subsequent assistant tool call or reply (older than 1 round), so raw
/// datasheet pages and rendered page images do not accumulate across later
/// turns.
fn clear_settled_documents(history: &mut [Message]) -> usize {
    let Some(last_assistant) = history.iter().rposition(|m| m.role == Role::Assistant) else {
        return 0;
    };
    let mut doc_calls: std::collections::HashMap<String, DocumentCall> =
        std::collections::HashMap::new();
    for message in history.iter().take(last_assistant) {
        for part in &message.content {
            if let Part::ToolCall {
                id, name, input, ..
            } = part
                && let Some(call) = document_call(name, input)
            {
                doc_calls.insert(id.clone(), call);
            }
        }
    }
    if doc_calls.is_empty() {
        return 0;
    }
    let mut cleared = 0usize;
    for message in history.iter_mut().take(last_assistant) {
        for part in &mut message.content {
            if let Part::ToolResult {
                call_id,
                text,
                images,
                error,
            } = part
                && !*error
                && !text.starts_with(STUB)
                && let Some(call) = doc_calls.get(call_id.as_str())
                && (!images.is_empty() || (!call.outline && text.len() > SMALL_REPLY))
            {
                let image_count = images.len();
                *text = document_stub(call, text, image_count);
                images.clear();
                cleared += 1;
            }
        }
    }
    cleared
}

/// Stride-aligned KV-cache prefix watermark for [`clear_settled_with_watermark`].
///
/// Guarantees that `history[0..watermark]` stays **100% byte-identical** across
/// turns between explicit stride checkpoints (and across every turn after a
/// checkpoint advances), preventing retroactive prefix mutations from collapsing
/// Anthropic / vLLM prompt-cache hit rates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrefixWatermark {
    watermark: usize,
    stride_messages: usize,
}

impl Default for PrefixWatermark {
    fn default() -> Self {
        Self::new(DEFAULT_WATERMARK_STRIDE_MESSAGES)
    }
}

impl PrefixWatermark {
    pub const fn new(stride_messages: usize) -> Self {
        Self {
            watermark: 0,
            stride_messages: if stride_messages == 0 {
                1
            } else {
                stride_messages
            },
        }
    }

    /// Current frozen prefix length (`history[0..watermark()]` is never mutated).
    pub const fn watermark(&self) -> usize {
        self.watermark
    }

    /// Reset watermark after an explicit mid-step fold or turn-boundary summary
    /// that rewrote `history` from index `0`.
    pub fn reset(&mut self) {
        self.watermark = 0;
    }
}

/// Clear older bulky replies strictly inside the newly crossed stride window
/// `[watermark..aligned_target]`, keeping `history[0..old_watermark]`
/// byte-identical so upstream KV-cache hit rates remain high (`>= 90%`).
pub fn clear_settled_with_watermark(
    history: &mut [Message],
    policy: &Policy,
    state: &mut PrefixWatermark,
) -> usize {
    if policy.keep_rounds == usize::MAX {
        return 0;
    }
    if state.watermark > history.len() {
        state.watermark = 0;
    }
    let from = kept_from(history, policy.keep_rounds);
    if from <= state.watermark {
        return 0;
    }
    let span = from - state.watermark;
    let aligned_span = (span / state.stride_messages) * state.stride_messages;
    if aligned_span == 0 {
        return 0;
    }
    let target = state.watermark + aligned_span;
    let start = state.watermark;

    let mut cleared = 0usize;
    // 1. Deduplicate repeated `describe` replies strictly inside `[start..target]`.
    let mut describe_keys: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut last_for_key: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for message in &history[start..target] {
        for part in &message.content {
            if let Part::ToolCall {
                id, name, input, ..
            } = part
                && name == "describe"
            {
                let key = canonical_describe_key(input);
                describe_keys.insert(id.clone(), key.clone());
                last_for_key.insert(key, id.clone());
            }
        }
    }
    if describe_keys.len() > last_for_key.len() {
        for message in &mut history[start..target] {
            for part in &mut message.content {
                if let Part::ToolResult {
                    call_id,
                    text,
                    images,
                    error,
                } = part
                    && !*error
                    && !text.starts_with(STUB)
                    && let Some(key) = describe_keys.get(call_id.as_str())
                    && last_for_key.get(key.as_str()) != Some(call_id)
                {
                    let chars = text.len();
                    *text = format!(
                        "{STUB}: earlier duplicate describe {} ({chars} characters) superseded by a later identical call.]",
                        clip(key.clone(), 160)
                    );
                    images.clear();
                    cleared += 1;
                }
            }
        }
    }

    // 2. Clear settled datasheet page replies strictly inside `[start..target]`.
    let mut doc_calls: std::collections::HashMap<String, DocumentCall> =
        std::collections::HashMap::new();
    for message in &history[start..target] {
        for part in &message.content {
            if let Part::ToolCall {
                id, name, input, ..
            } = part
                && let Some(call) = document_call(name, input)
            {
                doc_calls.insert(id.clone(), call);
            }
        }
    }
    if !doc_calls.is_empty() {
        for message in &mut history[start..target] {
            for part in &mut message.content {
                if let Part::ToolResult {
                    call_id,
                    text,
                    images,
                    error,
                } = part
                    && !*error
                    && !text.starts_with(STUB)
                    && let Some(call) = doc_calls.get(call_id.as_str())
                    && (!images.is_empty() || (!call.outline && text.len() > SMALL_REPLY))
                {
                    let image_count = images.len();
                    *text = document_stub(call, text, image_count);
                    images.clear();
                    cleared += 1;
                }
            }
        }
    }

    // 3. Clear bulky replies in `[start..target]` once enough bytes piled up.
    let mut piled = 0usize;
    let batch_ready = history[start..target]
        .iter()
        .flat_map(|m| &m.content)
        .any(|part| {
            let Part::ToolResult { text, .. } = part else {
                return false;
            };
            if text.len() < policy.bulky_chars || text.starts_with(STUB) {
                return false;
            }
            piled = piled.saturating_add(json_string_bytes(text));
            piled >= policy.batch_chars
        });
    if batch_ready {
        let calls = calls_by_id(&history[..target]);
        for message in &mut history[start..target] {
            for part in &mut message.content {
                if let Part::ToolResult {
                    call_id,
                    text,
                    images,
                    ..
                } = part
                    && !text.starts_with(STUB)
                    && text.len() >= policy.bulky_chars
                {
                    let replaced = stub(calls.get(call_id.as_str()), text);
                    *text = replaced;
                    images.clear();
                    cleared += 1;
                }
            }
        }
    }

    // Advance the frozen prefix watermark so `[0..target]` is never mutated again.
    state.watermark = target;
    cleared
}

/// Clear older bulky replies once enough have piled up: how many were
/// cleared (0 when they were left).
pub fn clear_settled(history: &mut [Message], policy: &Policy) -> usize {
    if policy.keep_rounds == usize::MAX {
        return 0;
    }
    let deduped = dedup_repeated_describes(history);
    let docs = clear_settled_documents(history);
    let from = kept_from(history, policy.keep_rounds);
    let mut piled = 0usize;
    let batch_ready = history
        .iter()
        .take(from)
        .flat_map(|m| &m.content)
        .any(|part| {
            let Part::ToolResult { text, .. } = part else {
                return false;
            };
            if text.len() < policy.bulky_chars || text.starts_with(STUB) {
                return false;
            }
            piled = piled.saturating_add(json_string_bytes(text));
            piled >= policy.batch_chars
        });
    if !batch_ready {
        return deduped + docs;
    }
    deduped + docs + clear_before(history, from, |text| text.len() >= policy.bulky_chars).0
}

/// Replies this short are kept even when condensing: an edit's ids.
const SMALL_REPLY: usize = 400;
/// Prompt-share threshold above which `condense` also folds the oldest
/// complete tool-call/result rounds into `[Kept record]` mid-step (so long
/// autonomous steps never hit the context ceiling from accumulated assistant
/// `apply` payloads).
const MID_STEP_FOLD_TRIGGER: f64 = 0.80;
/// Hysteresis target share for mid-step folding: once triggered at
/// `>= MID_STEP_FOLD_TRIGGER`, fold oldest completed rounds in ONE batch all
/// the way down until estimated tokens `<= MID_STEP_FOLD_TARGET * window`,
/// keeping the prompt prefix immutable for the next ~40–80 turns so KV-cache
/// hit rates stay high.
const MID_STEP_FOLD_TARGET: f64 = 0.55;
/// Compact carry-forward summary prefix for overflowed older kept facts.
const EARLIER_ITEMS_PREFIX: &str = "Earlier kept items: ";

/// Bytes of un-stubbed replies strictly before `from` that `clear_before`
/// would replace with stubs.
fn clearable_reply_bytes(history: &[Message], from: usize) -> u64 {
    let mut bytes = 0u64;
    for message in history.iter().take(from) {
        for part in &message.content {
            if let Part::ToolResult { text, .. } = part
                && !text.starts_with(STUB)
                && text.len() > SMALL_REPLY
            {
                bytes = bytes.saturating_add(text.len() as u64);
            }
        }
    }
    bytes
}

/// Valid `(Assistant, User)` completed round cut boundaries strictly inside
/// `1..from` (preserving `history[0]`, the initial user prompt + `[Kept record]`).
fn foldable_round_cuts(history: &[Message], from: usize) -> Vec<usize> {
    if history.first().is_none_or(|m| m.role != Role::User) {
        return Vec::new();
    }
    let mut cuts = Vec::new();
    let mut i = 1usize;
    while i + 1 < from {
        if history[i].role == Role::Assistant && history[i + 1].role == Role::User {
            i += 2;
            cuts.push(i);
        } else {
            break;
        }
    }
    cuts
}

/// Condense when the estimated prompt passes the trigger: clear every
/// earlier reply that is not small (an edit's stub keeps its ids), batched by
/// `policy.batch_chars` when still below `MID_STEP_FOLD_TRIGGER` so single
/// replies do not churn the KV cache on every turn. If the estimated prompt
/// reaches `>= 0.80 * policy.window(context_tokens)` after clearing replies,
/// deterministically fold the oldest complete tool-call / tool-result rounds
/// strictly before `keep_rounds` into `[Kept record]` in ONE batch down to
/// `<= 0.55 * policy.window(context_tokens)` (never injecting synthetic keys
/// into assistant tool-call arguments).
pub fn condense(
    history: &mut Vec<Message>,
    policy: &Policy,
    context_tokens: u64,
    estimate: &dyn Fn(&[Message]) -> u64,
) -> Option<Condensed> {
    let window = policy.window(context_tokens);
    let before = estimate(history);
    let trigger_tokens = (policy.trigger * window as f64) as u64;
    if (before as f64) <= policy.trigger * window as f64 {
        return None;
    }
    let from = kept_from(history, policy.keep_rounds);
    let fold_threshold = (MID_STEP_FOLD_TRIGGER * window as f64) as u64;

    // Below the 80% fold threshold, avoid rewriting the prefix for a single
    // small reply unless clearing drops below `trigger` or a full `batch_chars`
    // batch has accumulated.
    let should_clear = if before >= fold_threshold {
        true
    } else {
        let clearable = clearable_reply_bytes(history, from);
        clearable > 0
            && (clearable >= policy.batch_chars as u64
                || before.saturating_sub(crate::usage::estimated_tokens(clearable))
                    <= trigger_tokens)
    };
    let cleared = if should_clear {
        clear_before(history, from, |text| text.len() > SMALL_REPLY).0
    } else {
        0
    };

    let after_clear = estimate(history);
    let mut folded_rounds = 0usize;
    let mut kept_record: Option<String> = None;

    if after_clear >= fold_threshold && from > 1 {
        let fold_target = (MID_STEP_FOLD_TARGET * window as f64) as u64;
        let max_record_chars =
            (crate::usage::estimated_bytes(window / 10) as usize).clamp(3_000, 16_000);
        // Hysteresis batch fold: fold oldest completed rounds in ONE call until
        // estimated tokens are `<= 0.55 * window` (or no foldable rounds remain
        // before `keep_rounds`).
        loop {
            let cur_tokens = estimate(history);
            if cur_tokens <= fold_target {
                break;
            }
            let cur_from = kept_from(history, policy.keep_rounds);
            if cur_from <= 1 {
                break;
            }
            let cuts = foldable_round_cuts(history, cur_from);
            if cuts.is_empty() {
                break;
            }
            let existing_record_bytes = history
                .first()
                .and_then(|m| {
                    m.content.iter().find_map(|p| match p {
                        Part::Text { text, .. } if text.starts_with(RECORD) => {
                            Some(text.len() as u64)
                        }
                        _ => None,
                    })
                })
                .unwrap_or(0);
            let record_growth_bytes =
                (max_record_chars as u64).saturating_sub(existing_record_bytes);
            let need_bytes = crate::usage::estimated_bytes(cur_tokens.saturating_sub(fold_target))
                .saturating_add(record_growth_bytes);

            let mut dropped_bytes = 0u64;
            let mut prev = 1usize;
            let mut chosen_cut = *cuts.last().unwrap_or(&1);
            for &cut in &cuts {
                for msg in &history[prev..cut] {
                    dropped_bytes =
                        dropped_bytes.saturating_add(crate::model::appended_chars(&msg.content));
                }
                prev = cut;
                if dropped_bytes >= need_bytes {
                    chosen_cut = cut;
                    break;
                }
            }
            if chosen_cut <= 1 {
                break;
            }
            let kept = record_bounded(&history[..chosen_cut], max_record_chars);
            folded_rounds += (chosen_cut - 1) / 2;
            history.drain(1..chosen_cut);
            put_record(history, &kept);
            kept_record = Some(kept);
        }
    }

    if cleared == 0 && folded_rounds == 0 {
        // Nothing left to clear or fold: only a turn-boundary summary can help.
        return None;
    }
    let final_record = kept_record.unwrap_or_else(|| record(history));
    Some(Condensed {
        cleared: cleared + folded_rounds,
        turns: 0,
        before_tokens: before,
        after_tokens: estimate(history),
        record: Some(final_record),
    })
}

/// Put `record` at the head of the first message, replacing an earlier one.
fn put_record(history: &mut [Message], record: &str) {
    let Some(first) = history.first_mut() else {
        return;
    };
    first
        .content
        .retain(|p| !matches!(p, Part::Text { text, .. } if text.starts_with(RECORD)));
    first.content.insert(0, Part::text(record));
}

// ---------------------------------------------------------------------------
// The kept record

/// Keys of an edit's reply worth keeping: what names what was built.
const KEPT_KEYS: [&str; 12] = [
    "instance",
    "occurrence",
    "designator",
    "component",
    "net",
    "track",
    "via",
    "fill",
    "id",
    "ids",
    "name",
    "drafts",
];
/// Facts kept from one reply.
const MAX_FACTS: usize = 12;
/// Characters kept of one of the person's messages.
const MAX_ASKED: usize = 400;

/// The kept record of `history`: what the person asked, every edit that
/// was made with the ids and names its reply gave, and how many calls were
/// refused. Built from the history alone, the same on every model.
pub fn record(history: &[Message]) -> String {
    record_bounded(history, usize::MAX)
}

/// Like [`record`], bounding the rendered `[Kept record]` to approximately
/// `max_chars` when many rounds have been folded mid-step, while always
/// preserving the latest revision seen, deduplicated user requests, compact
/// created designators/ids from overflowed older entries, and the newest edit
/// entries verbatim.
fn record_bounded(history: &[Message], max_chars: usize) -> String {
    let calls = calls_by_id(history);
    let mut asked: Vec<String> = Vec::new();
    let mut made: Vec<String> = Vec::new();
    let mut earlier_items: Vec<String> = Vec::new();
    let mut refused = 0usize;
    let mut revision = None;
    let push_unique = |list: &mut Vec<String>, item: String| {
        if !item.is_empty() && !list.contains(&item) {
            list.push(item);
        }
    };
    for message in history {
        for part in &message.content {
            match part {
                Part::Text { text, .. }
                    if message.role == Role::User && !text.starts_with(RECORD) =>
                {
                    push_unique(&mut asked, clip(person_words(text), MAX_ASKED));
                }
                Part::Text { text, .. } if text.starts_with(RECORD) => {
                    // An earlier summary's or mid-step fold's record carries on:
                    // its rounds are gone from the history.
                    for line in text.lines() {
                        if let Some(line) = line.strip_prefix("- ") {
                            made.push(line.to_owned());
                        } else if let Some(line) = line.strip_prefix("* ") {
                            push_unique(&mut asked, line.to_owned());
                        } else if let Some(rev) = line
                            .strip_prefix("Last revision seen: ")
                            .and_then(|s| s.strip_suffix('.'))
                        {
                            revision = Some(rev.to_owned());
                        } else if let Some(items) = line.strip_prefix(EARLIER_ITEMS_PREFIX) {
                            for token in items.split(", ") {
                                push_unique(&mut earlier_items, token.trim().to_owned());
                            }
                        }
                    }
                }
                Part::ToolResult {
                    call_id,
                    text,
                    error,
                    ..
                } => {
                    if *error {
                        refused += 1;
                        continue;
                    }
                    let Some(call) = calls.get(call_id) else {
                        continue;
                    };
                    if !call.intent.edit_or_action {
                        continue;
                    }
                    let (effect, facts) = if text.starts_with(STUB) {
                        let (effect, _) = text.split_once(KEPT).unwrap_or(("", ""));
                        let effect = [Effect::Committed, Effect::Performed, Effect::Rehearsed]
                            .into_iter()
                            .find(|e| {
                                effect
                                    .trim_end()
                                    .strip_suffix('.')
                                    .is_some_and(|s| s.ends_with(e.label()))
                            })
                            .unwrap_or(Effect::Unconfirmed);
                        (
                            effect,
                            text.split_once(KEPT)
                                .and_then(|(_, rest)| rest.split_once(". Call it again"))
                                .map(|(facts, _)| facts.trim().to_owned())
                                .unwrap_or_default(),
                        )
                    } else if let Ok(reply) = serde_json::from_str::<Value>(text) {
                        if let Some(r) = reply.get("revision") {
                            revision = Some(r.to_string());
                        }
                        let mut facts = Vec::new();
                        facts_of(&reply, 0, &mut facts);
                        (call.intent.effect(&reply), facts.join(", "))
                    } else {
                        (call.intent.effect(&Value::Null), String::new())
                    };
                    let detail = if facts.is_empty() {
                        String::new()
                    } else {
                        format!(" → {facts}")
                    };
                    made.push(format!(
                        "{} · {}{detail}",
                        effect.label(),
                        clip(call.label.clone(), 160)
                    ));
                }
                _ => {}
            }
        }
    }
    let mut out = format!(
        "{RECORD} of the earlier conversation: older tool replies and rounds were condensed to save context; query again for anything not here.]"
    );
    if let Some(revision) = revision {
        out.push_str(&format!("\nLast revision seen: {revision}."));
    }
    out.push_str("\nThe person asked:");
    for line in &asked {
        out.push_str(&format!("\n* {line}"));
    }

    // If `made` exceeds our character budget, compact the oldest overflowed
    // lines into a deduplicated `Earlier kept items:` index of designators/ids
    // while keeping the most recent `made` lines verbatim.
    let made_budget = max_chars.saturating_sub(out.len().saturating_add(64));
    let raw_made_len: usize = made.iter().map(|l| l.len() + 3).sum();
    let kept_recent: Vec<&str> = if raw_made_len <= made_budget {
        made.iter().map(String::as_str).collect()
    } else {
        let recent_budget = (made_budget * 65) / 100;
        let mut recent_rev: Vec<&str> = Vec::new();
        let mut used = 0usize;
        let mut split_at = made.len();
        for (idx, line) in made.iter().enumerate().rev() {
            let cost = line.len() + 3;
            if used + cost > recent_budget && !recent_rev.is_empty() {
                break;
            }
            used += cost;
            recent_rev.push(line.as_str());
            split_at = idx;
        }
        for old_line in &made[..split_at] {
            if let Some((_, facts)) = old_line.split_once(" → ") {
                for tok in facts.split(", ") {
                    let trimmed = tok.trim();
                    if trimmed.starts_with("designator ")
                        || trimmed.starts_with("instance ")
                        || trimmed.starts_with("occurrence ")
                        || trimmed.starts_with("component ")
                        || trimmed.starts_with("net ")
                        || trimmed.starts_with("id ")
                    {
                        push_unique(&mut earlier_items, trimmed.to_owned());
                    }
                }
            }
        }
        recent_rev.reverse();
        recent_rev
    };

    if !earlier_items.is_empty() {
        let items_budget = if max_chars == usize::MAX {
            usize::MAX
        } else {
            (made_budget * 30) / 100
        };
        let mut line = String::from(EARLIER_ITEMS_PREFIX);
        let mut omitted = 0usize;
        for (i, item) in earlier_items.iter().enumerate() {
            let sep = if i == 0 { "" } else { ", " };
            if line.len() + sep.len() + item.len() + 24 > items_budget {
                omitted = earlier_items.len() - i;
                break;
            }
            line.push_str(sep);
            line.push_str(item);
        }
        if omitted > 0 {
            line.push_str(&format!(" (+{omitted} more)"));
        }
        out.push('\n');
        out.push_str(&line);
    }

    out.push_str("\nEarlier edit and action calls:");
    for line in kept_recent {
        out.push_str(&format!("\n- {line}"));
    }
    if refused > 0 {
        out.push_str(&format!("\nRefused calls: {refused}."));
    }
    out
}

/// The person's own words of a message: after the window's context line.
fn person_words(text: &str) -> String {
    text.split_once("\n\n")
        .filter(|(head, _)| head.starts_with("The window shows:"))
        .map_or(text, |(_, rest)| rest)
        .trim()
        .to_owned()
}

fn clip(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
    }
    text
}

fn facts_of(value: &Value, depth: usize, facts: &mut Vec<String>) {
    if depth > 4 || facts.len() >= MAX_FACTS {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                if facts.len() >= MAX_FACTS {
                    return;
                }
                let scalar = matches!(inner, Value::Number(_) | Value::String(_));
                if KEPT_KEYS.contains(&key.as_str()) && scalar {
                    facts.push(format!("{key} {}", clip(inner.to_string(), 60)));
                } else if KEPT_KEYS.contains(&key.as_str())
                    && inner.as_object().is_some_and(|o| o.contains_key("id"))
                {
                    facts.push(format!("{key} {}", clip(inner.to_string(), 80)));
                } else if matches!(key.as_str(), "outcome" | "outcomes" | "result" | "results")
                    || inner.is_object()
                    || inner.is_array()
                {
                    facts_of(inner, depth + 1, facts);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter().take(MAX_FACTS) {
                facts_of(item, depth + 1, facts);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Summarising earlier prose (the last resort)

/// Where the latest person turn starts: the last message of the person's
/// own words that carries no tool replies.
fn latest_turn(history: &[Message]) -> Option<usize> {
    history.iter().rposition(|m| {
        m.role == Role::User
            && m.content
                .iter()
                .any(|p| matches!(p, Part::Text { text, .. } if !text.starts_with(RECORD)))
            && !m
                .content
                .iter()
                .any(|p| matches!(p, Part::ToolResult { .. }))
    })
}

/// At a turn boundary, when even condensed the prompt is above the
/// target: have the model summarise the turns before the latest, and put
/// the summary with the kept record in their place. `prompt` is the
/// summariser's instructions (`library/assist/condense-prompt.md`). `None`
/// when nothing earlier is left to summarise, or the model failed (the
/// history is then unchanged).
pub fn summarise(
    history: &mut Vec<Message>,
    prompt: &str,
    max_output_tokens: u32,
    ai_mode: Option<crate::model::AiPrivacyMode>,
    hub_project: Option<&str>,
    send: impl FnOnce(&ModelRequest<'_>) -> Option<ModelReply>,
) -> Option<(usize, String)> {
    let cut = latest_turn(history).filter(|cut| *cut > 0)?;
    let record = record(&history[..cut]);
    let turns = history[..cut]
        .iter()
        .filter(|m| {
            m.role == Role::User
                && !m
                    .content
                    .iter()
                    .any(|p| matches!(p, Part::ToolResult { .. }))
        })
        .count();
    // The earlier turns as text: the summariser reads, never calls.
    let mut transcript = String::new();
    for message in &history[..cut] {
        for part in &message.content {
            let line = match part {
                Part::Text { text, .. } => text.clone(),
                Part::ToolCall { name, input, .. } => format!("(called {name} {input})"),
                Part::ToolResult { text, .. } => format!("(reply: {})", clip(text.clone(), 300)),
                _ => continue,
            };
            let who = match message.role {
                Role::User => "Person",
                Role::Assistant => "Assistant",
            };
            transcript.push_str(&format!("{who}: {line}\n"));
        }
    }
    let messages = [Message {
        role: Role::User,
        content: vec![Part::text(format!(
            "{record}\n\nThe conversation so far:\n{transcript}"
        ))],
    }];
    let request = ModelRequest {
        system: prompt,
        tools: &[],
        messages: &messages,
        max_output_tokens,
        timeout: None,
        reasoning: None,
        phase: None,
        ai_mode: ai_mode.map(crate::model::AiPrivacyMode::as_header),
        hub_project,
    };
    let reply = send(&request)?;
    if reply.stop != StopReason::EndTurn {
        return None;
    }
    let summary: String = reply
        .content
        .iter()
        .filter_map(|p| match p {
            Part::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if summary.trim().is_empty() {
        return None;
    }
    let kept = format!(
        "{record}\nSummary of the earlier turns:\n{}",
        summary.trim()
    );
    let rest = history.split_off(cut);
    *history = rest;
    put_record(history, &kept);
    Some((turns, kept))
}

#[cfg(test)]
#[path = "context_tests.rs"]
mod tests;

#[cfg(test)]
mod dedup_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dedup_describes_preserves_first_prefix_reply_and_stubs_later_duplicates() {
        let mut history = vec![
            Message {
                role: Role::Assistant,
                content: vec![Part::ToolCall {
                    id: "c1".into(),
                    name: "describe".into(),
                    input: json!({"name": "plan.area_add", "detail": "full"}),
                    replay: None,
                    malformed: None,
                }],
            },
            Message {
                role: Role::User,
                content: vec![Part::ToolResult {
                    call_id: "c1".into(),
                    text: "{\"schema\":\"first-full-schema\"}".into(),
                    error: false,
                    images: Vec::new(),
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![Part::ToolCall {
                    id: "c2".into(),
                    name: "describe".into(),
                    // Same fields in different key order
                    input: json!({"detail": "full", "name": "plan.area_add"}),
                    replay: None,
                    malformed: None,
                }],
            },
            Message {
                role: Role::User,
                content: vec![Part::ToolResult {
                    call_id: "c2".into(),
                    text: "{\"schema\":\"second-duplicate-schema\"}".into(),
                    error: false,
                    images: Vec::new(),
                }],
            },
        ];
        let cleared = dedup_repeated_describes(&mut history);
        assert_eq!(cleared, 1);
        // Earlier duplicate with different JSON key order is cleared.
        let Part::ToolResult { text: first, .. } = &history[1].content[0] else {
            assert_eq!("tool result", "other");
            return;
        };
        assert!(first.starts_with(STUB), "expected stub, got {first}");
        // Latest reply stays verbatim.
        let Part::ToolResult { text: second, .. } = &history[3].content[0] else {
            assert_eq!("tool result", "other");
            return;
        };
        assert_eq!(second, "{\"schema\":\"second-duplicate-schema\"}");
    }
}
