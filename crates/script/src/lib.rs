//! Pure, deterministic QuickJS-in-Wasm sandbox running on `wasmi`.
//!
//! This crate embeds QuickJS-ng 0.17.0 (MIT) compiled to a minimal `wasm32`
//! reactor module (`assets/quickjs_sandbox.wasm`) and runs it under `wasmi`
//! for sandboxed ES2023 JavaScript workflows (such as AI agent dynamic
//! scripting over Sparksmith's gated automation surface). Execution enforces:
//!
//! - Deterministic execution (`wasmi` `"deterministic"` NaN canonicalization,
//!   no `Date`, no `Math.random`, zero ambient WASI clock/randomness/I/O).
//! - No dynamic code generation (`eval` and `Function` constructor disabled;
//!   `Function.prototype`, core built-in prototypes, and `globalThis` frozen).
//! - Strict fuel metering (`wasmi` fuel) and linear + JS heap/stack memory caps.
//! - Zero ambient engine/filesystem/network authority: a script can only invoke
//!   the explicit [`HostApi`] callback passed to its call.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;
use wasmi::errors::{ErrorKind, MemoryError};
use wasmi::{
    Caller, CompilationMode, Config, Engine, Instance, Linker, Memory, Module, Store, StoreLimits,
    StoreLimitsBuilder, TrapCode, TypedFunc, TypedResumableCall,
};

/// Authoritative script engine identifier for format/manifest/contract locking.
pub const SCRIPT_ENGINE: &str = "quickjs";
/// Authoritative script API contract version under `FILE_VERSION = 1`.
pub const SCRIPT_API_VERSION: u32 = 1;

/// Maximum compiled function slots inside one [`Sandbox`] instance.
pub const MAX_SLOTS: u32 = 1024;
/// Default fuel budget for sandbox initialization (`_initialize` + `sb_init`).
const INIT_FUEL: u64 = 50_000_000;
/// Default fuel budget for syntax checking / compiling one script.
pub const DEFAULT_COMPILE_FUEL: u64 = 10_000_000;
/// Default Wasm linear memory limit (8 MiB; guest initial memory is 2 MiB).
pub const DEFAULT_WASM_MEMORY_BYTES: usize = 8 * 1024 * 1024;
/// Default QuickJS heap memory limit (2 MiB).
pub const DEFAULT_JS_MEMORY_BYTES: u32 = 2 * 1024 * 1024;
/// Default QuickJS C stack limit (128 KiB, inside the guest's 512 KiB stack).
pub const DEFAULT_JS_STACK_BYTES: u32 = 128 * 1024;
/// Default fuel budget for a single sandbox evaluation.
pub const DEFAULT_EVAL_FUEL: u64 = 2_000_000;
/// Wasm linear memory limit for AI dynamic workflow scripts (32 MiB).
pub const WORKFLOW_WASM_MEMORY_BYTES: usize = 32 * 1024 * 1024;
/// QuickJS heap memory limit for AI dynamic workflow scripts (16 MiB).
pub const WORKFLOW_JS_MEMORY_BYTES: u32 = 16 * 1024 * 1024;
/// QuickJS C stack limit for AI dynamic workflow scripts (128 KiB).
pub const WORKFLOW_JS_STACK_BYTES: u32 = 128 * 1024;
/// Maximum UTF-8 byte length of a single string read across the guest-host boundary (8 MiB).
pub const MAX_GUEST_STRING_BYTES: usize = 8 * 1024 * 1024;
/// Dedicated fuel slice reserved for guest allocation while marshalling a host response.
const HOST_MARSHAL_FUEL: u64 = 100_000;
/// Fuel slice size for polling cancellation between resumable execution slices.
const CANCEL_FUEL_SLICE: u64 = 1_000_000;

/// Embedded QuickJS-ng 0.17.0 (MIT) Wasm reactor guest built by `guest/build.sh`.
const GUEST_WASM: &[u8] = include_bytes!("../assets/quickjs_sandbox.wasm");

/// Exact byte length of the embedded QuickJS-ng Wasm guest module.
pub const GUEST_WASM_BYTES: usize = GUEST_WASM.len();

/// Resource limits for one [`Sandbox`] instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum Wasm linear memory in bytes (must be >= 2 MiB).
    pub wasm_memory_bytes: usize,
    /// Maximum QuickJS heap allocation in bytes.
    pub js_memory_bytes: u32,
    /// Maximum QuickJS stack size in bytes.
    pub js_stack_bytes: u32,
}

impl Limits {
    /// Resource limits tuned for AI dynamic workflow scripts (`32 MiB` Wasm
    /// memory, `16 MiB` QuickJS heap, `128 KiB` JS stack).
    #[must_use]
    pub const fn workflow() -> Self {
        Self {
            wasm_memory_bytes: WORKFLOW_WASM_MEMORY_BYTES,
            js_memory_bytes: WORKFLOW_JS_MEMORY_BYTES,
            js_stack_bytes: WORKFLOW_JS_STACK_BYTES,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            wasm_memory_bytes: DEFAULT_WASM_MEMORY_BYTES,
            js_memory_bytes: DEFAULT_JS_MEMORY_BYTES,
            js_stack_bytes: DEFAULT_JS_STACK_BYTES,
        }
    }
}

/// Error returned by a host callback during script evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostError {
    /// Unknown domain reference.
    Reference(String),
    /// Runtime validation or host call failure.
    Runtime(String),
    /// Resource / size / call-count limit exceeded.
    Budget(String),
}

/// Explicit host API dispatcher passed into a single sandbox evaluation.
pub trait HostApi: Send + 'static {
    fn call(&mut self, method: &str, args: &[Value]) -> Result<Value, HostError>;
}

/// A host API that exposes zero methods.
#[derive(Default)]
pub struct NoopHost;

impl HostApi for NoopHost {
    fn call(&mut self, method: &str, _args: &[Value]) -> Result<Value, HostError> {
        Err(HostError::Runtime(format!(
            "host method '{method}' is not available"
        )))
    }
}

