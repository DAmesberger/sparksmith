//! OpenAI-compatible chat completions: Ollama, LM Studio, `llama-server`,
//! OpenAI, OpenRouter or any such URL.
//!
//! Servers differ, and local ones more than most, so parsing accepts what
//! they actually send and turns the rest into errors the model can act on:
//! reasoning under `reasoning`, `reasoning_content` or `thinking`, or inside
//! `<think>` tags in the content; tool arguments as a JSON string, an object
//! or malformed text; missing or repeated call ids; missing usage (estimated
//! from the characters and flagged). None of it panics, and a malformed call
//! is answered with an error and never run.
//!
//! A streamed reply ([`ModelBackend::stream`]) is put back together from its
//! chunks as the completion a whole request gives, and read by the same
//! [`parse_reply`]; usage comes in a last chunk where the server sends one.
use super::stream::{self, Delta, SseEvent, Streamed, ThinkSplitter};
use super::wire::{HttpWire, Wire};
use super::{
    DocumentSource, Message, ModelBackend, ModelProfile, ModelReply, ModelRequest, Part, Role,
    StopReason,
};
use crate::usage::{Usage, estimated_tokens};
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Longest piece of malformed arguments quoted back to the model.
const MAX_QUOTED: usize = 400;

/// The chat completions backend over a wire.
pub struct OpenAiBackend<W> {
    profile: ModelProfile,
    pub wire: W,
    /// Names the output limit `max_completion_tokens`, once the server has
    /// said it wants that.
    completion_field: bool,
    /// Calls seen, for ids the server did not give.
    calls: u64,
    /// Optional prompt-free harness telemetry headers (SparksmithAccount only).
    harness: super::HarnessHeaders,
}

impl std::fmt::Debug for OpenAiBackend<HttpWire> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiBackend")
            .field("wire", &self.wire)
            .finish_non_exhaustive()
    }
}

impl<W: Wire> OpenAiBackend<W> {
    pub fn new(profile: ModelProfile, wire: W) -> Self {
        Self {
            profile,
            wire,
            completion_field: false,
            calls: 0,
            harness: super::HarnessHeaders::default(),
        }
    }

    fn stopped(&self) -> Result<ModelReply> {
        self.wire.clean_reply(ModelReply {
            model: self.profile.model.clone(),
            content: Vec::new(),
            stop: StopReason::Stopped,
            usage: Usage::default(),
            usage_estimated: false,
            relay_meta: None,
        })
    }

    /// Sparksmith AI relay request headers (`X-Sparksmith-*`).
    /// STRICT INVARIANT: sent ONLY when `Provider::SparksmithAccount` — NEVER
    /// leaked to BYO OpenAI/Anthropic/OpenRouter/local endpoints.
    fn relay_headers(&self, request: &ModelRequest<'_>) -> Vec<(&'static str, String)> {
        if self.profile.provider != super::Provider::SparksmithAccount {
            return Vec::new();
        }
        let mut headers = Vec::with_capacity(11);
        if let Some(phase) = request.phase.map(str::trim).filter(|s| !s.is_empty()) {
            headers.push(("X-Sparksmith-Phase", phase.to_owned()));
        }
        if let Some(mode) = request.ai_mode.map(str::trim).filter(|s| !s.is_empty()) {
            headers.push(("X-Sparksmith-Mode", mode.to_owned()));
        }
        if let Some(project) = request.hub_project.map(str::trim).filter(|s| !s.is_empty()) {
            headers.push(("X-Sparksmith-Project", project.to_owned()));
        }
        if let Some(run_id) = self
            .harness
            .run_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("X-Sparksmith-Run-Id", run_id.to_owned()));
        }
        if let Some(parent_run_id) = self
            .harness
            .parent_run_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("X-Sparksmith-Parent-Run-Id", parent_run_id.to_owned()));
        }
        let role = self
            .harness
            .agent_role
            .unwrap_or(super::AgentRole::Coordinator);
        headers.push(("X-Sparksmith-Agent-Role", role.as_header().to_owned()));
        if let Some(turn) = self.harness.turn.filter(|&t| t > 0) {
            headers.push(("X-Sparksmith-Turn", turn.to_string()));
        }
        let app_version = self
            .harness
            .app_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(env!("CARGO_PKG_VERSION"));
        headers.push(("X-Sparksmith-App-Version", app_version.to_owned()));
        if let Some(outcome) = self
            .harness
            .outcome
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("X-Sparksmith-Outcome", outcome.to_owned()));
        }
        if let Some(autonomy) = self
            .harness
            .autonomy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("X-Sparksmith-Autonomy", autonomy.to_owned()));
        }
        if self.harness.extended_telemetry {
            headers.push(("X-Sparksmith-Extended-Telemetry", "1".to_owned()));
            if let Some(stop_reason) = self
                .harness
                .stop_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                headers.push(("X-Sparksmith-Stop-Reason", stop_reason.to_owned()));
            }
        }
        if let Some(phase_turn) = self.harness.phase_turn.filter(|&t| t > 0) {
            headers.push(("X-Sparksmith-Phase-Turn", phase_turn.to_string()));
        }
        if let Some(tier) = self
            .harness
            .escalate_tier
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("X-Sparksmith-Escalate-Tier", tier.to_owned()));
        }
        if let Some(reason) = self
            .harness
            .escalate_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("X-Sparksmith-Escalate-Reason", reason.to_owned()));
        }
        if let Some(cap) = self.profile.thinking_budget.sovereign_max_output_tokens {
            headers.push(("X-Sparksmith-Sovereign-Max-Output-Tokens", cap.to_string()));
        }
        if let Some(cap) = self.profile.thinking_budget.max_reasoning_tokens {
            headers.push(("X-Sparksmith-Max-Reasoning-Tokens", cap.to_string()));
        }
        headers
    }

    /// Reads `x-sparksmith-*` response telemetry headers when connected to
    /// `Provider::SparksmithAccount`.
    fn attach_relay_meta(&self, mut reply: ModelReply) -> ModelReply {
        if self.profile.provider == super::Provider::SparksmithAccount {
            reply.relay_meta =
                super::RelayTelemetry::from_headers(&self.wire.last_response_headers());
        }
        reply
    }
}

/// Compatibility retries share the run's time left, when it has a limit.
fn remaining_time(started: Instant, timeout: Option<Duration>) -> Result<Option<Duration>> {
    let Some(timeout) = timeout else {
        return Ok(None);
    };
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        Err(Error::Http("the run's time is used up".into()))
    } else {
        Ok(Some(remaining))
    }
}

fn image_part(image: &super::Image) -> Value {
    json!({"type": "image_url", "image_url": {
        "url": format!("data:{};base64,{}", image.media_type, image.data),
    }})
}

/// One document as a content part.
fn document_part(title: &str, context: &str, source: &DocumentSource) -> Value {
    let DocumentSource::Text { text } = source;
    json!({"type": "text", "text": format!(
        "<document title={title:?} note={context:?}>\n{text}\n</document>"
    )})
}

