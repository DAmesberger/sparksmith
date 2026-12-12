//! What a model server reports of a model's context size, read where the
//! server states it and nowhere else: never guessed from the model's name,
//! and no table of models. Each source is a server's own documented answer:
//!
//! - **vLLM:** `GET {base}/models`, each entry's `max_model_len`, the
//!   context the server was started with (`ModelCard`,
//!   `vllm/entrypoints/serve/engine/protocol.py` in vllm-project/vllm).
//! - **llama.cpp:** `GET {root}/props`, `default_generation_settings.n_ctx`,
//!   the context one request gets (`tools/server/README.md`, "GET /props",
//!   in ggml-org/llama.cpp). Its `/v1/models` `meta.n_ctx_train` is what
//!   the weights were trained on, not what the server gives, so it is not
//!   read.
//! - **LiteLLM proxy:** `GET {base}/model/info`, the entry whose
//!   `model_name` is the model, `model_info.max_input_tokens`
//!   (`model_info_v1` and `_enrich_model_info_with_litellm_data`,
//!   `litellm/proxy/proxy_server.py` in BerriAI/litellm). Its `/v1/models`
//!   states no context.
//! - **Anthropic:** `GET {base}/v1/models/{model}`, `max_input_tokens`,
//!   "Maximum input context window size in tokens for this model"
//!   (platform.claude.com/docs/en/api/models).
//!
//! `{root}` is the base without a trailing `/v1`. A source that does not
//! answer, answers 404 or states no number is passed over; the first that
//! states one in [`CONTEXT_RANGE`] is the answer.
use super::wire::Wire;
use super::{AiPrivacyMode, Provider};
use crate::settings::CONTEXT_RANGE;
use serde_json::Value;

/// Where a reported context size was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// vLLM's model list (`max_model_len`).
    Vllm,
    /// llama.cpp's properties (`n_ctx`).
    LlamaCpp,
    /// A LiteLLM proxy's model info (`max_input_tokens`).
    LiteLlm,
    /// Anthropic's models API (`max_input_tokens`).
    Anthropic,
    /// Sparksmith AI relay's `GET /v1/models` (`mode_context_tokens` / `max_model_len`).
    SparksmithRelay,
}

impl Source {
    /// Where it was read, in the person's words.
    pub fn words(self) -> &'static str {
        match self {
            Self::Vllm => "the server's model list (vLLM)",
            Self::LlamaCpp => "the server's properties (llama.cpp)",
            Self::LiteLlm => "the proxy's model info (LiteLLM)",
            Self::Anthropic => "Anthropic's models API",
            Self::SparksmithRelay => "Sparksmith AI relay",
        }
    }
}

/// A context size a server stated for a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reported {
    pub tokens: u64,
    pub source: Source,
}

/// A whole number of tokens in [`CONTEXT_RANGE`], else nothing.
fn tokens(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| CONTEXT_RANGE.contains(n))
}

/// vLLM's `GET /models`: the entry for `model`, its `max_model_len`.
pub fn from_vllm(value: &Value, model: &str) -> Option<u64> {
    value["data"]
        .as_array()?
        .iter()
        .find(|m| m["id"].as_str() == Some(model))
        .and_then(|m| tokens(&m["max_model_len"]))
}

/// llama.cpp's `GET /props`: `default_generation_settings.n_ctx`.
pub fn from_llama_cpp(value: &Value) -> Option<u64> {
    tokens(&value["default_generation_settings"]["n_ctx"])
}

/// A LiteLLM proxy's `GET /model/info`: the entry named `model`, its
/// `model_info.max_input_tokens`.
pub fn from_litellm(value: &Value, model: &str) -> Option<u64> {
    value["data"]
        .as_array()?
        .iter()
        .filter(|m| m["model_name"].as_str() == Some(model))
        .find_map(|m| tokens(&m["model_info"]["max_input_tokens"]))
}

/// Anthropic's `GET /v1/models/{model}`: `max_input_tokens`.
pub fn from_anthropic(value: &Value) -> Option<u64> {
    tokens(&value["max_input_tokens"])
}

