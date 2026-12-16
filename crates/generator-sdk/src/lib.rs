//! The toolkit generator modules are written with.
//!
//! A generator crate implements [`Generator`] and calls
//! [`export_generator!`]; the SDK supplies the ABI exports, the request and
//! response buffers, the allocator and panic handler of the module, typed
//! parameter access ([`args`]), symbol drawing ([`draw`]), land and
//! footprint drawing helpers ([`land`]) and the native golden-test harness
//! ([`golden`]).
//!
//! # Unsafe code
//!
//! The SDK itself has none but the import block of [`host`], which allows
//! it for that block alone. A WebAssembly export needs `#[unsafe(no_mangle)]`
//! (Rust has no safe way to name an exported symbol), so
//! [`export_generator!`] expands to four exported functions that allow
//! `unsafe_code` for that attribute alone; a generator crate therefore sets
//! `unsafe_code = "deny"` rather than `forbid` and writes no unsafe code of
//! its own. Buffers cross the boundary without pointer dereferences: the
//! host writes into a buffer the module allocated and handed out (see
//! [`entry`]).
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod args;
pub mod draw;
pub mod entry;
pub mod golden;
pub mod host;
pub mod land;
pub mod land_pattern;
pub mod marking;
pub mod orderable;
pub mod pins;
pub mod ports;
#[cfg(feature = "step")]
pub mod step;
pub mod units;
pub mod ux;

pub use sparksmith_generator_abi as abi;
pub use sparksmith_generator_abi::v1;

use alloc::vec::Vec;
use v1::{Capability, Description, Effect, Generation, Params, Problem, Request};

/// A generator: a pure function from complete parameters to a part body.
pub trait Generator {
    /// What the generator offers. Must be the same on every call.
    fn describe() -> Description;
    /// The part body for `request`, or the parameter problems in plain words.
    fn generate(request: &Request) -> Result<Generation, Vec<Problem>>;

    /// Make the part when the SDK will replace its estimated pads with a
    /// supplied land pattern. Package checks still apply, but a limit
    /// specific to an unused estimate need not bar the given lands.
    fn generate_for_given_lands(request: &Request) -> Result<Generation, Vec<Problem>> {
        Self::generate(request)
    }

    /// Suggested values for the parameters that follow others
    /// ([`v1::Param::derived_from`]), from the form's current `params`
    /// (complete while a form edits them, but possibly out of range): the
    /// [`v1::DERIVE_PARAMS`] capability. Integers only and deterministic,
    /// like [`Generator::generate`]. The SDK keeps only suggestions of the
    /// parameter's type and range that change a value ([`ux::derived`]);
    /// a host applies them to the parameters the person has not set by
    /// hand. None by default.
    fn derive_params(_params: &Params) -> Params {
        Params::new()
    }
}

/// The description a module reports: the generator's own with the
/// parameters the SDK applies around it (the land pattern, the pin table
/// and the part numbers).
pub fn described<G: Generator>() -> Description {
    let mut description = orderable::declare(pins::declare(land_pattern::declare(G::describe())));
    if description
        .params()
        .iter()
        .any(|p| !p.derived_from.is_empty())
    {
        description.capabilities.push(derive_capability());
    }
    description
}

/// The [`v1::DERIVE_PARAMS`] capability a module declares when any of its
/// parameters follows others: of effect none, its parameters those of the
/// part capability.
fn derive_capability() -> Capability {
    Capability {
        name: v1::DERIVE_PARAMS.into(),
        effect: Effect::None,
        title: Some("Suggest the values that follow the parameters given".into()),
        params: Vec::new(),
        rules: Vec::new(),
        presets: Vec::new(),
        part: None,
    }
}

/// `G`'s suggestions at `params` ([`Generator::derive_params`]), only those
/// a form can take ([`ux::derived`]).
pub fn derive<G: Generator>(params: &Params) -> Params {
    ux::derived(&G::describe(), params, G::derive_params(params))
}

/// `G` run for `request` with every parameter the SDK applies around it.
pub fn generate<G: Generator>(request: &Request) -> Result<Generation, Vec<Problem>> {
    orderable::generate::<G>(request)
}

/// Parse a generator's preset table: a JSON array of [`v1::Preset`]s,
/// usually `include_str!`'d from the crate's `presets.json`.
pub fn presets(json: &str) -> Result<Vec<v1::Preset>, alloc::string::String> {
    sparksmith_generator_abi::codec::read(json.as_bytes(), usize::MAX)
        .map_err(|e| alloc::format!("presets.json: {e}"))
}

/// Export `$generator` (a type implementing [`Generator`]) as the module's
/// ABI functions. Use once, in the generator crate's root.
#[macro_export]
macro_rules! export_generator {
    ($generator:ty) => {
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
            $crate::entry::describe::<$generator>()
        }

        /// ABI export: invoke the capability the request in the buffer names.
        #[allow(unsafe_code)] // An exported symbol name; see the SDK's "Unsafe code".
        #[unsafe(no_mangle)]
        pub extern "C" fn sparksmith_invoke(ptr: u32, len: u32) -> u64 {
            $crate::entry::invoke::<$generator>(ptr, len)
        }
    };
}

/// The module runtime on the generator target: the allocator `std` uses
/// there, and a panic handler that traps (the host reports
/// `generator.trapped`). A panic in a generator is a bug; generators return
/// [`Problem`]s instead.
#[cfg(all(target_arch = "wasm32", not(test)))]
mod module_runtime {
    #[global_allocator]
    static ALLOCATOR: dlmalloc::GlobalDlmalloc = dlmalloc::GlobalDlmalloc;

    #[panic_handler]
    fn on_panic(_: &core::panic::PanicInfo<'_>) -> ! {
        core::arch::wasm32::unreachable()
    }
}