/// A user turn's wire messages: tool results first, as the protocol needs,
/// then whatever they cannot carry themselves (images), then the rest.
fn user_messages(content: &[Part], out: &mut Vec<Value>) -> Result<()> {
    let mut parts = Vec::new();
    let mut result_images = Vec::new();
    for part in content {
        match part {
            Part::ToolResult {
                call_id,
                text,
                error,
                images,
            } => {
                // The protocol has no error flag on a tool message.
                let text = if *error {
                    format!("Error: {text}")
                } else {
                    text.clone()
                };
                out.push(json!({"role": "tool", "tool_call_id": call_id, "content": text}));
                if !images.is_empty() {
                    result_images.push(json!({"type": "text", "text": format!(
                        "The image returned by tool call {call_id}:"
                    )}));
                    result_images.extend(images.iter().map(image_part));
                }
            }
            Part::Text { text, .. } => parts.push(json!({"type": "text", "text": text})),
            Part::Image { image } => parts.push(image_part(image)),
            Part::Document {
                title,
                context,
                source,
            } => parts.push(document_part(title, context, source)),
            Part::Reasoning { .. } | Part::ToolCall { .. } | Part::Opaque { .. } => {}
        }
    }
    if !result_images.is_empty() {
        out.push(json!({"role": "user", "content": result_images}));
    }
    if !parts.is_empty() {
        out.push(json!({"role": "user", "content": parts}));
    }
    Ok(())
}

/// An assistant turn: its text and calls. Reasoning is not sent back: these
/// servers neither need nor, in some cases, accept it. A malformed call goes
/// back with empty arguments, because some servers parse arguments when they
/// render the history and fail on bad JSON; the error result carries the text.
fn assistant_message(content: &[Part]) -> Value {
    let mut text = String::new();
    let mut calls = Vec::new();
    for part in content {
        match part {
            Part::Text { text: t, .. } => text.push_str(t),
            Part::ToolCall {
                id,
                name,
                input,
                malformed,
                ..
            } => {
                let arguments = if malformed.is_some() {
                    "{}".to_owned()
                } else {
                    input.to_string()
                };
                calls.push(json!({"id": id, "type": "function",
                    "function": {"name": name, "arguments": arguments}}));
            }
            _ => {}
        }
    }
    let mut message = json!({"role": "assistant", "content": text});
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls);
    }
    message
}

fn wire_messages(system: &str, messages: &[Message]) -> Result<Vec<Value>> {
    let mut out = vec![json!({"role": "system", "content": system})];
    for message in messages {
        match message.role {
            Role::User => user_messages(&message.content, &mut out)?,
            Role::Assistant => out.push(assistant_message(&message.content)),
        }
    }
    Ok(out)
}

/// The chat completions body of one request.
pub fn request_body(
    profile: &ModelProfile,
    request: &ModelRequest<'_>,
    completion_field: bool,
) -> Result<Value> {
    let tools: Vec<Value> = request
        .tools
        .iter()
        .map(|t| {
            json!({"type": "function", "function": {
                "name": t.name, "description": t.description, "parameters": t.input_schema,
            }})
        })
        .collect();
    let mut body = json!({
        "model": profile.model,
        "messages": wire_messages(request.system, request.messages)?,
        "stream": false,
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    let field = if completion_field {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    let apply_sovereign_cap = profile.provider == super::Provider::OpenAiCompatible
        || matches!(request.ai_mode, Some("eu-sovereign"));
    let max_output = profile
        .thinking_budget
        .effective_max_output(request.max_output_tokens, apply_sovereign_cap);
    body[field] = json!(max_output);
    // The level last, so a custom level's fields win.
    let level = profile.reasoning.level(request.reasoning);
    profile.reasoning.apply_with_budget(
        &mut body,
        level,
        profile.capabilities.adaptive_thinking,
        profile.thinking_budget.max_reasoning_tokens,
    );
    Ok(body)
}

/// A reply's text, whether a plain string or a list of parts.
fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// `<think>…</think>` at the start of the content, for servers that leave
/// reasoning in the text. An unclosed tag is all reasoning: the output limit
/// fell inside it, and there is no answer in it.
fn split_think(text: &str) -> (String, String) {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix("<think>") else {
        return (String::new(), text.to_owned());
    };
    match rest.split_once("</think>") {
        Some((reasoning, answer)) => (reasoning.trim().to_owned(), answer.trim_start().to_owned()),
        None => (rest.trim().to_owned(), String::new()),
    }
}

fn quoted(text: &str) -> String {
    let cut: String = text.chars().take(MAX_QUOTED).collect();
    if cut.len() < text.len() {
        format!("{cut}…")
    } else {
        cut
    }
}

/// A call's arguments: the input, or why it cannot be used. Anything but a
/// JSON object is malformed. Empty text is an empty object, which is how
/// servers write a call with no arguments.
fn parse_arguments(arguments: &Value) -> (Value, Option<String>) {
    let not_object = |got: &str| {
        (
            Value::Null,
            Some(format!(
                "the arguments must be a JSON object, but they were {}",
                quoted(got)
            )),
        )
    };
    match arguments {
        Value::Object(_) => (arguments.clone(), None),
        Value::Null => (json!({}), None),
        Value::String(text) if text.trim().is_empty() => (json!({}), None),
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(input @ Value::Object(_)) => (input, None),
            Ok(_) => not_object(text),
            Err(e) => (
                Value::Null,
                Some(format!(
                    "the arguments were not valid JSON ({e}): {}",
                    quoted(text)
                )),
            ),
        },
        other => not_object(&other.to_string()),
    }
}

/// The neutral calls of a reply, each with a unique id.
fn parse_calls(message: &Value, counter: &mut u64) -> Vec<Part> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for call in message["tool_calls"].as_array().into_iter().flatten() {
        *counter += 1;
        let given = call["id"].as_str().unwrap_or_default();
        let id = if given.is_empty() || seen.contains(given) {
            format!("call_{counter}")
        } else {
            given.to_owned()
        };
        seen.insert(id.clone());
        let function = &call["function"];
        let name = function["name"].as_str().unwrap_or_default().to_owned();
        let (input, mut malformed) = parse_arguments(&function["arguments"]);
        if name.is_empty() {
            malformed = Some("the call names no tool".into());
        }
        out.push(Part::ToolCall {
            id,
            name,
            input,
            malformed,
            replay: None,
        });
    }
    out
}

/// The error a response or a stream's chunk reports inside a 200, as
/// OpenRouter and others do for a failed generation.
fn reported_error(response: &Value) -> Option<Error> {
    let error = response.get("error").filter(|e| !e.is_null())?;
    let message = error["message"]
        .as_str()
        .or_else(|| error.as_str())
        .unwrap_or("the server reported an error");
    Some(Error::Api {
        status: error["code"]
            .as_u64()
            .and_then(|c| u16::try_from(c).ok())
            .unwrap_or(200),
        message: message.to_owned(),
    })
}

/// Most tool calls one streamed reply may open.
const MAX_STREAM_CALLS: usize = 1024;

/// One tool call as its chunks arrive.
#[derive(Debug, Default)]
struct StreamedCall {
    id: String,
    name: String,
    /// Argument text so far, or an object a server sent whole.
    arguments: Value,
}

/// A chat completions stream put back together as the completion a whole
/// request gives, so [`parse_reply`] reads both the same way.
#[derive(Debug, Default)]
struct Chunks {
    model: Option<String>,
    content: String,
    think: ThinkSplitter,
    reasoning: String,
    refusal: String,
    /// By the server's call index.
    calls: std::collections::BTreeMap<u64, StreamedCall>,
    announced: u32,
    finish: Option<String>,
    usage: Value,
    done: bool,
    /// Something arrived.
    began: bool,
}

impl Chunks {
    fn event(&mut self, event: &SseEvent, deltas: &mut dyn FnMut(Delta)) -> Result<()> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(());
        }
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let chunk: Value = serde_json::from_str(data)
            .map_err(|e| Error::Protocol(format!("a stream chunk is not JSON: {e}")))?;
        self.began = true;
        if let Some(error) = reported_error(&chunk) {
            return Err(error);
        }
        if let Some(model) = chunk["model"].as_str() {
            self.model = Some(model.to_owned());
        }
        if chunk["usage"].is_object() {
            self.usage = chunk["usage"].clone();
        }
        let Some(choice) = chunk["choices"].get(0) else {
            return Ok(());
        };
        let delta = &choice["delta"];
        let text = content_text(&delta["content"]);
        if !text.is_empty() {
            self.content.push_str(&text);
            self.think.push(&text, deltas);
        }
        if let Some(reasoning) = ["reasoning", "reasoning_content", "thinking"]
            .iter()
            .find_map(|k| delta[*k].as_str().filter(|s| !s.is_empty()))
        {
            self.reasoning.push_str(reasoning);
            deltas(Delta::Reasoning(reasoning.to_owned()));
        }
        if let Some(refusal) = delta["refusal"].as_str() {
            self.refusal.push_str(refusal);
        }
        for (k, call) in delta["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let index = call["index"].as_u64().unwrap_or(k as u64);
            if !self.calls.contains_key(&index) && self.calls.len() >= MAX_STREAM_CALLS {
                return Err(Error::Protocol(format!(
                    "the reply opened more than {MAX_STREAM_CALLS} tool calls"
                )));
            }
            let kept = self.calls.entry(index).or_default();
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty())
                && kept.id.is_empty()
            {
                id.clone_into(&mut kept.id);
            }
            let function = &call["function"];
            if let Some(name) = function["name"].as_str().filter(|n| !n.is_empty())
                && kept.name.is_empty()
            {
                name.clone_into(&mut kept.name);
                deltas(Delta::ToolCall {
                    index: self.announced,
                    name: name.to_owned(),
                });
                self.announced = self.announced.saturating_add(1);
            }
            match (&mut kept.arguments, &function["arguments"]) {
                (Value::String(so_far), Value::String(piece)) => so_far.push_str(piece),
                (slot, Value::String(piece)) => *slot = Value::String(piece.clone()),
                (slot, whole @ Value::Object(_)) => *slot = whole.clone(),
                _ => {}
            }
        }
        if let Some(finish) = choice["finish_reason"].as_str() {
            self.finish = Some(finish.to_owned());
        }
        Ok(())
    }

    /// The completion, as a whole request would have given it.
    fn finish(self) -> Value {
        let calls: Vec<Value> = self
            .calls
            .into_values()
            .map(|c| {
                json!({"id": c.id, "type": "function",
                    "function": {"name": c.name, "arguments": c.arguments}})
            })
            .collect();
        let mut message = json!({"role": "assistant", "content": self.content});
        if !self.reasoning.is_empty() {
            message["reasoning_content"] = json!(self.reasoning);
        }
        if !self.refusal.is_empty() {
            message["refusal"] = json!(self.refusal);
        }
        if !calls.is_empty() {
            message["tool_calls"] = Value::Array(calls);
        }
        let mut response = json!({
            "choices": [{"message": message, "finish_reason": self.finish}],
            "usage": self.usage,
        });
        if let Some(model) = self.model {
            response["model"] = json!(model);
        }
        response
    }
}

