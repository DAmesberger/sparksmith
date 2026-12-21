//! Runs plugin modules in a bounded wasmi sandbox: the one host of the one
//! plugin ABI (`docs/design/extension-abi-design.md` §2.6). This slice
//! serves capabilities of effect `none` only, which is what a generator's
//! `generate-part` is.
//!
//! A module is checked before anything runs (size, a valid core module of
//! the allowed features with no float instruction, imports only of the
//! three host functions, no start function, the ABI exports, a memory
//! within the limit), then every call gets a fresh instance with a fuel
//! budget and a memory cap, so a module can waste at most bounded work and
//! keeps no state between calls. In an invoke of effect `none` the host
//! answers `call` with the fixed refusal `plugin.pure`, drops `log` and
//! answers `cancelled` with 0, so the result depends on the request alone;
//! a plugin whose capabilities are all of effect `none` may import nothing. Results are decoded with the canonical
//! codec and checked ([`validate`]) before anyone sees them. Every refusal is
//! a [`Failure`] in plain words; nothing outside the call changes.
//!
//! The crate builds for wasm32 too, so a browser build can run generators
//! the same way (see `crates/generators-probe`, which proves that build
//! gives the same result hashes).

pub mod cancel;
#[cfg(not(target_arch = "wasm32"))]
pub mod deferred;
pub mod params;
pub mod validate;
#[cfg(not(target_arch = "wasm32"))]
pub mod worker;

use sparksmith_generator_abi::v1::{self, Description, ErrorBody, Generation, Params, Request};
use sparksmith_generator_abi::{CodecError, Failure, Generated, GeneratorRuntime, codec};
use wasmi::errors::{ErrorKind, MemoryError};
use wasmi::{
    Caller, CompilationMode, Config, Engine, Extern, ExternType, FuncType, Instance, Linker,
    Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TrapCode, TypedFunc, ValType,
};

pub use sparksmith_generator_abi as abi;

/// Execution bounds of one call. The defaults are set from GP0's
/// measurements of the chip generator (`generators/README.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Largest generator module: one function (a part from parameters),
    /// and the bound every module that offers `generate-part` is held to.
    pub module_bytes: usize,
    /// Largest module that declares the `step` capability: a whole harness
    /// (its steps, verifiers and loops), held to this bound instead
    /// (`docs/generator-plugins.md`, "Module size").
    pub step_module_bytes: usize,
    /// Fuel per call (`describe` or `generate`, instantiation included).
    pub fuel: u64,
    /// Largest linear memory, initial size included.
    pub memory_bytes: usize,
    /// Largest table (function references).
    pub table_elements: usize,
    /// Largest request written into the module.
    pub request_bytes: usize,
    /// Largest description read.
    pub description_bytes: usize,
    /// Largest response read (status byte included).
    pub response_bytes: usize,
}

impl Limits {
    /// The limits generators run under, set from GP0's measurements
    /// (`generators/README.md`): the chip module is 274 KiB, describe takes
    /// 6.0 M fuel and generate at most 1.8 M, and memory ends at 1.1 MiB.
    /// Fuel grows by about 460 per response byte, so a response at the
    /// 1 MiB bound needs about 0.5 G: the fuel matches that bound, and at
    /// the measured 1.1 G fuel per second it ends a call within about 0.5 s
    /// natively.
    pub const DEFAULT: Self = Self {
        module_bytes: 1024 * 1024,
        step_module_bytes: 4 * 1024 * 1024,
        fuel: 500_000_000,
        memory_bytes: 32 * 1024 * 1024,
        table_elements: 10_000,
        request_bytes: v1::limits::REQUEST_BYTES,
        description_bytes: v1::limits::DESCRIPTION_BYTES,
        response_bytes: v1::limits::RESPONSE_BYTES,
    };
}