/// Failure category of a sandbox compile or evaluation call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptError {
    /// JavaScript syntax error during compilation.
    Compile(String),
    /// Fuel, memory, or call-stack budget exceeded.
    Budget(String),
    /// Host callback reported an unknown domain reference (`rule.reference`).
    Reference(String),
    /// Uncaught JS exception or invalid return shape.
    Runtime(String),
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Compile(m) | Self::Budget(m) | Self::Reference(m) | Self::Runtime(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for ScriptError {}

/// Outcome of a successful evaluation.
#[derive(Clone, Debug, PartialEq)]
pub struct EvalOutcome {
    /// JSON return value, or `None` when the JS function returned `undefined`.
    pub value: Option<Value>,
    /// `wasmi` fuel consumed during the evaluation.
    pub fuel_used: u64,
}

#[derive(Deserialize)]
struct GuestErrorBody {
    kind: String,
    message: String,
}

#[derive(Deserialize)]
struct GuestResponse {
    #[serde(default)]
    ok: Option<Value>,
    #[serde(default)]
    ok_undefined: bool,
    #[serde(default)]
    err: Option<GuestErrorBody>,
}

#[derive(Serialize)]
struct HostOk<'a> {
    ok: &'a Value,
}

#[derive(Serialize)]
struct HostErr<'a> {
    err: HostErrBody<'a>,
}

#[derive(Serialize)]
struct HostErrBody<'a> {
    kind: &'a str,
    message: &'a str,
}

struct SharedModule {
    engine: Engine,
    module: Module,
}

fn shared_module() -> Result<&'static SharedModule, ScriptError> {
    static SHARED: OnceLock<Result<SharedModule, String>> = OnceLock::new();
    let res = SHARED.get_or_init(|| {
        let mut config = Config::default();
        config
            .consume_fuel(true)
            .floats(true)
            .compilation_mode(CompilationMode::Eager)
            .allow_start_fn(false)
            .wasm_multi_memory(false)
            .wasm_tail_call(false)
            .wasm_extended_const(false)
            .wasm_custom_page_sizes(false)
            .wasm_wide_arithmetic(false);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, GUEST_WASM)
            .map_err(|e| format!("failed to load embedded QuickJS Wasm module: {e}"))?;
        Ok(SharedModule { engine, module })
    });
    res.as_ref().map_err(|e| ScriptError::Runtime(e.clone()))
}

struct StoreData {
    limits: StoreLimits,
    host: Option<Box<dyn HostApi>>,
}

struct LiveInstance {
    store: Store<StoreData>,
    memory: Memory,
    sb_alloc: TypedFunc<u32, u32>,
    sb_free: TypedFunc<u32, ()>,
    sb_clear_slots: TypedFunc<(), ()>,
    sb_check_syntax: TypedFunc<(u32, u32), u64>,
    sb_compile_slot: TypedFunc<(u32, u32, u32), u64>,
    sb_compile_body_slot: TypedFunc<(u32, u32, u32), u64>,
    sb_call_slot: TypedFunc<(u32, u32, u32, u32, u32), u64>,
    sb_eval_once: TypedFunc<(u32, u32, u32, u32, u32, u32), u64>,
}

fn instantiate(limits: Limits) -> Result<LiveInstance, ScriptError> {
    let shared = shared_module()?;
    let wasm_mem = limits.wasm_memory_bytes.max(2 * 1024 * 1024);
    let store_limits = StoreLimitsBuilder::new()
        .memory_size(wasm_mem)
        .instances(1)
        .memories(1)
        .tables(2)
        .build();
    let mut store = Store::new(
        &shared.engine,
        StoreData {
            limits: store_limits,
            host: None,
        },
    );
    store.limiter(|data| &mut data.limits);
    store
        .set_fuel(INIT_FUEL)
        .map_err(|e| ScriptError::Runtime(format!("failed to set init fuel: {e}")))?;

    let mut linker: Linker<StoreData> = Linker::new(&shared.engine);

    // The sole functional host import: per-call read-only helper dispatch.
    linker
        .func_wrap(
            "sparksmith",
            "host_call",
            |mut caller: Caller<'_, StoreData>,
             op_ptr: u32,
             op_len: u32,
             arg_ptr: u32,
             arg_len: u32|
             -> u64 { handle_host_call(&mut caller, op_ptr, op_len, arg_ptr, arg_len) },
        )
        .map_err(|e| ScriptError::Runtime(format!("linker error: {e}")))?;

    // Minimal deterministic WASI stubs required by wasi-libc (no I/O, no clock).
    // WASI errno EBADF = 8, ENOSYS = 52.
    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "clock_time_get",
            |mut caller: Caller<'_, StoreData>, _id: u32, _prec: u64, out_ptr: u32| -> u32 {
                if let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) {
                    let _ = mem.write(&mut caller, out_ptr as usize, &0u64.to_le_bytes());
                }
                0
            },
        )
        .map_err(|e| ScriptError::Runtime(format!("linker error: {e}")))?;

    linker
        .func_wrap("wasi_snapshot_preview1", "fd_close", |_fd: u32| -> u32 {
            8
        })
        .map_err(|e| ScriptError::Runtime(format!("linker error: {e}")))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_fdstat_get",
            |_fd: u32, _buf: u32| -> u32 { 8 },
        )
        .map_err(|e| ScriptError::Runtime(format!("linker error: {e}")))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_seek",
            |_fd: u32, _offset: u64, _whence: u32, _out: u32| -> u32 { 8 },
        )
        .map_err(|e| ScriptError::Runtime(format!("linker error: {e}")))?;

    linker
        .func_wrap(
            "wasi_snapshot_preview1",
            "fd_write",
            |_fd: u32, _iovs: u32, _iovs_len: u32, _nwritten: u32| -> u32 { 8 },
        )
        .map_err(|e| ScriptError::Runtime(format!("linker error: {e}")))?;

    let instance: Instance = linker
        .instantiate_and_start(&mut store, &shared.module)
        .map_err(|e| ScriptError::Runtime(format!("failed to instantiate QuickJS sandbox: {e}")))?;

    let memory = instance
        .get_memory(&store, "memory")
        .ok_or_else(|| ScriptError::Runtime("QuickJS guest missing 'memory' export".into()))?;
    let initialize = instance
        .get_typed_func::<(), ()>(&store, "_initialize")
        .map_err(|e| ScriptError::Runtime(format!("missing _initialize: {e}")))?;
    let sb_init = instance
        .get_typed_func::<(u32, u32), i32>(&store, "sb_init")
        .map_err(|e| ScriptError::Runtime(format!("missing sb_init: {e}")))?;
    let sb_alloc = instance
        .get_typed_func::<u32, u32>(&store, "sb_alloc")
        .map_err(|e| ScriptError::Runtime(format!("missing sb_alloc: {e}")))?;
    let sb_free = instance
        .get_typed_func::<u32, ()>(&store, "sb_free")
        .map_err(|e| ScriptError::Runtime(format!("missing sb_free: {e}")))?;
    let sb_clear_slots = instance
        .get_typed_func::<(), ()>(&store, "sb_clear_slots")
        .map_err(|e| ScriptError::Runtime(format!("missing sb_clear_slots: {e}")))?;
    let sb_check_syntax = instance
        .get_typed_func::<(u32, u32), u64>(&store, "sb_check_syntax")
        .map_err(|e| ScriptError::Runtime(format!("missing sb_check_syntax: {e}")))?;
    let sb_compile_slot = instance
        .get_typed_func::<(u32, u32, u32), u64>(&store, "sb_compile_slot")
        .map_err(|e| ScriptError::Runtime(format!("missing sb_compile_slot: {e}")))?;
    let sb_compile_body_slot = instance
        .get_typed_func::<(u32, u32, u32), u64>(&store, "sb_compile_body_slot")
        .map_err(|e| ScriptError::Runtime(format!("missing sb_compile_body_slot: {e}")))?;
    let sb_call_slot = instance
        .get_typed_func::<(u32, u32, u32, u32, u32), u64>(&store, "sb_call_slot")
        .map_err(|e| ScriptError::Runtime(format!("missing sb_call_slot: {e}")))?;
    let sb_eval_once = instance
        .get_typed_func::<(u32, u32, u32, u32, u32, u32), u64>(&store, "sb_eval_once")
        .map_err(|e| ScriptError::Runtime(format!("missing sb_eval_once: {e}")))?;

    initialize
        .call(&mut store, ())
        .map_err(|e| ScriptError::Runtime(format!("QuickJS _initialize failed: {e}")))?;
    let rc = sb_init
        .call(&mut store, (limits.js_memory_bytes, limits.js_stack_bytes))
        .map_err(|e| ScriptError::Runtime(format!("QuickJS sb_init failed: {e}")))?;
    if rc != 0 {
        return Err(ScriptError::Runtime(format!(
            "QuickJS sb_init returned error code {rc}"
        )));
    }

    Ok(LiveInstance {
        store,
        memory,
        sb_alloc,
        sb_free,
        sb_clear_slots,
        sb_check_syntax,
        sb_compile_slot,
        sb_compile_body_slot,
        sb_call_slot,
        sb_eval_once,
    })
}