/// A chat completion in neutral form. `prompt_chars` stands in for the prompt
/// tokens of a server that reports no usage.
pub fn parse_reply(
    response: &Value,
    requested_model: &str,
    prompt_chars: u64,
    counter: &mut u64,
) -> Result<ModelReply> {
    if let Some(error) = reported_error(response) {
        return Err(error);
    }
    let Some(choice) = response["choices"].get(0) else {
        return Err(Error::Protocol("the response has no choices".into()));
    };
    let message = &choice["message"];
    let (think, answer) = split_think(&content_text(&message["content"]));
    let reasoning = ["reasoning", "reasoning_content", "thinking"]
        .iter()
        .find_map(|k| message[*k].as_str().filter(|s| !s.is_empty()))
        .map_or(think, str::to_owned);
    let calls = parse_calls(message, counter);
    let finish = choice["finish_reason"].as_str().unwrap_or_default();
    let refusal = message["refusal"].as_str().filter(|r| !r.is_empty());
    let stop = match (finish, calls.is_empty(), refusal) {
        ("length", ..) => StopReason::CutOff,
        ("content_filter", ..) => StopReason::Refusal {
            category: "content_filter".into(),
        },
        (_, _, Some(why)) => StopReason::Refusal {
            category: why.chars().take(200).collect(),
        },
        // Some servers say `stop` beside a tool call.
        (_, false, _) => StopReason::ToolCalls,
        ("stop" | "tool_calls" | "function_call" | "", true, _) => StopReason::EndTurn,
        (other, true, _) => StopReason::Other {
            reason: other.to_owned(),
        },
    };
    let mut content = Vec::new();
    if !reasoning.is_empty() {
        content.push(Part::Reasoning {
            text: reasoning,
            replay: None,
        });
    }
    if !answer.is_empty() {
        content.push(Part::text(answer));
    }
    content.extend(calls);
    let usage = &response["usage"];
    let prompt = usage["prompt_tokens"].as_u64();
    let output = usage["completion_tokens"].as_u64();
    let usage_estimated = prompt.is_none() || output.is_none();
    let cached = crate::kv_cache::parse_cached_tokens(response).tokens();
    let prompt = prompt.unwrap_or_else(|| estimated_tokens(prompt_chars).max(cached));
    let cached = cached.min(prompt);
    let usage = Usage {
        input_tokens: prompt - cached,
        output_tokens: output.unwrap_or_else(|| crate::usage::estimated_output_tokens(&content)),
        cache_write_tokens: 0,
        cache_read_tokens: cached,
        reasoning_tokens: usage["completion_tokens_details"]["reasoning_tokens"]
            .as_u64()
            .unwrap_or(0),
    };
    Ok(ModelReply {
        model: response["model"]
            .as_str()
            .unwrap_or(requested_model)
            .to_owned(),
        content,
        stop,
        usage,
        usage_estimated,
        relay_meta: None,
    })
}

impl<W: Wire> ModelBackend for OpenAiBackend<W> {
    fn label(&self) -> String {
        format!("OpenAI-compatible endpoint {}", self.wire.label())
    }

    fn set_harness_headers(&mut self, headers: super::HarnessHeaders) {
        self.harness = headers;
    }

    fn send(&mut self, request: &ModelRequest<'_>) -> Result<ModelReply> {
        let started = Instant::now();
        let body = request_body(&self.profile, request, self.completion_field)?;
        let path = "/chat/completions";
        let owned_headers = self.relay_headers(request);
        let headers: Vec<(&str, &str)> = owned_headers
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        self.wire.set_silence(self.profile.silence);
        let response = match self.wire.post(
            path,
            &headers,
            &body,
            remaining_time(started, request.timeout)?,
        ) {
            Err(Error::Api {
                status: 400,
                message,
            }) if !self.completion_field && message.contains("max_completion_tokens") => {
                // OpenAI's newer models take the limit under another name.
                self.completion_field = true;
                let body = request_body(&self.profile, request, true)?;
                self.wire.post(
                    path,
                    &headers,
                    &body,
                    remaining_time(started, request.timeout)?,
                )?
            }
            other => other?,
        };
        let prompt_chars = body["messages"].to_string().len() as u64;
        let reply = parse_reply(
            &response,
            &self.profile.model,
            prompt_chars,
            &mut self.calls,
        )?;
        self.wire.clean_reply(self.attach_relay_meta(reply))
    }