impl Limits {
    /// The limits of an invoke of `effect`, one table by effect
    /// (`docs/design/extension-abi-design.md` §2.6): [`Limits::DEFAULT`]
    /// for effect `none`; `None` for `read` and `edit`, which this host
    /// does not serve yet (their limits are set from measurement in S9).
    pub fn for_effect(effect: v1::Effect) -> Option<Self> {
        match effect {
            v1::Effect::None => Some(Self::DEFAULT),
            v1::Effect::Read | v1::Effect::Edit => None,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The wasmi generator runtime.
pub struct WasmiRuntime {
    engine: Engine,
    limits: Limits,
}

/// A checked, compiled module. Each call instantiates it afresh.
pub struct Loaded<'r> {
    runtime: &'r WasmiRuntime,
    module: Module,
    /// Whether it imports any host function (then its description must
    /// offer a capability of an effect other than `none`).
    imports: bool,
    /// Its size in bytes: what it declares decides the bound it is held to.
    bytes: usize,
}

/// The raw reply of a `generate` call: its status byte and body, before
/// decoding, with the fuel the call took.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raw {
    pub status: u8,
    pub body: Vec<u8>,
    pub fuel_used: u64,
    /// The module's linear memory at the end of the call.
    pub memory_bytes: usize,
}

fn fail(code: &str, message: impl Into<String>) -> Failure {
    Failure::one(code, message.into())
}

fn check_module_size(bytes: usize, limit: usize) -> Result<(), Failure> {
    if bytes > limit {
        return Err(fail(
            "generator.too_large",
            format!(
                "The generator module is {bytes} bytes, more than the {limit} a generator may be. It was not run."
            ),
        ));
    }
    Ok(())
}

/// A module that declares the `step` capability is held to the step bound.
fn check_step_module_size(bytes: usize, limit: usize) -> Result<(), Failure> {
    if bytes > limit {
        return Err(fail(
            "generator.too_large",
            format!(
                "The step plugin module is {bytes} bytes, more than the {limit} a step plugin may be. It was not run."
            ),
        ));
    }
    Ok(())
}

/// The engine configuration every plugin runs under: fuel metering, no
/// start function, and only the deterministic integer feature set that
/// rustc emits for `wasm32-unknown-unknown` with floats left out: a plugin
/// whose results are hashed (effect `none`) may contain no float
/// instruction. SIMD is not compiled into this
/// wasmi; threads, memory64 and GC are not supported by it either.
pub fn config() -> Config {
    let mut config = Config::default();
    config
        .consume_fuel(true)
        .floats(false)
        // Compile every function at load, so no call pays for compiling and
        // the fuel a call takes is the same on every call.
        .compilation_mode(CompilationMode::Eager)
        .allow_start_fn(false)
        .wasm_multi_memory(false)
        .wasm_tail_call(false)
        .wasm_extended_const(false)
        .wasm_custom_page_sizes(false)
        .wasm_wide_arithmetic(false);
    config
}

impl WasmiRuntime {
    pub fn new(limits: Limits) -> Self {
        Self {
            engine: Engine::new(&config()),
            limits,
        }
    }