fn handle_host_call(
    caller: &mut Caller<'_, StoreData>,
    op_ptr: u32,
    op_len: u32,
    arg_ptr: u32,
    arg_len: u32,
) -> u64 {
    let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
        return 0;
    };
    let Some(alloc_fn) = caller
        .get_export("sb_alloc")
        .and_then(|e| e.into_func())
        .and_then(|f| f.typed::<u32, u32>(&*caller).ok())
    else {
        return 0;
    };

    let op = match read_guest_string(&mem, &*caller, op_ptr, op_len) {
        Ok(s) => s,
        Err(msg) => return write_host_err(caller, &mem, &alloc_fn, "runtime", &msg),
    };
    let arg_json = match read_guest_string(&mem, &*caller, arg_ptr, arg_len) {
        Ok(s) => s,
        Err(msg) => return write_host_err(caller, &mem, &alloc_fn, "runtime", &msg),
    };
    let args: Vec<Value> = match serde_json::from_str(&arg_json) {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => {
            return write_host_err(
                caller,
                &mem,
                &alloc_fn,
                "runtime",
                "host_call arguments must be a JSON array",
            );
        }
        Err(e) => {
            return write_host_err(
                caller,
                &mem,
                &alloc_fn,
                "runtime",
                &format!("invalid host_call arguments: {e}"),
            );
        }
    };

    let mut host = caller.data_mut().host.take();
    let result = match host.as_mut() {
        Some(h) => h.call(&op, &args),
        None => Err(HostError::Runtime(format!(
            "host method '{op}' is not available"
        ))),
    };
    caller.data_mut().host = host;

    let payload = match result {
        Ok(val) => serde_json::to_vec(&HostOk { ok: &val }).unwrap_or_else(|_| {
            br#"{"err":{"kind":"runtime","message":"failed to encode host response"}}"#.to_vec()
        }),
        Err(HostError::Reference(m)) => encode_host_err("reference", &m),
        Err(HostError::Budget(m)) => encode_host_err("budget", &m),
        Err(HostError::Runtime(m)) => encode_host_err("runtime", &m),
    };

    write_guest_response(caller, &mem, &alloc_fn, &payload)
}