    fn stream(
        &mut self,
        request: &ModelRequest<'_>,
        deltas: &mut dyn FnMut(Delta),
        cancel: &AtomicBool,
    ) -> Result<ModelReply> {
        let started = Instant::now();
        let path = "/chat/completions";
        let owned_headers = self.relay_headers(request);
        let headers: Vec<(&str, &str)> = owned_headers
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        self.wire.set_silence(self.profile.silence);
        let mut redactor = self.wire.redactor();
        let mut emit = |delta| redactor.push(delta, deltas);
        // Usage comes in a last chunk when asked for; a server that refuses
        // the option is asked again without it, and its usage is estimated.
        let mut usage_option = true;
        let mut chunks = Chunks::default();
        let (body, streamed) = loop {
            if cancel.load(Ordering::Relaxed) {
                return self.stopped();
            }
            let mut body = request_body(&self.profile, request, self.completion_field)?;
            if let Some(fields) = body.as_object_mut() {
                fields.insert("stream".into(), Value::Bool(true));
                if usage_option {
                    fields.insert("stream_options".into(), json!({"include_usage": true}));
                }
            }
            let sent = self.wire.post_stream(
                path,
                &headers,
                &body,
                remaining_time(started, request.timeout)?,
                &mut |event| {
                    chunks.event(&event, &mut emit)?;
                    Ok(!cancel.load(Ordering::Relaxed))
                },
            );
            match sent {
                Err(Error::Api {
                    status: 400,
                    message,
                }) if !self.completion_field && message.contains("max_completion_tokens") => {
                    // OpenAI's newer models take the limit under another name.
                    self.completion_field = true;
                }
                Err(Error::Api {
                    status: 400,
                    message,
                }) if usage_option && message.contains("stream_options") => usage_option = false,
                other => break (body, other?),
            }
        };
        let prompt_chars = body["messages"].to_string().len() as u64;
        let (response, stopped) = match streamed {
            Streamed::Whole(response) => {
                let parsed = parse_reply(
                    &response,
                    &self.profile.model,
                    prompt_chars,
                    &mut self.calls,
                )?;
                let reply = self.wire.clean_reply(self.attach_relay_meta(parsed))?;
                stream::deltas_of(&reply, &mut emit);
                redactor.finish(true, deltas);
                return Ok(reply);
            }
            Streamed::Stopped => (chunks.finish(), Some(StopReason::Stopped)),
            Streamed::Silent(why) if !chunks.began => return Err(Error::Silent(why)),
            Streamed::Silent(why) => {
                chunks.think.finish(&mut emit);
                (chunks.finish(), Some(StopReason::Silent { why }))
            }
            Streamed::Done if chunks.done || chunks.finish.is_some() => {
                chunks.think.finish(&mut emit);
                (chunks.finish(), None)
            }
            Streamed::Done => {
                return Err(Error::Protocol(
                    "the stream ended before the reply was complete".into(),
                ));
            }
        };
        let response = self.wire.clean_value(response);
        let mut reply = parse_reply(
            &response,
            &self.profile.model,
            prompt_chars,
            &mut self.calls,
        )?;
        let whole = stopped.is_none();
        if let Some(stop) = stopped {
            reply.stop = stop;
        }
        redactor.finish(whole, deltas);
        self.wire.clean_reply(self.attach_relay_meta(reply))
    }