    /// Like [`WasmiRuntime::new`], over an explicit engine configuration
    /// (measurement and tests). Fuel metering is always on.
    pub fn with_config(mut config: Config, limits: Limits) -> Self {
        config.consume_fuel(true);
        Self {
            engine: Engine::new(&config),
            limits,
        }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Check and compile `bytes`. Before parsing it is held to the larger
    /// bound, the step plugin's; what it declares holds it to its own when
    /// it is described: a generator to [`Limits::module_bytes`], a step
    /// plugin to [`Limits::step_module_bytes`].
    pub fn load(&self, bytes: &[u8]) -> Result<Loaded<'_>, Failure> {
        if self.limits.step_module_bytes >= self.limits.module_bytes {
            check_step_module_size(bytes.len(), self.limits.step_module_bytes)?;
        } else {
            check_module_size(bytes.len(), self.limits.module_bytes)?;
        }
        let module = Module::new(&self.engine, bytes).map_err(|e| {
            let detail = e.to_string();
            // wasmparser (pinned) words a float instruction as
            // "floating-point instruction disallowed" and a float type as
            // "floating-point support is disabled"; the refusal tests pin
            // both.
            if detail.contains("floating-point") {
                return fail(
                    "generator.float",
                    format!(
                        "The plugin uses floating-point arithmetic ({detail}), which a plugin whose results are hashed may not: its results must be the same bits on every computer. It was not run."
                    ),
                );
            }
            // wasmi (pinned) words a disabled proposal as "… support is not
            // enabled", and SIMD, which this build cannot run at all, as an
            // "unexpected SIMD opcode"; the refusal tests pin both.
            if detail.contains("SIMD")
                || detail.contains("support is not enabled")
                || detail.contains("not supported")
            {
                fail(
                    "generator.unsupported_feature",
                    format!(
                        "The generator uses a WebAssembly feature generators may not use ({detail}). It was not run."
                    ),
                )
            } else {
                fail(
                    "generator.invalid_module",
                    format!("The generator is not a valid WebAssembly module ({detail}). It was not run."),
                )
            }
        })?;
        let mut imports = false;
        for import in module.imports() {
            let expected = host_import(import.module(), import.name());
            let fits = match (expected, import.ty()) {
                (Some(ty), ExternType::Func(found)) => *found == ty,
                _ => false,
            };
            if !fits {
                return Err(fail(
                    "generator.has_imports",
                    format!(
                        "This plugin asks for the host function {}.{}, which the plugin ABI does not offer with that signature (only sparksmith.call, sparksmith.log and sparksmith.cancelled). It was not run.",
                        import.module(),
                        import.name()
                    ),
                ));
            }
            imports = true;
        }
        let mut memory = None;
        for name in [
            v1::exports::ABI,
            v1::exports::ALLOC,
            v1::exports::DESCRIBE,
            v1::exports::INVOKE,
            v1::exports::MEMORY,
        ] {
            let found = module.exports().find(|e| e.name() == name);
            let kind_ok = match (name, found.as_ref().map(|e| e.ty())) {
                (v1::exports::MEMORY, Some(ExternType::Memory(m))) => {
                    memory = Some(*m);
                    true
                }
                (v1::exports::MEMORY, _) => false,
                (_, Some(ExternType::Func(_))) => true,
                _ => false,
            };
            if !kind_ok {
                return Err(fail(
                    "generator.missing_export",
                    format!(
                        "The generator does not export \"{name}\", which ABI 1 requires. It was not run."
                    ),
                ));
            }
        }
        if let Some(memory) = memory {
            let initial = memory.minimum().saturating_mul(WASM_PAGE_BYTES);
            if initial > self.limits.memory_bytes as u64 {
                return Err(memory_refusal(self.limits.memory_bytes));
            }
        }
        Ok(Loaded {
            runtime: self,
            module,
            imports,
            bytes: bytes.len(),
        })
    }
}

/// The type of host function `module.name`, if the plugin ABI offers it.
fn host_import(module: &str, name: &str) -> Option<FuncType> {
    use ValType::{I32, I64};
    if module != v1::imports::MODULE {
        return None;
    }
    match name {
        v1::imports::CALL => Some(FuncType::new([I32, I32], [I64])),
        v1::imports::LOG => Some(FuncType::new([I32, I32, I32], [])),
        v1::imports::CANCELLED => Some(FuncType::new([], [I32])),
        _ => None,
    }
}

/// The reply of `call` in an invoke of effect `none`: a status byte and
/// the fixed refusal.
fn pure_refusal() -> Vec<u8> {
    let mut bytes = vec![v1::STATUS_ERR];
    if let Ok(encoded) = codec::encode(&v1::pure_refusal()) {
        bytes.extend_from_slice(&encoded);
    }
    bytes
}

/// Per-store state: resource limits and a re-entrancy guard while the host is
/// calling guest `sparksmith_alloc`.
struct StoreState {
    limits: StoreLimits,
    in_alloc: bool,
}

/// `call` in an invoke of effect `none`: the fixed refusal, written into a
/// buffer the module allocates; 0 when it allocates none.
fn answer_pure(caller: &mut Caller<'_, StoreState>) -> Result<u64, wasmi::Error> {
    if caller.data().in_alloc {
        return Err(wasmi::Error::new(
            "re-entrant host call during sparksmith_alloc",
        ));
    }
    let reply = pure_refusal();
    let Ok(len) = u32::try_from(reply.len()) else {
        return Ok(0);
    };
    let Some(alloc) = caller
        .get_export(v1::exports::ALLOC)
        .and_then(Extern::into_func)
    else {
        return Ok(0);
    };
    let typed = alloc.typed::<u32, u32>(&*caller)?;
    caller.data_mut().in_alloc = true;
    let allocated = typed.call(&mut *caller, len);
    caller.data_mut().in_alloc = false;
    let ptr = allocated?;
    let Some(memory) = caller
        .get_export(v1::exports::MEMORY)
        .and_then(Extern::into_memory)
    else {
        return Ok(0);
    };
    if ptr == 0
        || memory
            .write(
                &mut *caller,
                usize::try_from(ptr).unwrap_or(usize::MAX),
                &reply,
            )
            .is_err()
    {
        return Ok(0);
    }
    Ok((u64::from(ptr) << 32) | u64::from(len))
}

/// The WebAssembly page size (custom page sizes are refused).
const WASM_PAGE_BYTES: u64 = 64 * 1024;

fn memory_refusal(limit: usize) -> Failure {
    fail(
        "generator.memory_limit",
        format!(
            "The generator needed more than its {} MiB of memory. Nothing was changed.",
            limit / (1024 * 1024)
        ),
    )
}

/// Map a wasmi error during a call to a refusal in plain words.
fn call_failure(error: &wasmi::Error, limits: &Limits) -> Failure {
    if matches!(
        error.kind(),
        ErrorKind::Memory(MemoryError::ResourceLimiterDeniedAllocation)
    ) {
        return memory_refusal(limits.memory_bytes);
    }
    match error.as_trap_code() {
        Some(TrapCode::OutOfFuel) => fail(
            "generator.out_of_fuel",
            "The generator did not finish within its work limit. Nothing was changed.",
        ),
        Some(TrapCode::GrowthOperationLimited) => memory_refusal(limits.memory_bytes),
        Some(code) => fail(
            "generator.trapped",
            format!(
                "The generator stopped with an internal error ({}). Nothing was changed.",
                code.trap_message()
            ),
        ),
        None => fail(
            "generator.trapped",
            format!("The generator stopped with an internal error ({error}). Nothing was changed."),
        ),
    }
}

fn invalid_output(what: &str, error: &CodecError) -> Failure {
    fail(
        "generator.invalid_output",
        format!("The generator returned an unreadable {what}: {error}. Nothing was changed."),
    )
}

/// A fresh instance and its memory.
struct Call {
    store: Store<StoreState>,
    instance: Instance,
    memory: Memory,
    limits: Limits,
}

impl Call {
    fn func<P: wasmi::WasmParams, R: wasmi::WasmResults>(
        &self,
        name: &str,
    ) -> Result<TypedFunc<P, R>, Failure> {
        self.instance
            .get_typed_func::<P, R>(&self.store, name)
            .map_err(|_| {
                fail(
                    "generator.missing_export",
                    format!("The generator's \"{name}\" export has the wrong signature for ABI 1. It was not run."),
                )
            })
    }