/// Sparksmith AI relay's `GET /v1/models`: resolves `mode_context_tokens[mode]`
/// (entry-level or top-level) when `ai_mode` is given, falling back to the
/// matching entry's `max_model_len`.
pub fn from_sparksmith_relay(
    value: &Value,
    model: &str,
    ai_mode: Option<AiPrivacyMode>,
) -> Option<u64> {
    let list = value["data"].as_array();
    let entry = list.and_then(|arr| {
        arr.iter()
            .find(|m| m["id"].as_str() == Some(model))
            .or_else(|| {
                arr.iter()
                    .find(|m| m["id"].as_str() == Some(super::account::SPARKSMITH_AI_MODEL))
            })
            .or_else(|| arr.first())
    });
    if let Some(mode) = ai_mode {
        let key = mode.as_header();
        if let Some(n) = entry
            .and_then(|e| e.get("mode_context_tokens"))
            .and_then(|m| m.get(key))
            .and_then(tokens)
        {
            return Some(n);
        }
        if let Some(n) = value
            .get("mode_context_tokens")
            .and_then(|m| m.get(key))
            .and_then(tokens)
        {
            return Some(n);
        }
    }
    entry.and_then(|e| tokens(&e["max_model_len"]))
}

/// Ask the server behind `wire` what context it gives `model`, from the
/// sources of its kind in turn; `None` when none states one. Nothing here
/// fails a connection: a source that does not answer is passed over.
pub fn read(wire: &mut dyn Wire, provider: Provider, model: &str) -> Option<Reported> {
    read_for_mode(wire, provider, model, None)
}