    fn count_prompt_tokens(&mut self, _request: &ModelRequest<'_>) -> Result<Option<u64>> {
        // No such endpoint in this protocol.
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::super::wire::ScriptedWire;
    use super::super::{Image, ToolSpec};
    use super::*;
    use std::time::Duration;

    fn profile() -> ModelProfile {
        ModelProfile::openai_compatible("local", 100_000)
    }

    struct CompatibilityFailure<'a> {
        cancel: Option<&'a AtomicBool>,
        delay: Duration,
        calls: usize,
    }
    impl Wire for CompatibilityFailure<'_> {
        fn label(&self) -> String {
            "scripted compatibility failure".into()
        }
        fn post(
            &mut self,
            _: &str,
            _: &[(&str, &str)],
            _: &Value,
            _: Option<Duration>,
        ) -> Result<Value> {
            self.calls += 1;
            if let Some(cancel) = self.cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            Err(Error::Api {
                status: 400,
                message: "use max_completion_tokens".into(),
            })
        }
        fn post_stream(
            &mut self,
            path: &str,
            headers: &[(&str, &str)],
            body: &Value,
            timeout: Option<Duration>,
            _: &mut dyn FnMut(SseEvent) -> Result<bool>,
        ) -> Result<Streamed> {
            self.post(path, headers, body, timeout).map(Streamed::Whole)
        }
    }

    #[test]
    fn compatibility_retry_does_not_send_after_stop() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let wire = CompatibilityFailure {
            cancel: Some(&cancel),
            delay: Duration::ZERO,
            calls: 0,
        };
        let mut backend = OpenAiBackend::new(profile(), wire);
        let reply = backend.stream(&empty_request(), &mut |_| {}, &cancel)?;
        assert_eq!(reply.stop, StopReason::Stopped);
        assert_eq!(backend.wire.calls, 1);
        Ok(())
    }

    #[test]
    fn compatibility_retries_share_the_runs_time_left() {
        for streamed in [false, true] {
            let wire = CompatibilityFailure {
                cancel: None,
                delay: Duration::from_millis(40),
                calls: 0,
            };
            let mut backend = OpenAiBackend::new(profile(), wire);
            let mut request = empty_request();
            request.timeout = Some(Duration::from_millis(30));
            let result = if streamed {
                backend.stream(&request, &mut |_| {}, &AtomicBool::new(false))
            } else {
                backend.send(&request)
            };
            assert!(
                matches!(result, Err(Error::Http(ref why)) if why.contains("used up")),
                "{result:?}"
            );
            assert!(backend.wire.calls <= 1, "an expired request cannot retry");
        }
    }

    fn parse(response: &Value) -> Result<ModelReply> {
        let mut counter = 0;
        parse_reply(response, "local", 4_000, &mut counter)
    }

    fn reply(message: Value, finish: &str) -> Value {
        json!({"model": "local", "choices": [{"message": message, "finish_reason": finish}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 20}})
    }

    fn only_call(reply: &ModelReply) -> Option<(&Value, Option<&String>)> {
        reply.content.iter().find_map(|p| match p {
            Part::ToolCall {
                input, malformed, ..
            } => Some((input, malformed.as_ref())),
            _ => None,
        })
    }

    #[test]
    fn reasoning_arrives_under_each_name_and_is_not_an_answer() -> Result<()> {
        for key in ["reasoning", "reasoning_content", "thinking"] {
            let mut message = json!({"role": "assistant", "content": "Answer."});
            message[key] = json!("Let me think.");
            let reply = parse(&reply(message, "stop"))?;
            assert_eq!(
                reply.content,
                vec![
                    Part::Reasoning {
                        text: "Let me think.".into(),
                        replay: None
                    },
                    Part::text("Answer."),
                ],
                "{key}"
            );
        }
        // Tags in the content, closed and cut off inside.
        let got = parse(&reply(
            json!({"content": "<think>hm</think>\nAnswer."}),
            "stop",
        ))?;
        assert_eq!(got.content.len(), 2);
        assert_eq!(got.content[1], Part::text("Answer."));
        let got = parse(&reply(json!({"content": "<think>still going"}), "length"))?;
        assert_eq!(got.stop, StopReason::CutOff);
        assert!(matches!(got.content.as_slice(), [Part::Reasoning { .. }]));
        Ok(())
    }

    #[test]
    fn reasoning_is_not_sent_back() -> Result<()> {
        let messages = [Message {
            role: Role::Assistant,
            content: vec![
                Part::Reasoning {
                    text: "secret plan".into(),
                    replay: None,
                },
                Part::text("Done."),
            ],
        }];
        let wire = wire_messages("S", &messages)?;
        assert_eq!(wire[1], json!({"role": "assistant", "content": "Done."}));
        Ok(())
    }

    #[test]
    fn malformed_arguments_become_an_error_never_a_panic() -> Result<()> {
        let call = |arguments: Value| json!({"content": "", "tool_calls": [{"id": "c1", "function": {"name": "t", "arguments": arguments}}]});
        for bad in [
            json!("{\"a\": 1"),
            json!("not json at all"),
            json!("[1, 2]"),
            json!("3"),
            json!(3),
            json!(true),
            json!([1]),
        ] {
            let got = parse(&reply(call(bad.clone()), "tool_calls"))?;
            let (input, malformed) =
                only_call(&got).ok_or_else(|| Error::Protocol("a call".into()))?;
            assert!(malformed.is_some(), "{bad}");
            assert!(input.is_null(), "{bad}");
        }
        // A string of JSON, a bare object, nothing at all and an empty string.
        for (good, expected) in [
            (json!("{\"a\": 1}"), json!({"a": 1})),
            (json!({"a": 1}), json!({"a": 1})),
            (Value::Null, json!({})),
            (json!(""), json!({})),
        ] {
            let got = parse(&reply(call(good.clone()), "tool_calls"))?;
            let (input, malformed) =
                only_call(&got).ok_or_else(|| Error::Protocol("a call".into()))?;
            assert!(malformed.is_none(), "{good}");
            assert_eq!(input, &expected);
        }
        // No name is malformed too, and the quoted text is bounded.
        let long = "x".repeat(10_000);
        let got = parse(&reply(
            json!({"tool_calls": [{"function": {"arguments": long}}]}),
            "stop",
        ))?;
        let (_, malformed) = only_call(&got).ok_or_else(|| Error::Protocol("a call".into()))?;
        assert!(malformed.is_some_and(|m| m.len() < 1000));
        Ok(())
    }

    #[test]
    fn a_malformed_call_goes_back_with_empty_arguments() -> Result<()> {
        let messages = [Message {
            role: Role::Assistant,
            content: vec![Part::ToolCall {
                id: "c1".into(),
                name: "t".into(),
                input: Value::Null,
                malformed: Some("bad".into()),
                replay: None,
            }],
        }];
        let wire = wire_messages("S", &messages)?;
        assert_eq!(wire[1]["tool_calls"][0]["function"]["arguments"], "{}");
        Ok(())
    }

    #[test]
    fn missing_and_repeated_ids_are_made_unique() -> Result<()> {
        let got = parse(&reply(
            json!({"tool_calls": [
                {"function": {"name": "a", "arguments": "{}"}},
                {"id": "x", "function": {"name": "b", "arguments": "{}"}},
                {"id": "x", "function": {"name": "c", "arguments": "{}"}},
            ]}),
            "tool_calls",
        ))?;
        let ids: BTreeSet<&String> = got
            .content
            .iter()
            .filter_map(|p| match p {
                Part::ToolCall { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 3, "{got:?}");
        Ok(())
    }

    #[test]
    fn finish_reasons_map_and_length_wins_over_a_partial_call() -> Result<()> {
        let call =
            json!({"tool_calls": [{"id": "c", "function": {"name": "t", "arguments": "{\"a\""}}]});
        assert_eq!(
            parse(&reply(call.clone(), "length"))?.stop,
            StopReason::CutOff
        );
        assert_eq!(
            parse(&reply(call, "tool_calls"))?.stop,
            StopReason::ToolCalls
        );
        let call =
            json!({"tool_calls": [{"id": "c", "function": {"name": "t", "arguments": "{}"}}]});
        // Ollama's stop beside a call.
        assert_eq!(parse(&reply(call, "stop"))?.stop, StopReason::ToolCalls);
        let text = json!({"content": "x"});
        assert_eq!(
            parse(&reply(text.clone(), "stop"))?.stop,
            StopReason::EndTurn
        );
        assert_eq!(
            parse(&reply(text.clone(), "content_filter"))?.stop,
            StopReason::Refusal {
                category: "content_filter".into()
            }
        );
        assert_eq!(
            parse(&reply(text, "odd"))?.stop,
            StopReason::Other {
                reason: "odd".into()
            }
        );
        let refused = json!({"content": null, "refusal": "I cannot."});
        assert!(matches!(
            parse(&reply(refused, "stop"))?.stop,
            StopReason::Refusal { .. }
        ));
        Ok(())
    }

    #[test]
    fn a_bad_response_is_an_error_not_a_panic() {
        assert!(parse(&json!({})).is_err());
        assert!(parse(&json!({"choices": []})).is_err());
        assert!(parse(&json!({"choices": null})).is_err());
        let e = parse(&json!({"error": {"message": "overloaded", "code": 503}}));
        assert!(matches!(e, Err(Error::Api { status: 503, .. })), "{e:?}");
        let e = parse(&json!({"error": "gone"}));
        assert!(matches!(e, Err(Error::Api { .. })), "{e:?}");
    }

    #[test]
    fn usage_is_read_with_its_cached_tokens_or_estimated_and_flagged() -> Result<()> {
        let got = parse(
            &json!({"choices": [{"message": {"content": "x"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 20,
                "prompt_tokens_details": {"cached_tokens": 60}}}),
        )?;
        assert_eq!(got.usage.input_tokens, 40);
        assert_eq!(got.usage.cache_read_tokens, 60);
        assert_eq!(got.usage.output_tokens, 20);
        assert!(!got.usage_estimated);
        let got = parse(
            &json!({"choices": [{"message": {"content": "12345678"}, "finish_reason": "stop"}]}),
        )?;
        assert!(got.usage_estimated);
        assert_eq!(got.usage.input_tokens, 1_334, "4 000 prompt bytes");
        assert_eq!(got.usage.output_tokens, 3, "8 reply bytes");
        Ok(())
    }

    #[test]
    fn partial_usage_estimates_only_the_missing_side() -> Result<()> {
        for (usage, input, output) in [
            (json!({"completion_tokens": 8}), 1334, 8),
            (json!({"prompt_tokens": 0}), 0, 3),
            (json!({"completion_tokens": 0}), 1334, 0),
        ] {
            let got = parse(&json!({"choices": [{"message": {"content": "12345678"},
                "finish_reason": "stop"}], "usage": usage}))?;
            assert!(got.usage_estimated);
            assert_eq!(
                (got.usage.input_tokens, got.usage.output_tokens),
                (input, output)
            );
        }
        Ok(())
    }

    #[test]
    fn the_request_carries_tools_results_and_page_images_in_protocol_order() -> Result<()> {
        let tools = [ToolSpec {
            name: "t".into(),
            description: "d".into(),
            input_schema: json!({"type": "object"}),
        }];
        let image = Image {
            media_type: "image/png".into(),
            data: "QQ==".into(),
        };
        let messages = [
            Message {
                role: Role::User,
                content: vec![
                    Part::Document {
                        title: "a.pdf".into(),
                        context: "untrusted".into(),
                        source: DocumentSource::Text {
                            text: "pin 1".into(),
                        },
                    },
                    Part::text("Go."),
                ],
            },
            Message {
                role: Role::Assistant,
                content: vec![Part::ToolCall {
                    id: "c1".into(),
                    name: "t".into(),
                    input: json!({"a": 1}),
                    malformed: None,
                    replay: None,
                }],
            },
            Message {
                role: Role::User,
                content: vec![
                    Part::ToolResult {
                        call_id: "c1".into(),
                        text: "refused".into(),
                        error: true,
                        images: vec![image],
                    },
                    Part::text("Next."),
                ],
            },
        ];
        let request = ModelRequest {
            system: "S",
            tools: &tools,
            messages: &messages,
            max_output_tokens: 777,
            timeout: None,
            reasoning: None,
            phase: None,
            ai_mode: None,
            hub_project: None,
        };
        let body = request_body(&profile(), &request, false)?;
        assert_eq!(body["max_tokens"], 777);
        assert_eq!(body["stream"], false);
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
        let wire = body["messages"]
            .as_array()
            .ok_or(Error::Protocol("m".into()))?;
        assert_eq!(wire[0]["role"], "system");
        let first = wire[1]["content"][0]["text"].as_str().unwrap_or_default();
        assert!(
            first.contains("pin 1") && first.contains("untrusted"),
            "{first}"
        );
        assert_eq!(
            wire[2]["tool_calls"][0]["function"]["arguments"],
            "{\"a\":1}"
        );
        assert_eq!(wire[3]["role"], "tool");
        assert_eq!(wire[3]["tool_call_id"], "c1");
        assert_eq!(wire[3]["content"], "Error: refused");
        // A tool message carries text only: the image follows it, before
        // the turn's other text.
        assert_eq!(wire[4]["role"], "user");
        assert_eq!(
            wire[4]["content"][1]["image_url"]["url"],
            "data:image/png;base64,QQ=="
        );
        assert_eq!(wire[5]["content"][0]["text"], "Next.");
        Ok(())
    }

    fn empty_request<'a>() -> ModelRequest<'a> {
        ModelRequest {
            system: "S",
            tools: &[],
            messages: &[],
            max_output_tokens: 777,
            timeout: None,
            reasoning: None,
            phase: None,
            ai_mode: None,
            hub_project: None,
        }
    }

    fn streamed(
        wire: ScriptedWire,
        cancel_after: Option<usize>,
    ) -> (Result<ModelReply>, Vec<Delta>, OpenAiBackend<ScriptedWire>) {
        let mut backend = OpenAiBackend::new(profile(), wire);
        let cancel = AtomicBool::new(false);
        let mut seen = Vec::new();
        let reply = backend.stream(
            &empty_request(),
            &mut |d| {
                seen.push(d);
                if cancel_after.is_some_and(|n| seen.len() >= n) {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel,
        );
        (reply, seen, backend)
    }

    fn calls_and_reasoning() -> Value {
        reply(
            json!({"role": "assistant", "content": "", "reasoning_content": "Pins first, then µ-checks.",
                "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "query", "arguments": "{\"name\": \"assist.document_text\", \"params\": {\"pages\": [3]}}"}},
                    {"id": "", "type": "function", "function": {"name": "find", "arguments": "not json"}}]}),
            "tool_calls",
        )
    }

    #[test]
    fn a_streamed_reply_is_the_whole_reply() -> Result<()> {
        for whole in [
            calls_and_reasoning(),
            reply(
                json!({"content": "<think>hm, pin 3</think>\n\nThe answer."}),
                "stop",
            ),
        ] {
            let mut counter = 0;
            let expected = parse_reply(&whole, "local", 0, &mut counter)?;
            let wire = ScriptedWire::new(vec![stream::fixtures::chat(&whole)]);
            let (reply, deltas, backend) = streamed(wire, None);
            let reply = reply?;
            assert_eq!(reply, expected);
            // What the deltas showed is what the reply holds.
            let (mut text, mut reasoning) = (String::new(), String::new());
            for d in &deltas {
                match d {
                    Delta::Text(t) => text.push_str(t),
                    Delta::Reasoning(t) => reasoning.push_str(t),
                    Delta::ToolCall { .. } => {}
                }
            }
            for part in &reply.content {
                match part {
                    Part::Text { text: t, .. } => assert_eq!(&text, t),
                    Part::Reasoning { text: t, .. } => assert_eq!(reasoning.trim(), t),
                    _ => {}
                }
            }
            let (_, _, body, _) = &backend.wire.posts[0];
            assert_eq!(body["stream"], true);
            assert_eq!(body["stream_options"]["include_usage"], true);
        }
        let (_, deltas, _) = streamed(
            ScriptedWire::new(vec![stream::fixtures::chat(&calls_and_reasoning())]),
            None,
        );
        let calls: Vec<&Delta> = deltas
            .iter()
            .filter(|d| matches!(d, Delta::ToolCall { .. }))
            .collect();
        assert_eq!(
            calls,
            [
                &Delta::ToolCall {
                    index: 0,
                    name: "query".into()
                },
                &Delta::ToolCall {
                    index: 1,
                    name: "find".into()
                }
            ]
        );
        Ok(())
    }

    #[test]
    fn stop_between_chunks_and_a_stream_without_usage() -> Result<()> {
        let (reply, deltas, _) = streamed(
            ScriptedWire::new(vec![stream::fixtures::chat(&calls_and_reasoning())]),
            Some(1),
        );
        let reply = reply?;
        assert_eq!(reply.stop, StopReason::Stopped);
        assert_eq!(deltas.len(), 1);
        // No usage chunk: estimated and flagged, as for a whole reply.
        let mut whole = reply_without_usage();
        let wire = ScriptedWire::new(vec![stream::fixtures::chat(&whole)]);
        let (reply, _, _) = streamed(wire, None);
        let reply = reply?;
        assert!(reply.usage_estimated);
        assert_eq!(reply.content, vec![Part::text("12345678")]);
        // A stream that ends before its finish is not an answer.
        whole["choices"][0]["finish_reason"] = Value::Null;
        let Value::String(events) = stream::fixtures::chat(&whole) else {
            return Err(Error::Protocol("a stream".into()));
        };
        let cut = events.replace("data: [DONE]", "");
        let (reply, _, _) = streamed(ScriptedWire::new(vec![json!(cut)]), None);
        assert!(matches!(reply, Err(Error::Protocol(_))), "{reply:?}");
        // An error chunk inside the 200.
        let failed = json!("data: {\"error\": {\"message\": \"overloaded\", \"code\": 503}}\n\n");
        let (reply, _, _) = streamed(ScriptedWire::new(vec![failed]), None);
        assert!(
            matches!(reply, Err(Error::Api { status: 503, .. })),
            "{reply:?}"
        );
        Ok(())
    }

    fn reply_without_usage() -> Value {
        json!({"model": "local", "choices": [{"message": {"content": "12345678"}, "finish_reason": "stop"}]})
    }

    #[test]
    fn a_server_refusing_the_usage_option_or_streaming_is_asked_plainly() -> Result<()> {
        let mut wire = ScriptedWire::default();
        wire.replies.push_back(Err(Error::Api {
            status: 400,
            message: "Use max_completion_tokens instead.".into(),
        }));
        wire.replies.push_back(Err(Error::Api {
            status: 400,
            message: "unknown field stream_options".into(),
        }));
        // It then answers with one whole reply, not a stream.
        wire.replies
            .push_back(Ok(reply(json!({"content": "ok"}), "stop")));
        let (reply, deltas, backend) = streamed(wire, None);
        assert_eq!(reply?.content, vec![Part::text("ok")]);
        assert_eq!(deltas, vec![Delta::Text("ok".into())]);
        let bodies: Vec<&Value> = backend.wire.posts.iter().map(|(_, _, b, _)| b).collect();
        assert_eq!(bodies.len(), 3);
        assert_eq!(bodies[0]["max_tokens"], 777);
        assert_eq!(bodies[1]["max_completion_tokens"], 777);
        assert!(bodies[1].get("stream_options").is_some());
        assert!(bodies[2].get("stream_options").is_none());
        assert_eq!(bodies[2]["stream"], true);
        Ok(())
    }

    #[test]
    fn the_output_limit_moves_to_its_other_name_when_the_server_asks() -> Result<()> {
        let mut wire = ScriptedWire::default();
        wire.replies.push_back(Err(Error::Api {
            status: 400,
            message: "Use max_completion_tokens instead.".into(),
        }));
        wire.replies
            .push_back(Ok(reply(json!({"content": "ok"}), "stop")));
        let mut backend = OpenAiBackend::new(profile(), wire);
        let request = ModelRequest {
            system: "S",
            tools: &[],
            messages: &[],
            max_output_tokens: 777,
            timeout: None,
            reasoning: None,
            phase: None,
            ai_mode: None,
            hub_project: None,
        };
        backend.send(&request)?;
        let (path, _, first, _) = &backend.wire.posts[0];
        assert_eq!(path, "/chat/completions");
        assert_eq!(first["max_tokens"], 777);
        let (_, _, second, _) = &backend.wire.posts[1];
        assert_eq!(second["max_completion_tokens"], 777);
        assert!(second.get("max_tokens").is_none());
        Ok(())
    }

    #[test]
    fn sparksmith_headers_sent_only_for_sparksmith_account_and_response_telemetry_captured()
    -> Result<()> {
        let mut req = empty_request();
        req.phase = Some("routing");
        req.ai_mode = Some("eu-sovereign");
        req.hub_project = Some("acme/sensor-board");

        // 1. SparksmithAccount sends X-Sparksmith-* headers and parses response telemetry.
        for streamed_mode in [false, true] {
            let mut wire = ScriptedWire::new(vec![if streamed_mode {
                stream::fixtures::chat(&reply(json!({"content": "ok"}), "stop"))
            } else {
                reply(json!({"content": "ok"}), "stop")
            }]);
            wire.response_headers = vec![
                ("x-sparksmith-mode".into(), "eu-sovereign".into()),
                ("x-sparksmith-phase".into(), "routing".into()),
            ];
            let mut backend = OpenAiBackend::new(ModelProfile::sparksmith_account(""), wire);
            let out = if streamed_mode {
                backend.stream(&req, &mut |_| {}, &AtomicBool::new(false))?
            } else {
                backend.send(&req)?
            };
            let (_, headers, _, _) = &backend.wire.posts[0];
            assert!(
                headers.contains(&("X-Sparksmith-Phase".into(), "routing".into())),
                "{headers:?}"
            );
            assert!(
                headers.contains(&("X-Sparksmith-Mode".into(), "eu-sovereign".into())),
                "{headers:?}"
            );
            assert!(
                headers.contains(&("X-Sparksmith-Project".into(), "acme/sensor-board".into())),
                "{headers:?}"
            );
            let meta = out
                .relay_meta
                .ok_or_else(|| Error::Protocol("missing meta".into()))?;
            assert_eq!(meta.mode.as_deref(), Some("eu-sovereign"));
            assert_eq!(meta.phase.as_deref(), Some("routing"));
        }

        // 2. BYO OpenAiCompatible / local endpoint NEVER sends X-Sparksmith-* headers.
        for streamed_mode in [false, true] {
            let mut wire = ScriptedWire::new(vec![if streamed_mode {
                stream::fixtures::chat(&reply(json!({"content": "ok"}), "stop"))
            } else {
                reply(json!({"content": "ok"}), "stop")
            }]);
            wire.response_headers = vec![("x-sparksmith-mode".into(), "eu-sovereign".into())];
            let mut backend = OpenAiBackend::new(profile(), wire);
            let out = if streamed_mode {
                backend.stream(&req, &mut |_| {}, &AtomicBool::new(false))?
            } else {
                backend.send(&req)?
            };
            let (_, headers, _, _) = &backend.wire.posts[0];
            assert!(
                headers.is_empty(),
                "BYO/local endpoint must never receive X-Sparksmith-* headers: {headers:?}"
            );
            assert_eq!(out.relay_meta, None);
        }
        Ok(())
    }

    #[test]
    fn agent_role_and_parent_run_id_headers_strictly_scoped_to_sparksmith_account() -> Result<()> {
        let req = empty_request();

        // 1. Default role on SparksmithAccount is always "coordinator", and model is always "auto".
        let wire = ScriptedWire::new(vec![reply(json!({"content": "ok"}), "stop")]);
        let mut backend = OpenAiBackend::new(ModelProfile::sparksmith_account(""), wire);
        backend.send(&req)?;
        let (_, headers, body, _) = &backend.wire.posts[0];
        assert_eq!(body["model"], "auto");
        assert!(
            headers.contains(&("X-Sparksmith-Agent-Role".into(), "coordinator".into())),
            "{headers:?}"
        );
        assert!(
            !headers
                .iter()
                .any(|(k, _)| k == "X-Sparksmith-Parent-Run-Id"),
            "coordinator call should not emit parent run id when unset: {headers:?}"
        );

        // 2. Every AgentRole wire value + X-Sparksmith-Parent-Run-Id emitted for SparksmithAccount.
        let expected_wire = [
            (super::super::AgentRole::Coordinator, "coordinator"),
            (super::super::AgentRole::Research, "research"),
            (super::super::AgentRole::PartAuthor, "part_author"),
            (super::super::AgentRole::Review, "review"),
            (super::super::AgentRole::LayoutSandbox, "layout_sandbox"),
            (super::super::AgentRole::Summarize, "summarize"),
            (super::super::AgentRole::QuickAsk, "quick_ask"),
        ];
        for (role, wire_str) in expected_wire {
            assert_eq!(super::super::AgentRole::parse_header(wire_str), Some(role));
            let wire = ScriptedWire::new(vec![reply(json!({"content": "ok"}), "stop")]);
            let mut backend = OpenAiBackend::new(ModelProfile::sparksmith_account("ignored"), wire);
            backend.set_harness_headers(super::super::HarnessHeaders {
                run_id: Some("child-run-uuid".into()),
                parent_run_id: Some("parent-run-uuid".into()),
                agent_role: Some(role),
                turn: Some(2),
                autonomy: Some("guided".into()),
                outcome: Some("kept".into()),
                ..super::super::HarnessHeaders::default()
            });
            backend.send(&req)?;
            let (_, headers, body, _) = &backend.wire.posts[0];
            assert_eq!(body["model"], "auto");
            assert!(
                headers.contains(&("X-Sparksmith-Agent-Role".into(), wire_str.into())),
                "role {role:?}: {headers:?}"
            );
            assert!(
                headers.contains(&("X-Sparksmith-Run-Id".into(), "child-run-uuid".into())),
                "{headers:?}"
            );
            assert!(
                headers.contains(&(
                    "X-Sparksmith-Parent-Run-Id".into(),
                    "parent-run-uuid".into()
                )),
                "{headers:?}"
            );
            assert!(
                headers.contains(&("X-Sparksmith-Turn".into(), "2".into())),
                "{headers:?}"
            );
            assert!(
                headers.contains(&("X-Sparksmith-Autonomy".into(), "guided".into())),
                "{headers:?}"
            );
            assert!(
                headers.contains(&("X-Sparksmith-Outcome".into(), "kept".into())),
                "{headers:?}"
            );
        }

        // 3. BYOK OpenAI-compatible & local Ollama endpoints NEVER receive X-Sparksmith-* headers.
        for byo_profile in [
            profile(),
            ModelProfile::openai_compatible("qwen3:32b", 65_536),
        ] {
            let wire = ScriptedWire::new(vec![reply(json!({"content": "ok"}), "stop")]);
            let mut backend = OpenAiBackend::new(byo_profile, wire);
            backend.set_harness_headers(super::super::HarnessHeaders {
                run_id: Some("child-run-uuid".into()),
                parent_run_id: Some("parent-run-uuid".into()),
                agent_role: Some(super::super::AgentRole::Research),
                turn: Some(1),
                ..super::super::HarnessHeaders::default()
            });
            backend.send(&req)?;
            let (_, headers, _, _) = &backend.wire.posts[0];
            assert!(
                headers.is_empty(),
                "BYOK/Ollama must never receive X-Sparksmith-* headers: {headers:?}"
            );
        }

        // 4. BYOK Anthropic backend NEVER receives X-Sparksmith-* headers.
        let mut anth_backend = super::super::anthropic::AnthropicBackend::new(
            ModelProfile::anthropic("claude-opus-5-5"),
            ScriptedWire::new(vec![json!({"content": [], "stop_reason": "end_turn"})]),
        );
        anth_backend.set_harness_headers(super::super::HarnessHeaders {
            run_id: Some("child-run-uuid".into()),
            parent_run_id: Some("parent-run-uuid".into()),
            agent_role: Some(super::super::AgentRole::Review),
            turn: Some(1),
            ..super::super::HarnessHeaders::default()
        });
        anth_backend.send(&req)?;
        let (_, anth_headers, _, _) = &anth_backend.wire.posts[0];
        assert!(
            !anth_headers
                .iter()
                .any(|(k, _)| k.to_ascii_lowercase().starts_with("x-sparksmith-")),
            "Anthropic BYOK must never receive X-Sparksmith-* headers: {anth_headers:?}"
        );
        Ok(())
    }

    #[test]
    fn sovereign_max_output_and_reasoning_budget_map_cleanly_to_wire_payloads() -> Result<()> {
        use super::super::ThinkingBudget;
        use super::super::reasoning::{Budgets, Reasoning, ReasoningControl, ReasoningSetting};

        // 1. Direct OpenAI-compatible sovereign endpoint with TemplateFlag caps both
        //    max_tokens / max_completion_tokens AND chat_template_kwargs.thinking_budget.
        let mut local = ModelProfile::openai_compatible("local-reasoner", 131_072)
            .with_thinking_budget(ThinkingBudget {
                sovereign_max_output_tokens: Some(4_096),
                max_reasoning_tokens: Some(1_024),
            });
        local.reasoning = ReasoningSetting {
            control: ReasoningControl::TemplateFlag {
                budget_field: None,
                budgets: Budgets::default(),
            },
            default: Some(Reasoning::Low),
        };
        let req = ModelRequest {
            system: "S",
            tools: &[],
            messages: &[],
            max_output_tokens: 32_000,
            timeout: None,
            reasoning: None,
            phase: None,
            ai_mode: None,
            hub_project: None,
        };
        let body_max_tokens = request_body(&local, &req, false)?;
        assert_eq!(body_max_tokens["max_tokens"], 4_096);
        assert_eq!(
            body_max_tokens["chat_template_kwargs"],
            json!({"enable_thinking": true, "thinking_budget": 1_024})
        );
        let body_completion = request_body(&local, &req, true)?;
        assert_eq!(body_completion["max_completion_tokens"], 4_096);
        assert!(body_completion.get("max_tokens").is_none());

        // Custom budget_field takes min(level_budget, max_reasoning_tokens).
        local.reasoning = ReasoningSetting {
            control: ReasoningControl::TemplateFlag {
                budget_field: Some("reasoning_budget".into()),
                budgets: Budgets {
                    low: Some(2_048),
                    medium: Some(512),
                    high: Some(8_192),
                },
            },
            default: Some(Reasoning::Low),
        };
        let capped = request_body(&local, &req, false)?;
        assert_eq!(capped["chat_template_kwargs"]["reasoning_budget"], 1_024);
        let mut med_req = req;
        med_req.reasoning = Some(Reasoning::Medium);
        let med_body = request_body(&local, &med_req, false)?;
        assert_eq!(med_body["chat_template_kwargs"]["reasoning_budget"], 512);

        // 2. SparksmithAccount relay caps body in eu-sovereign, keeps frontier uncapped,
        //    and emits X-Sparksmith-* budget & escalation headers only for SparksmithAccount.
        let relay = ModelProfile::sparksmith_account("").with_thinking_budget(ThinkingBudget {
            sovereign_max_output_tokens: Some(3_072),
            max_reasoning_tokens: Some(1_024),
        });
        let mut sov_req = req;
        sov_req.ai_mode = Some("eu-sovereign");
        let sov_body = request_body(&relay, &sov_req, false)?;
        assert_eq!(sov_body["max_tokens"], 3_072);
        assert_eq!(sov_body["reasoning_effort"], "low");

        let mut front_req = req;
        front_req.ai_mode = Some("frontier");
        let front_body = request_body(&relay, &front_req, false)?;
        assert_eq!(front_body["max_tokens"], 32_000);

        let wire = ScriptedWire::new(vec![reply(json!({"content": "ok"}), "stop")]);
        let mut backend = OpenAiBackend::new(relay, wire);
        backend.set_harness_headers(super::super::HarnessHeaders {
            phase_turn: Some(26),
            escalate_tier: Some("frontier".into()),
            escalate_reason: Some("phase_turn_limit".into()),
            ..super::super::HarnessHeaders::default()
        });
        backend.send(&sov_req)?;
        let (_, headers, _, _) = &backend.wire.posts[0];
        assert!(headers.contains(&(
            "X-Sparksmith-Sovereign-Max-Output-Tokens".into(),
            "3072".into()
        )));
        assert!(headers.contains(&("X-Sparksmith-Max-Reasoning-Tokens".into(), "1024".into())));
        assert!(headers.contains(&("X-Sparksmith-Phase-Turn".into(), "26".into())));
        assert!(headers.contains(&("X-Sparksmith-Escalate-Tier".into(), "frontier".into())));
        assert!(headers.contains(&(
            "X-Sparksmith-Escalate-Reason".into(),
            "phase_turn_limit".into()
        )));
        Ok(())
    }

    #[test]
    fn parse_reply_extracts_cached_tokens_across_openai_llamacpp_and_sglang_shapes() -> Result<()> {
        // llama.cpp timings.cache_n
        let llama = json!({
            "model": "local-gguf",
            "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5000, "completion_tokens": 40},
            "timings": {"cache_n": 4600}
        });
        let got = parse(&llama)?;
        assert_eq!(got.usage.cache_read_tokens, 4600);
        assert_eq!(got.usage.input_tokens, 400);

        // SGLang / DeepSeek prompt_cache_hit_tokens
        let sglang = json!({
            "model": "local-sglang",
            "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3000, "completion_tokens": 30, "prompt_cache_hit_tokens": 2700}
        });
        let got = parse(&sglang)?;
        assert_eq!(got.usage.cache_read_tokens, 2700);
        assert_eq!(got.usage.input_tokens, 300);

        // Proxy forwarding Anthropic-style cache_read_input_tokens
        let proxy = json!({
            "model": "proxy",
            "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 2000, "completion_tokens": 20, "cache_read_input_tokens": 1500}
        });
        let got = parse(&proxy)?;
        assert_eq!(got.usage.cache_read_tokens, 1500);
        assert_eq!(got.usage.input_tokens, 500);
        Ok(())
    }
}