    fn check_abi(&mut self) -> Result<(), Failure> {
        let abi = self.func::<(), u32>(v1::exports::ABI)?;
        let version = abi
            .call(&mut self.store, ())
            .map_err(|e| call_failure(&e, &self.limits))?;
        if version != v1::ABI {
            return Err(fail(
                "generator.abi_mismatch",
                format!(
                    "The generator speaks ABI {version}; this application runs ABI {}. It was not run.",
                    v1::ABI
                ),
            ));
        }
        Ok(())
    }

    /// Read `(ptr << 32) | len` from memory, at most `limit` bytes.
    fn read(&self, packed: u64, limit: usize, what: &str) -> Result<Vec<u8>, Failure> {
        let len = usize::try_from(packed & 0xffff_ffff).unwrap_or(usize::MAX);
        let ptr = usize::try_from(packed >> 32).unwrap_or(usize::MAX);
        if len > limit {
            return Err(fail(
                "generator.output_too_large",
                format!(
                    "The generator returned a {what} of {len} bytes, more than the {limit} allowed. Nothing was changed."
                ),
            ));
        }
        let mut bytes = vec![0u8; len];
        self.memory
            .read(&self.store, ptr, &mut bytes)
            .map_err(|_| {
                fail(
                    "generator.invalid_output",
                    format!("The generator's {what} lies outside its memory. Nothing was changed."),
                )
            })?;
        Ok(bytes)
    }