fn encode_host_err(kind: &str, message: &str) -> Vec<u8> {
    serde_json::to_vec(&HostErr {
        err: HostErrBody { kind, message },
    })
    .unwrap_or_else(|_| br#"{"err":{"kind":"runtime","message":"host error"}}"#.to_vec())
}

fn write_host_err(
    caller: &mut Caller<'_, StoreData>,
    mem: &Memory,
    alloc_fn: &TypedFunc<u32, u32>,
    kind: &str,
    message: &str,
) -> u64 {
    let payload = encode_host_err(kind, message);
    write_guest_response(caller, mem, alloc_fn, &payload)
}

fn write_guest_response(
    caller: &mut Caller<'_, StoreData>,
    mem: &Memory,
    alloc_fn: &TypedFunc<u32, u32>,
    bytes: &[u8],
) -> u64 {
    let Ok(len) = u32::try_from(bytes.len()) else {
        return 0;
    };
    let Some(alloc_len) = len.checked_add(1) else {
        return 0;
    };
    // Grant a small dedicated fuel slice for guest `sb_alloc` so low remaining
    // script fuel never turns host response marshalling into an InternalError.
    // Restore the exact remaining script fuel immediately afterward so fuel
    // exhaustion still traps cleanly as `ScriptError::Budget`.
    let saved_fuel = caller.get_fuel().ok();
    let _ = caller.set_fuel(HOST_MARSHAL_FUEL);
    let alloc_res = alloc_fn.call(&mut *caller, alloc_len);
    if let Some(rem) = saved_fuel {
        let _ = caller.set_fuel(rem);
    }
    let Ok(ptr) = alloc_res else {
        return 0;
    };
    if ptr == 0 {
        return 0;
    }
    if mem.write(&mut *caller, ptr as usize, bytes).is_err() {
        return 0;
    }
    if mem
        .write(&mut *caller, ptr as usize + bytes.len(), &[0u8])
        .is_err()
    {
        return 0;
    }
    (u64::from(ptr) << 32) | u64::from(len)
}

fn read_guest_string(
    mem: &Memory,
    store: impl wasmi::AsContext,
    ptr: u32,
    len: u32,
) -> Result<String, String> {
    let ptr_usize =
        usize::try_from(ptr).map_err(|_| "guest string pointer out of range".to_owned())?;
    let len_usize =
        usize::try_from(len).map_err(|_| "guest string length out of range".to_owned())?;
    if len_usize > MAX_GUEST_STRING_BYTES {
        return Err(format!(
            "guest string length {len_usize} exceeds maximum {MAX_GUEST_STRING_BYTES} bytes"
        ));
    }
    let mem_bytes = mem.data(&store);
    let end = ptr_usize
        .checked_add(len_usize)
        .filter(|&end| end <= mem_bytes.len())
        .ok_or_else(|| {
            format!(
                "guest string range {ptr_usize}..+{len_usize} out of bounds for {} bytes of guest memory",
                mem_bytes.len()
            )
        })?;
    std::str::from_utf8(&mem_bytes[ptr_usize..end])
        .map(str::to_owned)
        .map_err(|e| format!("invalid UTF-8 from guest: {e}"))
}

fn run_resumable_u64<Params: wasmi::WasmParams>(
    store: &mut Store<StoreData>,
    func: &TypedFunc<Params, u64>,
    params: Params,
    total_fuel: u64,
    mut is_cancelled: impl FnMut() -> bool,
) -> Result<(u64, u64), ScriptError> {
    if is_cancelled() {
        return Err(ScriptError::Budget("script cancelled by caller".into()));
    }
    let mut remaining_budget = total_fuel.max(1);
    let mut fuel_used: u64 = 0;
    let mut slice = remaining_budget.min(CANCEL_FUEL_SLICE);
    remaining_budget = remaining_budget.saturating_sub(slice);
    if store.set_fuel(slice).is_err() {
        return Err(ScriptError::Runtime("failed to set fuel".into()));
    }
    let mut state = func.call_resumable(&mut *store, params);
    loop {
        match state {
            Ok(TypedResumableCall::Finished(val)) => {
                let leftover = store.get_fuel().unwrap_or(0);
                fuel_used = fuel_used.saturating_add(slice.saturating_sub(leftover));
                return Ok((val, fuel_used));
            }
            Ok(TypedResumableCall::OutOfFuel(handle)) => {
                let leftover = store.get_fuel().unwrap_or(0);
                fuel_used = fuel_used.saturating_add(slice.saturating_sub(leftover));
                if is_cancelled() {
                    return Err(ScriptError::Budget("script cancelled by caller".into()));
                }
                if remaining_budget == 0 {
                    return Err(ScriptError::Budget(
                        "The script ran out of fuel (execution limit).".into(),
                    ));
                }
                slice = remaining_budget.min(CANCEL_FUEL_SLICE);
                remaining_budget = remaining_budget.saturating_sub(slice);
                if store.set_fuel(slice).is_err() {
                    return Err(ScriptError::Runtime("failed to set fuel".into()));
                }
                state = handle.resume(&mut *store);
            }
            Ok(TypedResumableCall::HostTrap(trap)) => {
                return Err(ScriptError::Runtime(format!(
                    "Sandbox host trap: {}",
                    trap.host_error()
                )));
            }
            Err(err) => return Err(classify_wasm_error(&err)),
        }
    }
}

fn classify_wasm_error(err: &wasmi::Error) -> ScriptError {
    if matches!(
        err.kind(),
        ErrorKind::Memory(MemoryError::ResourceLimiterDeniedAllocation)
    ) {
        return ScriptError::Budget("The script exceeded the sandbox memory limit.".into());
    }
    match err.as_trap_code() {
        Some(TrapCode::OutOfFuel) => {
            ScriptError::Budget("The script ran out of fuel (execution limit).".into())
        }
        Some(TrapCode::GrowthOperationLimited) => {
            ScriptError::Budget("The script exceeded the sandbox memory limit.".into())
        }
        Some(TrapCode::StackOverflow) => {
            ScriptError::Budget("The script calls functions too deeply.".into())
        }
        Some(code) => ScriptError::Runtime(format!("Sandbox trap: {}", code.trap_message())),
        None => ScriptError::Runtime(format!("Sandbox error: {err}")),
    }
}

/// Reusable, isolated QuickJS-in-Wasm sandbox instance.
///
/// Reusing a [`Sandbox`] across evaluations avoids re-initializing QuickJS
/// on every call while preserving strict isolation (prototypes and `globalThis`
/// are frozen inside the guest). If any call traps (e.g. `OutOfFuel`), the
/// guest instance is automatically torn down and replaced cleanly on the next
/// call.
pub struct Sandbox {
    limits: Limits,
    live: Option<LiveInstance>,
}

impl Sandbox {
    /// Create a new sandbox with the given resource [`Limits`].
    pub fn new(limits: Limits) -> Result<Self, ScriptError> {
        let live = instantiate(limits)?;
        Ok(Self {
            limits,
            live: Some(live),
        })
    }

    /// Create a new sandbox with [`Limits::default`].
    pub fn with_defaults() -> Result<Self, ScriptError> {
        Self::new(Limits::default())
    }

    /// Tear down and lazily recreate the guest instance on next use.
    pub fn reset(&mut self) {
        self.live = None;
    }

    fn ensure_live(&mut self) -> Result<&mut LiveInstance, ScriptError> {
        if self.live.is_none() {
            self.live = Some(instantiate(self.limits)?);
        }
        self.live
            .as_mut()
            .ok_or_else(|| ScriptError::Runtime("sandbox unavailable".into()))
    }

    fn alloc_and_write(live: &mut LiveInstance, bytes: &[u8]) -> Result<(u32, u32), ScriptError> {
        if bytes.is_empty() {
            return Ok((0, 0));
        }
        let len = u32::try_from(bytes.len())
            .map_err(|_| ScriptError::Budget("script input exceeds 4 GiB".into()))?;
        let alloc_len = len
            .checked_add(1)
            .ok_or_else(|| ScriptError::Budget("script input exceeds 4 GiB".into()))?;
        let ptr = live
            .sb_alloc
            .call(&mut live.store, alloc_len)
            .map_err(|e| classify_wasm_error(&e))?;
        if ptr == 0 {
            return Err(ScriptError::Budget(
                "QuickJS sandbox out of memory allocating input buffer.".into(),
            ));
        }
        live.memory
            .write(&mut live.store, ptr as usize, bytes)
            .map_err(|e| ScriptError::Budget(format!("failed writing guest memory: {e}")))?;
        live.memory
            .write(&mut live.store, ptr as usize + bytes.len(), &[0u8])
            .map_err(|e| ScriptError::Budget(format!("failed writing guest memory: {e}")))?;
        Ok((ptr, len))
    }

    fn free_buf(live: &mut LiveInstance, ptr: u32) {
        if ptr != 0 {
            let _ = live.sb_free.call(&mut live.store, ptr);
        }
    }

    fn decode_guest_output(
        live: &LiveInstance,
        packed: u64,
        fuel_used: u64,
    ) -> Result<EvalOutcome, ScriptError> {
        let ptr = (packed >> 32) as u32;
        let len = (packed & 0xffff_ffff) as u32;
        if ptr == 0 || len == 0 {
            return Err(ScriptError::Budget(
                "QuickJS sandbox out of memory producing output.".into(),
            ));
        }
        let json_str =
            read_guest_string(&live.memory, &live.store, ptr, len).map_err(ScriptError::Runtime)?;
        let resp: GuestResponse = serde_json::from_str(&json_str)
            .map_err(|e| ScriptError::Runtime(format!("malformed sandbox response: {e}")))?;
        if let Some(err) = resp.err {
            return Err(match err.kind.as_str() {
                "compile" => ScriptError::Compile(err.message),
                "budget" => ScriptError::Budget(err.message),
                "reference" => ScriptError::Reference(err.message),
                _ => ScriptError::Runtime(err.message),
            });
        }
        if resp.ok_undefined {
            return Ok(EvalOutcome {
                value: None,
                fuel_used,
            });
        }
        Ok(EvalOutcome {
            value: resp.ok,
            fuel_used,
        })
    }

    /// Syntax-check a JavaScript source string without executing it.
    pub fn check_syntax(&mut self, wrapped_js: &str, fuel: u64) -> Result<u64, ScriptError> {
        let fuel = fuel.max(1);
        let live = self.ensure_live()?;
        if live.store.set_fuel(fuel).is_err() {
            return Err(ScriptError::Runtime("failed to set fuel".into()));
        }
        let (ptr, len) = match Self::alloc_and_write(live, wrapped_js.as_bytes()) {
            Ok(v) => v,
            Err(e) => {
                self.live = None;
                return Err(e);
            }
        };
        let call_res = live.sb_check_syntax.call(&mut live.store, (ptr, len));
        let remaining = live.store.get_fuel().unwrap_or(0);
        let fuel_used = fuel.saturating_sub(remaining);
        match call_res {
            Ok(packed) => {
                // Free input buffer with a small separate fuel slice so cleanup never fails.
                let _ = live.store.set_fuel(100_000);
                Self::free_buf(live, ptr);
                Self::decode_guest_output(live, packed, fuel_used)?;
                Ok(fuel_used)
            }
            Err(e) => {
                self.live = None;
                Err(classify_wasm_error(&e))
            }
        }
    }

    /// Clear all compiled function slots inside this sandbox.
    pub fn clear_slots(&mut self) {
        if let Some(live) = self.live.as_mut() {
            let _ = live.store.set_fuel(DEFAULT_COMPILE_FUEL);
            if live.sb_clear_slots.call(&mut live.store, ()).is_err() {
                self.live = None;
            }
        }
    }

    /// Compile a JS function expression (e.g. `(function(api) { "use strict"; ... })`)
    /// into `slot` (`0..MAX_SLOTS`) for fast repeated calls via [`Self::call_slot`].
    pub fn compile_slot(
        &mut self,
        slot: u32,
        wrapped_js: &str,
        fuel: u64,
    ) -> Result<u64, ScriptError> {
        if slot >= MAX_SLOTS {
            return Err(ScriptError::Budget(format!(
                "script slot {slot} exceeds maximum {MAX_SLOTS}"
            )));
        }
        let fuel = fuel.max(1);
        let live = self.ensure_live()?;
        if live.store.set_fuel(fuel).is_err() {
            return Err(ScriptError::Runtime("failed to set fuel".into()));
        }
        let (ptr, len) = match Self::alloc_and_write(live, wrapped_js.as_bytes()) {
            Ok(v) => v,
            Err(e) => {
                self.live = None;
                return Err(e);
            }
        };
        let call_res = live.sb_compile_slot.call(&mut live.store, (slot, ptr, len));
        let remaining = live.store.get_fuel().unwrap_or(0);
        let fuel_used = fuel.saturating_sub(remaining);
        match call_res {
            Ok(packed) => {
                let _ = live.store.set_fuel(100_000);
                Self::free_buf(live, ptr);
                Self::decode_guest_output(live, packed, fuel_used)?;
                Ok(fuel_used)
            }
            Err(e) => {
                self.live = None;
                Err(classify_wasm_error(&e))
            }
        }
    }

    /// Compile a raw strict-mode JS function body `(api, input) => { "use strict"; body }`
    /// into `slot` (`0..MAX_SLOTS`) using QuickJS's strict `FunctionBody` grammar so
    /// unbalanced delimiters (`}); ...`) cannot break out of the wrapper and zero
    /// top-level code executes during compilation.
    pub fn compile_body_slot(
        &mut self,
        slot: u32,
        body_js: &str,
        fuel: u64,
    ) -> Result<u64, ScriptError> {
        if slot >= MAX_SLOTS {
            return Err(ScriptError::Budget(format!(
                "script slot {slot} exceeds maximum {MAX_SLOTS}"
            )));
        }
        let fuel = fuel.max(1);
        let live = self.ensure_live()?;
        if live.store.set_fuel(fuel).is_err() {
            return Err(ScriptError::Runtime("failed to set fuel".into()));
        }
        let (ptr, len) = match Self::alloc_and_write(live, body_js.as_bytes()) {
            Ok(v) => v,
            Err(e) => {
                self.live = None;
                return Err(e);
            }
        };
        let call_res = live
            .sb_compile_body_slot
            .call(&mut live.store, (slot, ptr, len));
        let remaining = live.store.get_fuel().unwrap_or(0);
        let fuel_used = fuel.saturating_sub(remaining);
        match call_res {
            Ok(packed) => {
                let _ = live.store.set_fuel(HOST_MARSHAL_FUEL);
                Self::free_buf(live, ptr);
                Self::decode_guest_output(live, packed, fuel_used)?;
                Ok(fuel_used)
            }
            Err(e) => {
                self.live = None;
                Err(classify_wasm_error(&e))
            }
        }
    }

    /// Call a previously compiled function in `slot`.
    ///
    /// - If `api_methods` is non-empty, passes a frozen `api` object exposing those
    ///   method names backed by `host`.
    /// - If `input` is `Some`, passes that JSON value as the next argument.
    pub fn call_slot(
        &mut self,
        slot: u32,
        api_methods: &[&str],
        input: Option<&Value>,
        host: Box<dyn HostApi>,
        fuel: u64,
    ) -> Result<EvalOutcome, ScriptError> {
        self.call_slot_cancellable(slot, api_methods, input, host, fuel, || false)
    }

    /// Call a previously compiled function in `slot`, polling `is_cancelled`
    /// between bounded fuel slices so tight loops abort promptly on cancellation.
    pub fn call_slot_cancellable(
        &mut self,
        slot: u32,
        api_methods: &[&str],
        input: Option<&Value>,
        host: Box<dyn HostApi>,
        fuel: u64,
        is_cancelled: impl FnMut() -> bool,
    ) -> Result<EvalOutcome, ScriptError> {
        let fuel = fuel.max(1);
        let methods_bytes = if api_methods.is_empty() {
            Vec::new()
        } else {
            serde_json::to_vec(api_methods)
                .map_err(|e| ScriptError::Runtime(format!("failed encoding api methods: {e}")))?
        };
        let input_bytes = match input {
            Some(v) => serde_json::to_vec(v)
                .map_err(|e| ScriptError::Runtime(format!("failed encoding input: {e}")))?,
            None => Vec::new(),
        };

        let live = self.ensure_live()?;
        if live.store.set_fuel(fuel.max(HOST_MARSHAL_FUEL)).is_err() {
            return Err(ScriptError::Runtime("failed to set fuel".into()));
        }
        let (m_ptr, m_len) = match Self::alloc_and_write(live, &methods_bytes) {
            Ok(v) => v,
            Err(e) => {
                self.live = None;
                return Err(e);
            }
        };
        let (i_ptr, i_len) = match Self::alloc_and_write(live, &input_bytes) {
            Ok(v) => v,
            Err(e) => {
                self.live = None;
                return Err(e);
            }
        };

        live.store.data_mut().host = Some(host);
        let sb_call_slot = live.sb_call_slot;
        let call_res = run_resumable_u64(
            &mut live.store,
            &sb_call_slot,
            (slot, m_ptr, m_len, i_ptr, i_len),
            fuel,
            is_cancelled,
        );
        live.store.data_mut().host = None;

        match call_res {
            Ok((packed, fuel_used)) => {
                let _ = live.store.set_fuel(HOST_MARSHAL_FUEL);
                Self::free_buf(live, i_ptr);
                Self::free_buf(live, m_ptr);
                Self::decode_guest_output(live, packed, fuel_used)
            }
            Err(e) => {
                self.live = None;
                Err(e)
            }
        }
    }

    /// Compile and invoke a JS function expression in one call.
    pub fn eval_once(
        &mut self,
        wrapped_js: &str,
        api_methods: &[&str],
        input: Option<&Value>,
        host: Box<dyn HostApi>,
        fuel: u64,
    ) -> Result<EvalOutcome, ScriptError> {
        self.eval_once_cancellable(wrapped_js, api_methods, input, host, fuel, || false)
    }

    /// Compile and invoke a JS function expression in one call, polling
    /// `is_cancelled` between bounded fuel slices.
    pub fn eval_once_cancellable(
        &mut self,
        wrapped_js: &str,
        api_methods: &[&str],
        input: Option<&Value>,
        host: Box<dyn HostApi>,
        fuel: u64,
        is_cancelled: impl FnMut() -> bool,
    ) -> Result<EvalOutcome, ScriptError> {
        let fuel = fuel.max(1);
        let methods_bytes = if api_methods.is_empty() {
            Vec::new()
        } else {
            serde_json::to_vec(api_methods)
                .map_err(|e| ScriptError::Runtime(format!("failed encoding api methods: {e}")))?
        };
        let input_bytes = match input {
            Some(v) => serde_json::to_vec(v)
                .map_err(|e| ScriptError::Runtime(format!("failed encoding input: {e}")))?,
            None => Vec::new(),
        };

        let live = self.ensure_live()?;
        if live.store.set_fuel(fuel.max(DEFAULT_COMPILE_FUEL)).is_err() {
            return Err(ScriptError::Runtime("failed to set fuel".into()));
        }
        let (c_ptr, c_len) = match Self::alloc_and_write(live, wrapped_js.as_bytes()) {
            Ok(v) => v,
            Err(e) => {
                self.live = None;
                return Err(e);
            }
        };
        let (m_ptr, m_len) = match Self::alloc_and_write(live, &methods_bytes) {
            Ok(v) => v,
            Err(e) => {
                self.live = None;
                return Err(e);
            }
        };
        let (i_ptr, i_len) = match Self::alloc_and_write(live, &input_bytes) {
            Ok(v) => v,
            Err(e) => {
                self.live = None;
                return Err(e);
            }
        };

        live.store.data_mut().host = Some(host);
        let sb_eval_once = live.sb_eval_once;
        let call_res = run_resumable_u64(
            &mut live.store,
            &sb_eval_once,
            (c_ptr, c_len, m_ptr, m_len, i_ptr, i_len),
            fuel,
            is_cancelled,
        );
        live.store.data_mut().host = None;

        match call_res {
            Ok((packed, fuel_used)) => {
                let _ = live.store.set_fuel(HOST_MARSHAL_FUEL);
                Self::free_buf(live, i_ptr);
                Self::free_buf(live, m_ptr);
                Self::free_buf(live, c_ptr);
                Self::decode_guest_output(live, packed, fuel_used)
            }
            Err(e) => {
                self.live = None;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct EchoHost;

    impl HostApi for EchoHost {
        fn call(&mut self, method: &str, args: &[Value]) -> Result<Value, HostError> {
            match method {
                "add" => {
                    let a = args.first().and_then(Value::as_f64).unwrap_or(0.0);
                    let b = args.get(1).and_then(Value::as_f64).unwrap_or(0.0);
                    Ok(json!(a + b))
                }
                "missing" => Err(HostError::Reference("unknown pin 'NOPE'".into())),
                _ => Err(HostError::Runtime(format!("unknown method {method}"))),
            }
        }
    }

    #[test]
    fn basic_eval_and_host_calls() -> TestResult {
        let mut sb = Sandbox::with_defaults()?;
        let out = sb.eval_once(
            r#"(function(api, input) { "use strict"; return api.add(1.5, input.b); })"#,
            &["add"],
            Some(&json!({"b": 2.25})),
            Box::new(EchoHost),
            DEFAULT_EVAL_FUEL,
        )?;
        assert_eq!(out.value, Some(json!(3.75)));
        assert!(out.fuel_used > 0);
        Ok(())
    }

    #[test]
    fn compiled_slot_and_reference_error() -> TestResult {
        let mut sb = Sandbox::with_defaults()?;
        let compile_fuel = sb.compile_slot(
            0,
            r#"(function(api) { "use strict"; return api.add(10, 20); })"#,
            DEFAULT_COMPILE_FUEL,
        )?;
        assert!(compile_fuel > 0);
        for _ in 0..20 {
            let out = sb.call_slot(0, &["add"], None, Box::new(EchoHost), DEFAULT_EVAL_FUEL)?;
            assert_eq!(out.value, Some(json!(30)));
        }

        let err = sb
            .eval_once(
                r#"(function(api) { "use strict"; return api.missing(); })"#,
                &["missing"],
                None,
                Box::new(EchoHost),
                DEFAULT_EVAL_FUEL,
            )
            .err()
            .ok_or("expected reference error")?;
        assert!(matches!(err, ScriptError::Reference(ref m) if m.contains("NOPE")));
        Ok(())
    }

    #[test]
    fn sandbox_blocks_eval_function_date_random_and_mutation() -> TestResult {
        let mut sb = Sandbox::with_defaults()?;
        for code in [
            r#"(function() { "use strict"; return eval("1+1"); })"#,
            r#"(function() { "use strict"; return Function("return 1")(); })"#,
            r#"(function() { "use strict"; return (function(){}).constructor("return 1")(); })"#,
            r#"(function() { "use strict"; return Date.now(); })"#,
            r#"(function() { "use strict"; return Math.random(); })"#,
            r#"(function() { "use strict"; globalThis.leak = 42; return 1; })"#,
            r#"(function() { "use strict"; Object.prototype.leak = 42; return 1; })"#,
        ] {
            let err = sb
                .eval_once(code, &[], None, Box::new(NoopHost), DEFAULT_EVAL_FUEL)
                .err()
                .ok_or_else(|| format!("expected runtime error for {code}"))?;
            assert!(
                matches!(err, ScriptError::Runtime(_)),
                "expected Runtime error for {code}, got {err:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn sandbox_enforces_syntax_fuel_memory_and_stack_limits() -> TestResult {
        let mut sb = Sandbox::new(Limits::workflow())?;
        assert_eq!(Limits::workflow().wasm_memory_bytes, 32 * 1024 * 1024);
        assert_eq!(Limits::workflow().js_memory_bytes, 16 * 1024 * 1024);
        assert_eq!(Limits::workflow().js_stack_bytes, 128 * 1024);

        let syn_err = sb
            .check_syntax(
                r#"(function() { "use strict"; const x = ; })"#,
                DEFAULT_COMPILE_FUEL,
            )
            .err()
            .ok_or("expected syntax error")?;
        assert!(
            matches!(syn_err, ScriptError::Compile(_)),
            "got {syn_err:?}"
        );

        let err = sb
            .eval_once(
                r#"(function() { "use strict"; while (true) {} })"#,
                &[],
                None,
                Box::new(NoopHost),
                100_000,
            )
            .err()
            .ok_or("expected fuel error")?;
        assert!(matches!(err, ScriptError::Budget(_)), "got {err:?}");

        // Sandbox automatically recovers cleanly after a fuel trap.
        let ok = sb.eval_once(
            r#"(function() { "use strict"; return 7 * 6; })"#,
            &[],
            None,
            Box::new(NoopHost),
            DEFAULT_EVAL_FUEL,
        )?;
        assert_eq!(ok.value, Some(json!(42)));

        let rec = sb
            .eval_once(
                r#"(function() { "use strict"; function f(n) { return f(n + 1) + 1; } return f(0); })"#,
                &[],
                None,
                Box::new(NoopHost),
                DEFAULT_EVAL_FUEL,
            )
            .err()
            .ok_or("expected stack overflow")?;
        assert!(matches!(rec, ScriptError::Budget(_)), "got {rec:?}");

        let mem = sb
            .eval_once(
                r#"(function() { "use strict"; let s = "a"; for (let i = 0; i < 30; i++) s = s + s; return s.length; })"#,
                &[],
                None,
                Box::new(NoopHost),
                50_000_000,
            )
            .err()
            .ok_or("expected memory error")?;
        assert!(matches!(mem, ScriptError::Budget(_)), "got {mem:?}");

        Ok(())
    }

    #[test]
    fn sandbox_blocks_generator_async_constructors_and_freezes_extra_prototypes() -> TestResult {
        let mut sb = Sandbox::with_defaults()?;
        for code in [
            r#"(function() { "use strict"; return (function*(){}).constructor("return 42")().next().value; })"#,
            r#"(function() { "use strict"; return (async function(){}).constructor("return 42")(); })"#,
            r#"(function() { "use strict"; return (async function*(){}).constructor("return 42")(); })"#,
            r#"(function() { "use strict"; return Object.getPrototypeOf((function*(){})()).constructor.constructor("return 42")(); })"#,
            r#"(function() { "use strict"; TypeError.prototype.leak = 1; return 1; })"#,
            r#"(function() { "use strict"; RangeError.prototype.leak = 1; return 1; })"#,
            r#"(function() { "use strict"; Symbol.prototype.leak = 1; return 1; })"#,
            r#"(function() { "use strict"; Object.getPrototypeOf([][Symbol.iterator]()).leak = 1; return 1; })"#,
        ] {
            let err = sb
                .eval_once(code, &[], None, Box::new(NoopHost), DEFAULT_EVAL_FUEL)
                .err()
                .ok_or_else(|| format!("expected runtime error for {code}"))?;
            assert!(
                matches!(err, ScriptError::Runtime(_)),
                "expected Runtime error for {code}, got {err:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn spoofed_sparksmith_kind_is_not_trusted_while_real_host_error_preserves_kind() -> TestResult {
        let mut sb = Sandbox::with_defaults()?;
        for spoof in [
            r#"(function() { "use strict"; throw { __sparksmith_kind: "reference", message: "spoofed ref" }; })"#,
            r#"(function() { "use strict"; throw { __sparksmith_kind: "compile", message: "spoofed compile" }; })"#,
            r#"(function() { "use strict"; throw { __sparksmith_kind: "budget", message: "spoofed budget" }; })"#,
            r#"(function(api) { "use strict"; try { api.missing(); } catch (e) { throw { __sparksmith_kind: "reference", message: "replaced" }; } })"#,
        ] {
            let err = sb
                .eval_once(
                    spoof,
                    &["missing"],
                    None,
                    Box::new(EchoHost),
                    DEFAULT_EVAL_FUEL,
                )
                .err()
                .ok_or_else(|| format!("expected error for {spoof}"))?;
            assert!(
                matches!(err, ScriptError::Runtime(_)),
                "spoofed exception must be Runtime, got {err:?} for {spoof}"
            );
        }

        // Catching and rethrowing the genuine host Error preserves its Reference kind.
        let rethrown = sb
            .eval_once(
                r#"(function(api) { "use strict"; try { api.missing(); } catch (e) { throw e; } })"#,
                &["missing"],
                None,
                Box::new(EchoHost),
                DEFAULT_EVAL_FUEL,
            )
            .err()
            .ok_or("expected reference error on rethrow")?;
        assert!(
            matches!(rethrown, ScriptError::Reference(ref m) if m.contains("NOPE")),
            "got {rethrown:?}"
        );
        Ok(())
    }

    #[test]
    fn read_guest_string_rejects_oversized_and_out_of_bounds_lengths() -> TestResult {
        let sb = Sandbox::with_defaults()?;
        let live = sb.live.as_ref().ok_or("expected live instance")?;
        assert!(read_guest_string(&live.memory, &live.store, 0, u32::MAX).is_err());
        let over_cap = u32::try_from(MAX_GUEST_STRING_BYTES + 1)?;
        assert!(read_guest_string(&live.memory, &live.store, 0, over_cap).is_err());
        assert!(read_guest_string(&live.memory, &live.store, u32::MAX - 4, 16).is_err());
        Ok(())
    }

    #[test]
    fn compile_body_slot_rejects_wrapper_breakout_and_executes_valid_body() -> TestResult {
        let mut sb = Sandbox::with_defaults()?;
        for breakout in [
            "}); (function() { return 1337; ",
            "} (function(){ return 1; })(); function x() {",
            "} + function() {",
            "}, m() {",
            "}); return 42; (",
        ] {
            let err = sb
                .compile_body_slot(0, breakout, DEFAULT_COMPILE_FUEL)
                .err()
                .ok_or_else(|| format!("expected compile error for breakout: {breakout}"))?;
            assert!(
                matches!(err, ScriptError::Compile(_)),
                "expected Compile error for {breakout}, got {err:?}"
            );
        }

        let compile_fuel = sb.compile_body_slot(
            0,
            "return api.add(input.a, 2);",
            DEFAULT_COMPILE_FUEL,
        )?;
        assert!(compile_fuel > 0);
        let out = sb.call_slot(
            0,
            &["add"],
            Some(&json!({"a": 40})),
            Box::new(EchoHost),
            DEFAULT_EVAL_FUEL,
        )?;
        assert_eq!(out.value, Some(json!(42)));
        Ok(())
    }

    #[test]
    fn low_fuel_host_response_reports_budget_instead_of_internal_error() -> TestResult {
        let mut sb = Sandbox::with_defaults()?;
        sb.compile_body_slot(
            0,
            "let acc = 0; for (let i = 0; i < 200; i++) { acc = api.add(acc, 1); } return acc;",
            DEFAULT_COMPILE_FUEL,
        )?;
        for fuel in [5_000u64, 15_000, 30_000, 60_000, 120_000] {
            if let Err(err) = sb.call_slot(0, &["add"], None, Box::new(EchoHost), fuel) {
                assert!(
                    matches!(err, ScriptError::Budget(_)),
                    "fuel={fuel} must report Budget, never InternalError/Runtime, got {err:?}"
                );
                let _ = sb.compile_body_slot(
                    0,
                    "let acc = 0; for (let i = 0; i < 200; i++) { acc = api.add(acc, 1); } return acc;",
                    DEFAULT_COMPILE_FUEL,
                )?;
            }
        }
        Ok(())
    }

    #[test]
    fn cancellable_tight_loop_aborts_promptly() -> TestResult {
        let mut sb = Sandbox::with_defaults()?;
        sb.compile_body_slot(0, "while (true) {}", DEFAULT_COMPILE_FUEL)?;
        let mut polls: u32 = 0;
        let err = sb
            .call_slot_cancellable(
                0,
                &[],
                None,
                Box::new(NoopHost),
                1_000_000_000,
                || {
                    polls = polls.saturating_add(1);
                    polls >= 4
                },
            )
            .err()
            .ok_or("expected cancellation error")?;
        assert!(
            matches!(err, ScriptError::Budget(ref m) if m.contains("cancelled")),
            "expected cancelled Budget error, got {err:?}"
        );
        assert_eq!(
            polls, 4,
            "should abort on the exact fuel slice when cancellation triggers"
        );
        Ok(())
    }
}
