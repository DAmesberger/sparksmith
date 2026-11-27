//! The exports of a harness plugin (`docs/decision-engine.md`): a module
//! whose one capability is `step`, a pure function from its state and an
//! event to its next state and the requests the host should carry out.
//!
//! A plugin crate implements [`Plugin`] and calls
//! [`export_plugin!`](crate::export_plugin). It depends on this SDK and the
//! ABI alone; its state and its own types derive serde's traits through
//! the re-export here:
//!
//! ```ignore
//! use sparksmith_generator_sdk::step::serde::{self, Deserialize, Serialize};
//!
//! #[derive(Serialize, Deserialize)]
//! #[serde(crate = "sparksmith_generator_sdk::step::serde")]
//! struct State { phase: u32 }
//! ```
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sparksmith_generator_abi::{codec, v1};
use v1::{Capability, Description, Effect, ErrorBody, Invoke, Problem};

pub use serde;
pub use sparksmith_generator_abi::step as wire;

/// A harness plugin.
pub trait Plugin {
    /// What the plugin remembers between steps. The host keeps it as
    /// canonical JSON text and never reads it; it holds what is open, never
    /// content or settled decisions, and names its own format version.
    type State: Serialize + DeserializeOwned;
    /// The plugin's stable id.
    const ID: &'static str;
    /// Its version within its id, from 1.
    const VERSION: u32;
    const TITLE: &'static str;
    /// Its licence (SPDX).
    const LICENCE: &'static str;

    /// One step: the next state and the requests, from the state (`None`
    /// at the start) and one event. No clock, no randomness, no host call:
    /// the same state and event give the same answer. An error ends the
    /// run as failed, with these words.
    fn step(
        state: Option<Self::State>,
        event: wire::Event,
    ) -> Result<(Self::State, Vec<wire::Request>), String>;
}

/// The description a harness plugin's module reports: one capability,
/// [`wire::STEP`], of effect `none`.
pub fn description<P: Plugin>() -> Description {
    Description {
        abi: v1::ABI,
        id: P::ID.into(),
        version: P::VERSION,
        title: P::TITLE.into(),
        licence: P::LICENCE.into(),
        deterministic: true,
        capabilities: vec![Capability {
            name: wire::STEP.into(),
            effect: Effect::None,
            title: Some("One step of a run".into()),
            params: Vec::new(),
            rules: Vec::new(),
            presets: Vec::new(),
            part: None,
        }],
        needs: Vec::new(),
    }
}

fn problem(code: &str, message: String) -> Problem {
    Problem {
        code: code.into(),
        field: None,
        message,
    }
}

/// One step, from request bytes (the ABI's `Invoke`) to reply bytes (the
/// status byte, then the canonical output or the error report). What the
/// module's `sparksmith_invoke` does, and what a native test can call.
pub fn run<P: Plugin>(request: &[u8]) -> Vec<u8> {
    let answer = (|| -> Result<Vec<u8>, Problem> {
        let invoke: Invoke = codec::decode(request, v1::limits::REQUEST_BYTES)
            .map_err(|e| problem("request.invalid", e.to_string()))?;
        let (state, event) = wire::read(&invoke)?;
        let state = state
            .map(|text| codec::decode::<P::State>(text.as_bytes(), wire::limits::STATE_BYTES))
            .transpose()
            .map_err(|e| problem("state.invalid", e.to_string()))?;
        let (state, requests) =
            P::step(state, event).map_err(|why| problem("step.refused", why))?;
        let state = codec::encode(&state)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or_else(|| problem("step.encode", "the state did not encode".into()))?;
        codec::encode(&wire::Output { state, requests })
            .map_err(|e| problem("step.encode", e.to_string()))
    })();
    match answer {
        Ok(body) => {
            let mut bytes = Vec::with_capacity(body.len() + 1);
            bytes.push(v1::STATUS_OK);
            bytes.extend_from_slice(&body);
            bytes
        }
        Err(error) => {
            let mut bytes = vec![v1::STATUS_ERR];
            // Unencodable errors leave the body empty: the host refuses
            // that as invalid output.
            if let Ok(body) = codec::encode(&ErrorBody {
                errors: vec![error],
            }) {
                bytes.extend_from_slice(&body);
            }
            bytes
        }
    }
}

/// `sparksmith_describe`.
pub fn describe<P: Plugin>() -> u64 {
    crate::entry::reply(codec::encode(&description::<P>()).unwrap_or_default())
}

/// `sparksmith_invoke`: one step.
pub fn invoke<P: Plugin>(ptr: u32, len: u32) -> u64 {
    match crate::entry::take_request(ptr, len) {
        Some(request) => crate::entry::reply(run::<P>(&request)),
        None => crate::entry::reply(vec![v1::STATUS_ERR]),
    }
}

/// Export `$plugin` (a type implementing [`Plugin`]) as the module's ABI
/// functions. Use once, in the plugin crate's root.
#[macro_export]
macro_rules! export_plugin {
    ($plugin:ty) => {
        /// ABI export: the ABI version.
        #[allow(unsafe_code)] // An exported symbol name; see the SDK's "Unsafe code".
        #[unsafe(no_mangle)]
        pub extern "C" fn sparksmith_abi() -> u32 {
            $crate::entry::abi()
        }

        /// ABI export: a request buffer.
        #[allow(unsafe_code)] // An exported symbol name; see the SDK's "Unsafe code".
        #[unsafe(no_mangle)]
        pub extern "C" fn sparksmith_alloc(len: u32) -> u32 {
            $crate::entry::alloc(len)
        }

        /// ABI export: the canonical description.
        #[allow(unsafe_code)] // An exported symbol name; see the SDK's "Unsafe code".
        #[unsafe(no_mangle)]
        pub extern "C" fn sparksmith_describe() -> u64 {
            $crate::step::describe::<$plugin>()
        }

        /// ABI export: one step, from the state and the event in the buffer.
        #[allow(unsafe_code)] // An exported symbol name; see the SDK's "Unsafe code".
        #[unsafe(no_mangle)]
        pub extern "C" fn sparksmith_invoke(ptr: u32, len: u32) -> u64 {
            $crate::step::invoke::<$plugin>(ptr, len)
        }
    };
}