    fn fuel_used(&self) -> u64 {
        self.limits
            .fuel
            .saturating_sub(self.store.get_fuel().unwrap_or(0))
    }
}

impl Loaded<'_> {
    fn start(&self) -> Result<Call, Failure> {
        let limits = self.runtime.limits;
        let store_limits = StoreLimitsBuilder::new()
            .memory_size(limits.memory_bytes)
            .table_elements(limits.table_elements)
            .instances(1)
            .memories(1)
            .tables(1)
            .trap_on_grow_failure(true)
            .build();
        let mut store = Store::new(
            &self.runtime.engine,
            StoreState {
                limits: store_limits,
                in_alloc: false,
            },
        );
        store.limiter(|s| &mut s.limits);
        store
            .set_fuel(limits.fuel)
            .map_err(|e| call_failure(&e, &limits))?;
        let mut linker = Linker::<StoreState>::new(&self.runtime.engine);
        if self.imports {
            // Effect `none`: the only effect this host serves.
            let link = |e: wasmi::errors::LinkerError| {
                fail(
                    "generator.has_imports",
                    format!("The host could not offer its functions ({e}). It was not run."),
                )
            };
            linker
                .func_wrap(
                    v1::imports::MODULE,
                    v1::imports::CALL,
                    |mut caller: Caller<'_, StoreState>, _ptr: u32, _len: u32| {
                        answer_pure(&mut caller)
                    },
                )
                .map_err(link)?;
            linker
                .func_wrap(
                    v1::imports::MODULE,
                    v1::imports::LOG,
                    |_: Caller<'_, StoreState>, _level: u32, _ptr: u32, _len: u32| {},
                )
                .map_err(link)?;
            linker
                .func_wrap(
                    v1::imports::MODULE,
                    v1::imports::CANCELLED,
                    |_: Caller<'_, StoreState>| -> u32 { 0 },
                )
                .map_err(link)?;
        }
        let instance = linker
            .instantiate_and_start(&mut store, &self.module)
            .map_err(|e| call_failure(&e, &limits))?;
        let memory = instance
            .get_memory(&store, v1::exports::MEMORY)
            .ok_or_else(|| {
                fail(
                    "generator.missing_export",
                    "The generator does not export its memory. It was not run.",
                )
            })?;
        let mut call = Call {
            store,
            instance,
            memory,
            limits,
        };
        call.check_abi()?;
        Ok(call)
    }

    /// The module's description, decoded and checked: a generator's, held
    /// to the generator bound.
    pub fn describe(&self) -> Result<Description, Failure> {
        check_module_size(self.bytes, self.runtime.limits.module_bytes)?;
        let limit = self.runtime.limits.description_bytes;
        let bytes = self.describe_raw()?;
        let description: Description =
            codec::decode(&bytes, limit).map_err(|e| invalid_output("description", &e))?;
        validate::description(&description)?;
        if self.imports && description.pure() {
            return Err(fail(
                "generator.has_imports",
                "This plugin imports host functions, but every capability it offers is of effect none, which may import nothing. It was not run.",
            ));
        }
        Ok(description)
    }

    /// Run `sparksmith_describe` and return its bytes as the module wrote
    /// them, unchecked.
    pub fn describe_raw(&self) -> Result<Vec<u8>, Failure> {
        let mut call = self.start()?;
        let describe = call.func::<(), u64>(v1::exports::DESCRIBE)?;
        let packed = describe
            .call(&mut call.store, ())
            .map_err(|e| call_failure(&e, &call.limits))?;
        call.read(packed, call.limits.description_bytes, "description")
    }

    /// Run `sparksmith_invoke` on raw request bytes (an encoded
    /// `Invoke` of any capability) and return the raw reply.
    pub fn invoke_raw(&self, request: &[u8]) -> Result<Raw, Failure> {
        let limit = self.runtime.limits.request_bytes;
        if request.len() > limit {
            return Err(fail(
                "generator.request_too_large",
                format!(
                    "The request is {} bytes, more than the {limit} a generator accepts. It was not run.",
                    request.len()
                ),
            ));
        }
        let mut call = self.start()?;
        let len = u32::try_from(request.len()).map_err(|_| {
            fail(
                "generator.request_too_large",
                "The request is too large. It was not run.",
            )
        })?;
        let alloc = call.func::<u32, u32>(v1::exports::ALLOC)?;
        call.store.data_mut().in_alloc = true;
        let allocated = alloc.call(&mut call.store, len);
        call.store.data_mut().in_alloc = false;
        let ptr = allocated.map_err(|e| call_failure(&e, &call.limits))?;
        if ptr == 0 {
            return Err(fail(
                "generator.request_refused",
                "The generator could not take the request (it allocated no buffer). Nothing was changed.",
            ));
        }
        let at = usize::try_from(ptr).unwrap_or(usize::MAX);
        call.memory
            .write(&mut call.store, at, request)
            .map_err(|_| {
                fail(
                    "generator.invalid_output",
                    "The generator's request buffer lies outside its memory. Nothing was changed.",
                )
            })?;
        let generate = call.func::<(u32, u32), u64>(v1::exports::INVOKE)?;
        let packed = generate
            .call(&mut call.store, (ptr, len))
            .map_err(|e| call_failure(&e, &call.limits))?;
        let bytes = call.read(packed, call.limits.response_bytes, "response")?;
        let fuel_used = call.fuel_used();
        let memory_bytes = call.memory.data_size(&call.store);
        let Some((&status, body)) = bytes.split_first() else {
            return Err(fail(
                "generator.invalid_output",
                "The generator returned an empty response. Nothing was changed.",
            ));
        };
        Ok(Raw {
            status,
            body: body.to_vec(),
            fuel_used,
            memory_bytes,
        })
    }

    /// Run `request` (the `generate-part` capability, effect `none`) and
    /// return the validated result.
    pub fn generate(&self, request: &Request) -> Result<Generated, Failure> {
        check_module_size(self.bytes, self.runtime.limits.module_bytes)?;
        if self.imports {
            // Checks that a plugin with imports offers some other effect.
            self.describe()?;
        }
        let bytes = codec::encode(&request.invoke()).map_err(|e| {
            fail(
                "generator.request_invalid",
                format!("The request could not be written: {e}. It was not run."),
            )
        })?;
        let raw = self.invoke_raw(&bytes)?;
        let limit = self.runtime.limits.response_bytes;
        match raw.status {
            v1::STATUS_OK => {
                let generation: Generation =
                    codec::decode(&raw.body, limit).map_err(|e| invalid_output("part", &e))?;
                validate::generation(&generation, request.scope)?;
                Ok(Generated {
                    result_hash: sparksmith_generator_abi::result_hash(&raw.body),
                    canonical: raw.body,
                    generation,
                    fuel_used: Some(raw.fuel_used),
                })
            }
            v1::STATUS_ERR => {
                let body: ErrorBody = codec::decode(&raw.body, limit)
                    .map_err(|e| invalid_output("error report", &e))?;
                if body.errors.is_empty() {
                    return Err(fail(
                        "generator.invalid_output",
                        "The generator refused the request without saying why. Nothing was changed.",
                    ));
                }
                Err(Failure {
                    problems: body.errors,
                })
            }
            other => Err(fail(
                "generator.invalid_output",
                format!("The generator returned an unknown status {other}. Nothing was changed."),
            )),
        }
    }
}