/// Like [`read`], also passing optional [`AiPrivacyMode`] for
/// [`Provider::SparksmithAccount`] so mode-specific context windows
/// (`mode_context_tokens`) resolve accurately.
pub fn read_for_mode(
    wire: &mut dyn Wire,
    provider: Provider,
    model: &str,
    ai_mode: Option<AiPrivacyMode>,
) -> Option<Reported> {
    let found = |tokens: Option<u64>, source| tokens.map(|tokens| Reported { tokens, source });
    match provider {
        Provider::Anthropic => {
            // A model id is letters, digits, '-', '.' and '_'; anything
            // else is not asked for in a path.
            let plain = model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b));
            if model.is_empty() || !plain {
                return None;
            }
            let headers = [("anthropic-version", super::anthropic::API_VERSION)];
            let path = format!("/v1/models/{model}");
            let value = wire.get(&path, false, &headers).ok()?;
            found(from_anthropic(&value), Source::Anthropic)
        }
        Provider::SparksmithAccount => {
            let headers: Vec<(&str, &str)> = ai_mode
                .map(|m| vec![("X-Sparksmith-Mode", m.as_header())])
                .unwrap_or_default();
            let value = wire.get("/models", false, &headers).ok()?;
            found(
                from_sparksmith_relay(&value, model, ai_mode),
                Source::SparksmithRelay,
            )
        }
        Provider::OpenAiCompatible => {
            let vllm = wire
                .get("/models", false, &[])
                .ok()
                .and_then(|v| from_vllm(&v, model));
            found(vllm, Source::Vllm)
                .or_else(|| {
                    let props = wire.get("/props", true, &[]).ok();
                    found(props.as_ref().and_then(from_llama_cpp), Source::LlamaCpp)
                })
                .or_else(|| {
                    let info = wire.get("/model/info", false, &[]).ok();
                    found(
                        info.as_ref().and_then(|v| from_litellm(v, model)),
                        Source::LiteLlm,
                    )
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::wire::ScriptedWire;
    use serde_json::json;

    /// The answers as each server's documentation shows them.
    fn vllm() -> Value {
        json!({"object": "list", "data": [
            {"id": "other", "object": "model", "max_model_len": 8192},
            {"id": "qwen", "object": "model", "owned_by": "vllm", "root": "qwen",
             "max_model_len": 262_144, "permission": []}]})
    }

    fn llama_cpp() -> Value {
        json!({"default_generation_settings": {"n_ctx": 65_536, "params": {}},
            "total_slots": 1, "model_path": "model.gguf",
            "modalities": {"vision": false}})
    }

    fn litellm() -> Value {
        json!({"data": [
            {"model_name": "glm", "litellm_params": {"model": "openai/glm"},
             "model_info": {"id": "a1", "db_model": false, "max_input_tokens": null}},
            {"model_name": "claude", "model_info": {"max_input_tokens": 200_000,
             "max_tokens": 8192}}]})
    }

    #[test]
    fn each_server_s_answer_is_read_where_it_states_the_context() {
        assert_eq!(from_vllm(&vllm(), "qwen"), Some(262_144));
        assert_eq!(from_vllm(&vllm(), "missing"), None);
        assert_eq!(from_llama_cpp(&llama_cpp()), Some(65_536));
        assert_eq!(from_litellm(&litellm(), "claude"), Some(200_000));
        // Stated as null: nothing, never its max_tokens.
        assert_eq!(from_litellm(&litellm(), "glm"), None);
        assert_eq!(
            from_anthropic(
                &json!({"id": "m", "max_input_tokens": 1_000_000, "max_tokens": 128_000})
            ),
            Some(1_000_000)
        );
        // A list without the field (llama.cpp's and LiteLLM's /v1/models)
        // states nothing; so does a number out of range or not whole.
        let bare = json!({"data": [{"id": "qwen", "object": "model",
            "meta": {"n_ctx_train": 131_072}}]});
        assert_eq!(from_vllm(&bare, "qwen"), None);
        for odd in [
            json!(0),
            json!(-1),
            json!(1.5),
            json!("262144"),
            json!(20_000_000),
        ] {
            assert_eq!(
                from_llama_cpp(&json!({"default_generation_settings": {"n_ctx": odd}})),
                None
            );
        }
    }

    #[test]
    fn the_sources_are_asked_in_turn_and_silence_is_nothing() {
        let wire_with = |gets: Vec<(&str, Value)>| ScriptedWire {
            gets: gets.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            ..ScriptedWire::default()
        };
        // vLLM answers first.
        let mut wire = wire_with(vec![("/models", vllm())]);
        assert_eq!(
            read(&mut wire, Provider::OpenAiCompatible, "qwen"),
            Some(Reported {
                tokens: 262_144,
                source: Source::Vllm
            })
        );
        assert_eq!(wire.got, ["/models"]);
        // llama.cpp: its model list states no context, its root /props does.
        let bare = json!({"data": [{"id": "qwen", "meta": {"n_ctx_train": 131_072}}]});
        let mut wire = wire_with(vec![
            ("/models", bare.clone()),
            ("root:/props", llama_cpp()),
        ]);
        assert_eq!(
            read(&mut wire, Provider::OpenAiCompatible, "qwen"),
            Some(Reported {
                tokens: 65_536,
                source: Source::LlamaCpp
            })
        );
        assert_eq!(wire.got, ["/models", "root:/props"]);
        // A LiteLLM proxy whose model states its context, and one that does
        // not: nothing reported.
        let mut wire = wire_with(vec![("/models", bare.clone()), ("/model/info", litellm())]);
        assert_eq!(
            read(&mut wire, Provider::OpenAiCompatible, "claude"),
            Some(Reported {
                tokens: 200_000,
                source: Source::LiteLlm
            })
        );
        assert_eq!(read(&mut wire, Provider::OpenAiCompatible, "glm"), None);
        let mut silent = ScriptedWire::default();
        assert_eq!(read(&mut silent, Provider::OpenAiCompatible, "qwen"), None);
        assert_eq!(silent.got, ["/models", "root:/props", "/model/info"]);
        // Anthropic's models API, by the model's id; an id that is not
        // plain is not put in a path.
        let mut wire = wire_with(vec![(
            "/v1/models/claude-opus-5-5",
            json!({"id": "claude-opus-5-5", "max_input_tokens": 1_000_000}),
        )]);
        assert_eq!(
            read(&mut wire, Provider::Anthropic, "claude-opus-5-5"),
            Some(Reported {
                tokens: 1_000_000,
                source: Source::Anthropic
            })
        );
        let mut wire = ScriptedWire::default();
        assert_eq!(read(&mut wire, Provider::Anthropic, "../x"), None);
        assert!(wire.got.is_empty());

        // SparksmithAccount relay: mode_context_tokens overrides max_model_len when mode matches.
        let relay = json!({
            "object": "list",
            "data": [{
                "id": "auto",
                "object": "model",
                "max_model_len": 131_072,
                "mode_context_tokens": {
                    "eu-sovereign": 131_072,
                    "eu-hybrid": 200_000,
                    "frontier": 262_144
                }
            }]
        });
        let mut wire = wire_with(vec![("/models", relay.clone())]);
        assert_eq!(
            read_for_mode(
                &mut wire,
                Provider::SparksmithAccount,
                "auto",
                Some(AiPrivacyMode::Frontier)
            ),
            Some(Reported {
                tokens: 262_144,
                source: Source::SparksmithRelay,
            })
        );
        let mut wire = wire_with(vec![("/models", relay)]);
        assert_eq!(
            read(&mut wire, Provider::SparksmithAccount, "auto"),
            Some(Reported {
                tokens: 131_072,
                source: Source::SparksmithRelay,
            })
        );
        let mut silent_relay = ScriptedWire::default();
        assert_eq!(
            read_for_mode(
                &mut silent_relay,
                Provider::SparksmithAccount,
                "auto",
                Some(AiPrivacyMode::EuHybrid)
            ),
            None
        );
    }
}