/// Most suggestions one [`v1::DERIVE_PARAMS`] reply may carry: no more than
/// a description may declare parameters.
const MAX_SUGGESTIONS: usize = 512;

impl Loaded<'_> {
    /// Run the [`v1::DERIVE_PARAMS`] capability at `params` and return the
    /// module's suggestions, decoded and bounded. A module built before the
    /// capability existed refuses it as unknown: it suggests nothing. A
    /// suggestion is checked against the description by whoever applies it.
    pub fn derive_params(&self, params: &Params) -> Result<Params, Failure> {
        check_module_size(self.bytes, self.runtime.limits.module_bytes)?;
        let invoke = v1::Invoke {
            abi: v1::ABI,
            capability: v1::DERIVE_PARAMS.into(),
            params: params.clone(),
            scope: None,
        };
        let bytes = codec::encode(&invoke).map_err(|e| {
            fail(
                "generator.request_invalid",
                format!("The request could not be written: {e}. It was not run."),
            )
        })?;
        let raw = self.invoke_raw(&bytes)?;
        let limit = self.runtime.limits.response_bytes;
        match raw.status {
            v1::STATUS_OK => {
                let suggested: Params = codec::decode(&raw.body, limit)
                    .map_err(|e| invalid_output("suggestion", &e))?;
                if suggested.len() > MAX_SUGGESTIONS {
                    return Err(fail(
                        "generator.invalid_output",
                        format!(
                            "The generator suggested {} values, more than the {MAX_SUGGESTIONS} allowed. Nothing was changed.",
                            suggested.len()
                        ),
                    ));
                }
                Ok(suggested)
            }
            v1::STATUS_ERR => {
                let body: ErrorBody = codec::decode(&raw.body, limit)
                    .map_err(|e| invalid_output("error report", &e))?;
                if body.errors.iter().any(|p| p.code == "capability.unknown") {
                    return Ok(Params::new());
                }
                if body.errors.is_empty() {
                    return Err(fail(
                        "generator.invalid_output",
                        "The generator refused the suggestion without saying why. Nothing was changed.",
                    ));
                }
                Err(Failure {
                    problems: body.errors,
                })
            }
            other => Err(fail(
                "generator.invalid_output",
                format!("The generator returned an unknown status {other}. Nothing was changed."),
            )),
        }
    }
}

/// What one step of a harness plugin returned and took.
#[cfg(feature = "step")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stepped {
    /// The next state and the requests, within the wire's bounds
    /// ([`sparksmith_generator_abi::step::Output::check`]).
    pub output: sparksmith_generator_abi::step::Output,
    pub fuel_used: u64,
    /// The module's linear memory at the end of the step.
    pub memory_bytes: usize,
}

#[cfg(feature = "step")]
impl Loaded<'_> {
    /// The description of a harness plugin, decoded and checked
    /// ([`validate::harness_description`]). Such a plugin is of effect
    /// `none` and imports nothing.
    pub fn describe_harness(&self) -> Result<Description, Failure> {
        check_step_module_size(self.bytes, self.runtime.limits.step_module_bytes)?;
        let limit = self.runtime.limits.description_bytes;
        let bytes = self.describe_raw()?;
        let description: Description =
            codec::decode(&bytes, limit).map_err(|e| invalid_output("description", &e))?;
        validate::harness_description(&description)?;
        if self.imports && description.pure() {
            return Err(fail(
                "generator.has_imports",
                "This plugin imports host functions, but every capability it offers is of effect none, which may import nothing. It was not run.",
            ));
        }
        Ok(description)
    }

    /// One step (the `step` capability, effect `none`): a fresh instance
    /// gets `state` (empty at the start) and `event`, and its output is
    /// held to the wire's bounds before it is returned. A module's own
    /// refusal comes back as its problems.
    pub fn step(
        &self,
        state: &str,
        event: &sparksmith_generator_abi::step::Event,
    ) -> Result<Stepped, Failure> {
        use sparksmith_generator_abi::step;
        let unwritten = |e: CodecError| {
            fail(
                "generator.request_invalid",
                format!("The step could not be written: {e}. It was not run."),
            )
        };
        let invoke = step::invoke(state, event).map_err(unwritten)?;
        let bytes = codec::encode(&invoke).map_err(unwritten)?;
        self.stepped(&bytes)
    }

    /// One step whose event is given as text, as a host of another
    /// version of the step wire would write it: what [`Self::step`] does
    /// after writing its event.
    pub fn step_text(&self, state: &str, event: &str) -> Result<Stepped, Failure> {
        check_step_module_size(self.bytes, self.runtime.limits.step_module_bytes)?;
        use sparksmith_generator_abi::step;
        let mut params = v1::Params::new();
        params.insert(step::PARAM_STATE.into(), v1::ParamValue::Text(state.into()));
        params.insert(step::PARAM_EVENT.into(), v1::ParamValue::Text(event.into()));
        let invoke = v1::Invoke {
            abi: v1::ABI,
            capability: step::STEP.into(),
            params,
            scope: None,
        };
        let bytes = codec::encode(&invoke).map_err(|e| {
            fail(
                "generator.request_invalid",
                format!("The step could not be written: {e}. It was not run."),
            )
        })?;
        self.stepped(&bytes)
    }

    /// The refusal of a module that cannot read the host's event: built on
    /// an older (or newer) step wire. Names the module, its ABI and the
    /// field it does not know, from its own words.
    fn wire_behind(&self, said: &str) -> Failure {
        let field = said
            .split_once("unknown field `")
            .and_then(|(_, rest)| rest.split_once('`'))
            .map(|(field, _)| field.to_owned());
        let module = self.describe_harness().map_or_else(
            |_| "The plugin".to_owned(),
            |d| format!("The plugin {} version {} (ABI {})", d.id, d.version, d.abi),
        );
        let what = field.as_deref().map_or_else(
            || "an event".to_owned(),
            |f| format!("the field `{f}` of an event"),
        );
        Failure {
            problems: vec![v1::Problem {
                code: "plugin.step_wire".into(),
                field,
                message: format!(
                    "{module} cannot read {what} this application writes: it was built on another version of the step wire, so rebuild it with this version's SDK. It said: {said} Nothing was changed."
                ),
            }],
        }
    }

    /// Run one written step and read its output or its refusal.
    fn stepped(&self, bytes: &[u8]) -> Result<Stepped, Failure> {
        use sparksmith_generator_abi::step;
        let raw = self.invoke_raw(bytes)?;
        let limit = self.runtime.limits.response_bytes;
        match raw.status {
            v1::STATUS_OK => {
                let output: step::Output =
                    codec::decode(&raw.body, limit).map_err(|e| invalid_output("step", &e))?;
                output.check().map_err(|problem| Failure {
                    problems: vec![problem],
                })?;
                Ok(Stepped {
                    output,
                    fuel_used: raw.fuel_used,
                    memory_bytes: raw.memory_bytes,
                })
            }
            v1::STATUS_ERR => {
                let body: ErrorBody = codec::decode(&raw.body, limit)
                    .map_err(|e| invalid_output("error report", &e))?;
                if body.errors.is_empty() {
                    return Err(fail(
                        "generator.invalid_output",
                        "The plugin refused the step without saying why. Nothing was changed.",
                    ));
                }
                // A module built on an older step wire cannot read an event
                // this host writes: name the module, its ABI and the field.
                if let Some(behind) = body.errors.iter().find(|p| p.code == "step.event") {
                    return Err(self.wire_behind(&behind.message));
                }
                Err(Failure {
                    problems: body.errors,
                })
            }
            other => Err(fail(
                "generator.invalid_output",
                format!("The plugin returned an unknown status {other}. Nothing was changed."),
            )),
        }
    }
}

impl GeneratorRuntime for WasmiRuntime {
    fn describe(&self, module: &[u8]) -> Result<Description, Failure> {
        // A generator is held to its bound before it is parsed.
        check_module_size(module.len(), self.limits.module_bytes)?;
        self.load(module)?.describe()
    }

    fn generate(&self, module: &[u8], request: &Request) -> Result<Generated, Failure> {
        if request.abi != v1::ABI {
            return Err(fail(
                "generator.abi_mismatch",
                format!(
                    "The request is for ABI {}; this application runs ABI {}.",
                    request.abi,
                    v1::ABI
                ),
            ));
        }
        // A generator is held to its bound before it is parsed.
        check_module_size(module.len(), self.limits.module_bytes)?;
        self.load(module)?.generate(request)
    }

    fn derive_params(&self, module: &[u8], params: &Params) -> Result<Params, Failure> {
        check_module_size(module.len(), self.limits.module_bytes)?;
        self.load(module)?.derive_params(params)
    }
}
