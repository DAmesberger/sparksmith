/*
 * Sparksmith Pure QuickJS-in-Wasm Sandbox Guest
 *
 * Wraps QuickJS-ng (MIT) in a minimal, deterministic, read-only Wasm reactor
 * module for execution under wasmi with fuel metering and memory limits.
 *
 * Security invariants:
 * - Zero quickjs-libc / filesystem / network / env / threads.
 * - No Date intrinsic, no Math.random, no Promise/microtasks, no Proxy.
 * - eval and Function constructor are disabled and Function.prototype is frozen.
 * - globalThis and core built-in prototypes are frozen so reused contexts
 *   cannot leak state between evaluations.
 * - The sole host bridge is `sparksmith.host_call(op, args_json)` which
 *   dispatches only the per-evaluation read-only helper callback supplied by
 *   the host caller.
 */

#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "quickjs.h"

#define MAX_SLOTS 1024u

/* Single pure host callback import:
 *   op: UTF-8 method name
 *   arg: UTF-8 JSON array of arguments
 * Returns packed ((uint64_t)resp_ptr << 32) | resp_len pointing to a buffer
 * allocated via sb_alloc holding UTF-8 JSON:
 *   {"ok": <json>} or {"err": {"kind": "reference"|"runtime"|"budget", "message": "..."}}
 */
__attribute__((import_module("sparksmith"), import_name("host_call")))
extern uint64_t sparksmith_host_call(uint32_t op_ptr, uint32_t op_len,
                                     uint32_t arg_ptr, uint32_t arg_len);

static JSRuntime *g_rt = NULL;
static JSContext *g_ctx = NULL;
static JSValue g_slots[MAX_SLOTS];
static uint8_t g_slot_used[MAX_SLOTS];
static char *g_last_out = NULL;
static char *g_cached_api_key = NULL;
static size_t g_cached_api_key_len = 0;
static JSValue g_cached_api;
static uint8_t g_has_cached_api = 0;
static JSValue g_last_host_err_obj;
static uint8_t g_has_last_host_err = 0;
static char g_last_host_err_kind[16] = {0};

static void clear_last_host_err(JSContext *ctx) {
    if (g_has_last_host_err) {
        JS_FreeValue(ctx, g_last_host_err_obj);
        g_has_last_host_err = 0;
    }
    g_last_host_err_kind[0] = '\0';
}

static void set_last_host_err(JSContext *ctx, JSValueConst err_obj, const char *kind) {
    clear_last_host_err(ctx);
    if (!JS_IsObject(err_obj) || !kind) {
        return;
    }
    if (strcmp(kind, "reference") != 0 &&
        strcmp(kind, "budget") != 0 &&
        strcmp(kind, "runtime") != 0) {
        return;
    }
    size_t klen = strlen(kind);
    if (klen >= sizeof(g_last_host_err_kind)) {
        return;
    }
    memcpy(g_last_host_err_kind, kind, klen + 1);
    g_last_host_err_obj = JS_DupValue(ctx, err_obj);
    g_has_last_host_err = 1;
}

static uint64_t pack_ptr_len(const void *ptr, size_t len) {
    return (((uint64_t)(uintptr_t)ptr) << 32) | ((uint64_t)(uint32_t)len);
}

static uint64_t set_output(const char *data, size_t len) {
    if (g_last_out) {
        free(g_last_out);
        g_last_out = NULL;
    }
    if (len == 0) {
        return 0;
    }
    char *buf = (char *)malloc(len);
    if (!buf) {
        return 0;
    }
    memcpy(buf, data, len);
    g_last_out = buf;
    return pack_ptr_len(buf, len);
}

static uint64_t set_output_cstr(const char *s) {
    return set_output(s, strlen(s));
}

static uint64_t set_output_js_json(JSContext *ctx, JSValue obj) {
    JSValue json = JS_JSONStringify(ctx, obj, JS_UNDEFINED, JS_UNDEFINED);
    JS_FreeValue(ctx, obj);
    if (JS_IsException(json)) {
        JSValue ex = JS_GetException(ctx);
        JS_FreeValue(ctx, ex);
        return set_output_cstr("{\"err\":{\"kind\":\"runtime\",\"message\":\"failed to serialize result\"}}");
    }
    size_t len = 0;
    const char *str = JS_ToCStringLen(ctx, &len, json);
    if (!str) {
        JS_FreeValue(ctx, json);
        return set_output_cstr("{\"err\":{\"kind\":\"budget\",\"message\":\"out of memory serializing result\"}}");
    }
    uint64_t res = set_output(str, len);
    JS_FreeCString(ctx, str);
    JS_FreeValue(ctx, json);
    return res;
}

static uint64_t make_error_json(JSContext *ctx, const char *kind, const char *msg) {
    JSValue root = JS_NewObject(ctx);
    JSValue err = JS_NewObject(ctx);
    if (JS_IsException(root) || JS_IsException(err)) {
        JS_FreeValue(ctx, root);
        JS_FreeValue(ctx, err);
        return set_output_cstr("{\"err\":{\"kind\":\"budget\",\"message\":\"out of memory\"}}");
    }
    JS_DefinePropertyValueStr(ctx, err, "kind", JS_NewString(ctx, kind ? kind : "runtime"), JS_PROP_C_W_E);
    JS_DefinePropertyValueStr(ctx, err, "message", JS_NewString(ctx, msg ? msg : "script error"), JS_PROP_C_W_E);
    JS_DefinePropertyValueStr(ctx, root, "err", err, JS_PROP_C_W_E);
    return set_output_js_json(ctx, root);
}

static uint64_t format_exception(JSContext *ctx, const char *default_kind) {
    JSValue exc = JS_GetException(ctx);
    /* QuickJS signals out-of-memory with JS_NULL when it cannot allocate an Error. */
    if (JS_IsNull(exc)) {
        clear_last_host_err(ctx);
        JS_RunGC(g_rt);
        return set_output_cstr("{\"err\":{\"kind\":\"budget\",\"message\":\"The script exceeded the memory limit.\"}}");
    }
    const char *kind = default_kind ? default_kind : "runtime";

    /* Only trust the unforgeable C-side host error brand when the exact
     * JSObject thrown by js_host_method_trampoline reaches here uncaught. */
    int is_host_err = 0;
    if (g_has_last_host_err &&
        JS_IsObject(exc) &&
        JS_IsObject(g_last_host_err_obj) &&
        JS_VALUE_GET_PTR(exc) == JS_VALUE_GET_PTR(g_last_host_err_obj) &&
        g_last_host_err_kind[0] != '\0') {
        kind = g_last_host_err_kind;
        is_host_err = 1;
    }

    const char *msg_cstr = NULL;
    JSValue msg_val = JS_UNDEFINED;
    if (JS_IsObject(exc)) {
        msg_val = JS_GetPropertyStr(ctx, exc, "message");
        if (JS_IsString(msg_val)) {
            msg_cstr = JS_ToCString(ctx, msg_val);
        }
    }
    if (!msg_cstr) {
        msg_cstr = JS_ToCString(ctx, exc);
    }

    /* Detect QuickJS stack overflow, string/array size cap, or OOM as budget errors. */
    if (!is_host_err && msg_cstr) {
        if (strstr(msg_cstr, "stack overflow") != NULL ||
            strstr(msg_cstr, "Maximum call stack") != NULL ||
            strstr(msg_cstr, "out of memory") != NULL ||
            strstr(msg_cstr, "string too long") != NULL ||
            strstr(msg_cstr, "invalid string length") != NULL ||
            strstr(msg_cstr, "too large") != NULL) {
            kind = "budget";
        }
    }

    /* Prefix name (e.g. SyntaxError: ...) for compile/runtime errors unless host tagged. */
    char stack_buf[768];
    const char *final_msg = msg_cstr ? msg_cstr : "script error";
    if (!is_host_err && JS_IsObject(exc)) {
        JSValue name_val = JS_GetPropertyStr(ctx, exc, "name");
        if (JS_IsString(name_val)) {
            const char *name_cstr = JS_ToCString(ctx, name_val);
            if (name_cstr && name_cstr[0] != '\0' && msg_cstr && msg_cstr[0] != '\0') {
                size_t nlen = strlen(name_cstr);
                size_t mlen = strlen(msg_cstr);
                if (nlen + 2 + mlen < sizeof(stack_buf)) {
                    memcpy(stack_buf, name_cstr, nlen);
                    stack_buf[nlen] = ':';
                    stack_buf[nlen + 1] = ' ';
                    memcpy(stack_buf + nlen + 2, msg_cstr, mlen + 1);
                    final_msg = stack_buf;
                }
            }
            if (name_cstr) {
                JS_FreeCString(ctx, name_cstr);
            }
        }
        JS_FreeValue(ctx, name_val);
    }

    uint64_t out = make_error_json(ctx, kind, final_msg);

    if (msg_cstr) {
        JS_FreeCString(ctx, msg_cstr);
    }
    JS_FreeValue(ctx, msg_val);
    JS_FreeValue(ctx, exc);
    clear_last_host_err(ctx);
    return out;
}

static JSValue js_disabled_eval(JSContext *ctx, JSValueConst this_val,
                                int argc, JSValueConst *argv) {
    (void)this_val;
    (void)argc;
    (void)argv;
    return JS_ThrowTypeError(ctx, "dynamic code evaluation is disabled in this sandbox");
}

static JSValue js_host_method_trampoline(JSContext *ctx, JSValueConst this_val,
                                         int argc, JSValueConst *argv,
                                         int magic, JSValue *func_data) {
    (void)this_val;
    (void)magic;

    size_t op_len = 0;
    const char *op_str = JS_ToCStringLen(ctx, &op_len, func_data[0]);
    if (!op_str) {
        return JS_EXCEPTION;
    }

    JSValue args = JS_NewArray(ctx);
    if (JS_IsException(args)) {
        JS_FreeCString(ctx, op_str);
        return JS_EXCEPTION;
    }
    for (int i = 0; i < argc; i++) {
        if (JS_DefinePropertyValueUint32(ctx, args, (uint32_t)i, JS_DupValue(ctx, argv[i]),
                                         JS_PROP_C_W_E) < 0) {
            JS_FreeValue(ctx, args);
            JS_FreeCString(ctx, op_str);
            return JS_EXCEPTION;
        }
    }

    JSValue args_json = JS_JSONStringify(ctx, args, JS_UNDEFINED, JS_UNDEFINED);
    JS_FreeValue(ctx, args);
    if (JS_IsException(args_json)) {
        JS_FreeCString(ctx, op_str);
        return JS_EXCEPTION;
    }

    size_t arg_len = 0;
    const char *arg_str = JS_ToCStringLen(ctx, &arg_len, args_json);
    if (!arg_str) {
        JS_FreeValue(ctx, args_json);
        JS_FreeCString(ctx, op_str);
        return JS_EXCEPTION;
    }

    clear_last_host_err(ctx);

    uint64_t packed = sparksmith_host_call(
        (uint32_t)(uintptr_t)op_str, (uint32_t)op_len,
        (uint32_t)(uintptr_t)arg_str, (uint32_t)arg_len);

    JS_FreeCString(ctx, arg_str);
    JS_FreeValue(ctx, args_json);
    JS_FreeCString(ctx, op_str);

    uint32_t resp_ptr = (uint32_t)(packed >> 32);
    uint32_t resp_len = (uint32_t)(packed & 0xffffffffu);
    if (resp_ptr == 0 || resp_len == 0) {
        JSValue js_err = JS_NewError(ctx);
        if (!JS_IsException(js_err)) {
            JS_DefinePropertyValueStr(
                ctx, js_err, "message",
                JS_NewString(ctx, "out of memory allocating host response"),
                JS_PROP_C_W_E);
            set_last_host_err(ctx, js_err, "budget");
        }
        return JS_Throw(ctx, js_err);
    }

    char *resp_buf = (char *)(uintptr_t)resp_ptr;
    JSValue resp = JS_ParseJSON(ctx, resp_buf, (size_t)resp_len, "<host>");
    free(resp_buf);
    if (JS_IsException(resp)) {
        return JS_EXCEPTION;
    }

    JSValue err_obj = JS_GetPropertyStr(ctx, resp, "err");
    if (!JS_IsUndefined(err_obj) && !JS_IsNull(err_obj)) {
        JSValue kind_val = JS_GetPropertyStr(ctx, err_obj, "kind");
        JSValue msg_val = JS_GetPropertyStr(ctx, err_obj, "message");
        const char *msg_cstr = JS_ToCString(ctx, msg_val);
        const char *kind_cstr = JS_IsString(kind_val) ? JS_ToCString(ctx, kind_val) : NULL;
        JSValue js_err = JS_NewError(ctx);
        if (!JS_IsException(js_err)) {
            JS_DefinePropertyValueStr(
                ctx, js_err, "message",
                JS_NewString(ctx, msg_cstr ? msg_cstr : "host error"),
                JS_PROP_C_W_E);
            if (kind_cstr) {
                set_last_host_err(ctx, js_err, kind_cstr);
            }
        }
        if (kind_cstr) {
            JS_FreeCString(ctx, kind_cstr);
        }
        if (msg_cstr) {
            JS_FreeCString(ctx, msg_cstr);
        }
        JS_FreeValue(ctx, msg_val);
        JS_FreeValue(ctx, kind_val);
        JS_FreeValue(ctx, err_obj);
        JS_FreeValue(ctx, resp);
        return JS_Throw(ctx, js_err);
    }
    JS_FreeValue(ctx, err_obj);

    JSValue ok_val = JS_GetPropertyStr(ctx, resp, "ok");
    JS_FreeValue(ctx, resp);
    return ok_val;
}

static JSValue build_api_object(JSContext *ctx, const char *methods_json, size_t methods_len) {
    if (g_has_cached_api && g_cached_api_key && g_cached_api_key_len == methods_len &&
        memcmp(g_cached_api_key, methods_json, methods_len) == 0) {
        return JS_DupValue(ctx, g_cached_api);
    }
    JSValue arr = JS_ParseJSON(ctx, methods_json, methods_len, "<methods>");
    if (JS_IsException(arr)) {
        return JS_EXCEPTION;
    }
    JSValue api = JS_NewObject(ctx);
    if (JS_IsException(api)) {
        JS_FreeValue(ctx, arr);
        return JS_EXCEPTION;
    }
    JSValue len_val = JS_GetPropertyStr(ctx, arr, "length");
    uint32_t len = 0;
    JS_ToUint32(ctx, &len, len_val);
    JS_FreeValue(ctx, len_val);

    for (uint32_t i = 0; i < len; i++) {
        JSValue name_val = JS_GetPropertyUint32(ctx, arr, i);
        if (!JS_IsString(name_val)) {
            JS_FreeValue(ctx, name_val);
            continue;
        }
        const char *name_cstr = JS_ToCString(ctx, name_val);
        if (name_cstr) {
            JSValue fn = JS_NewCFunctionData(ctx, js_host_method_trampoline, 0, 0, 1, &name_val);
            JS_DefinePropertyValueStr(ctx, api, name_cstr, fn, JS_PROP_ENUMERABLE);
            JS_FreeCString(ctx, name_cstr);
        }
        JS_FreeValue(ctx, name_val);
    }
    JS_FreeValue(ctx, arr);

    if (JS_FreezeObject(ctx, api) < 0) {
        JS_FreeValue(ctx, api);
        return JS_EXCEPTION;
    }
    if (g_has_cached_api) {
        JS_FreeValue(ctx, g_cached_api);
        g_has_cached_api = 0;
    }
    if (g_cached_api_key) {
        free(g_cached_api_key);
        g_cached_api_key = NULL;
        g_cached_api_key_len = 0;
    }
    char *copy = (char *)malloc(methods_len);
    if (copy) {
        memcpy(copy, methods_json, methods_len);
        g_cached_api_key = copy;
        g_cached_api_key_len = methods_len;
        g_cached_api = JS_DupValue(ctx, api);
        g_has_cached_api = 1;
    }
    return api;
}

static int neuter_function_proto(JSContext *ctx, const char *probe_expr,
                                 const char *blocked_name, int required) {
    JSValue probe = JS_Eval(ctx, probe_expr, strlen(probe_expr), "<harden>",
                            JS_EVAL_TYPE_GLOBAL);
    if (JS_IsException(probe)) {
        JSValue ex = JS_GetException(ctx);
        JS_FreeValue(ctx, ex);
        return required ? -1 : 0;
    }
    JSValue proto = JS_GetPrototype(ctx, probe);
    if (JS_IsObject(proto)) {
        JSAtom ctor_atom = JS_NewAtom(ctx, "constructor");
        JS_DeleteProperty(ctx, proto, ctor_atom, 0);
        JSValue blocked = JS_NewCFunction(ctx, js_disabled_eval, blocked_name, 0);
        int def_rc = JS_DefinePropertyValue(ctx, proto, ctor_atom, blocked, 0);
        JS_FreeAtom(ctx, ctor_atom);
        if (def_rc < 0) {
            JS_FreeValue(ctx, proto);
            JS_FreeValue(ctx, probe);
            return -1;
        }
        if (JS_FreezeObject(ctx, proto) < 0) {
            JS_FreeValue(ctx, proto);
            JS_FreeValue(ctx, probe);
            return -1;
        }
    }
    JS_FreeValue(ctx, proto);
    JS_FreeValue(ctx, probe);
    return 0;
}

static int harden_context(JSContext *ctx) {
    JSValue global = JS_GetGlobalObject(ctx);

    /* Remove eval and Function from globalThis */
    JSAtom eval_atom = JS_NewAtom(ctx, "eval");
    JS_DeleteProperty(ctx, global, eval_atom, 0);
    JS_FreeAtom(ctx, eval_atom);

    JSAtom fn_atom = JS_NewAtom(ctx, "Function");
    JS_DeleteProperty(ctx, global, fn_atom, 0);
    JS_FreeAtom(ctx, fn_atom);

    /* Remove Math.random for strict determinism */
    JSValue math_obj = JS_GetPropertyStr(ctx, global, "Math");
    if (JS_IsObject(math_obj)) {
        JSAtom rand_atom = JS_NewAtom(ctx, "random");
        JS_DeleteProperty(ctx, math_obj, rand_atom, 0);
        JS_FreeAtom(ctx, rand_atom);
        JS_FreezeObject(ctx, math_obj);
    }
    JS_FreeValue(ctx, math_obj);

    /* Disable dynamic codegen via Function, GeneratorFunction, AsyncFunction,
     * and AsyncGeneratorFunction prototype constructors and freeze each proto. */
    if (neuter_function_proto(ctx, "(function(){})", "Function", 1) != 0 ||
        neuter_function_proto(ctx, "(function*(){})", "GeneratorFunction", 1) != 0 ||
        neuter_function_proto(ctx, "(async function(){})", "AsyncFunction", 0) != 0 ||
        neuter_function_proto(ctx, "(async function*(){})", "AsyncGeneratorFunction", 0) != 0) {
        JS_FreeValue(ctx, global);
        return -1;
    }

    /* Freeze core built-ins, error/symbol/iterator prototypes, and globalThis
     * so reused contexts stay 100% isolated. */
    static const char *const freeze_expr =
        "(function(){"
        "var freezeProtoChain=function(o){"
        "  var p=o;"
        "  while(p&&p!==Object.prototype){"
        "    Object.freeze(p);"
        "    p=Object.getPrototypeOf(p);"
        "  }"
        "};"
        "try{freezeProtoChain(Object.getPrototypeOf([][Symbol.iterator]()));}catch(e){}"
        "try{freezeProtoChain(Object.getPrototypeOf(''[Symbol.iterator]()));}catch(e){}"
        "try{freezeProtoChain(Object.getPrototypeOf((new Map())[Symbol.iterator]()));}catch(e){}"
        "try{freezeProtoChain(Object.getPrototypeOf((new Set())[Symbol.iterator]()));}catch(e){}"
        "try{freezeProtoChain(Object.getPrototypeOf((function*(){})()));}catch(e){}"
        "try{freezeProtoChain(Object.getPrototypeOf((async function*(){})()));}catch(e){}"
        "var targets=["
        "  Object.prototype,Array.prototype,String.prototype,Number.prototype,"
        "  Boolean.prototype,RegExp.prototype,Map.prototype,Set.prototype,"
        "  Error.prototype,TypeError.prototype,RangeError.prototype,"
        "  SyntaxError.prototype,ReferenceError.prototype,URIError.prototype,"
        "  EvalError.prototype,Symbol.prototype,"
        "  typeof AggregateError!=='undefined'?AggregateError.prototype:null,"
        "  typeof InternalError!=='undefined'?InternalError.prototype:null,"
        "  typeof Iterator!=='undefined'?Iterator.prototype:null,"
        "  JSON,Array,String,Number,Boolean,RegExp,Map,Set,"
        "  Error,TypeError,RangeError,SyntaxError,ReferenceError,URIError,"
        "  EvalError,Symbol,"
        "  typeof AggregateError!=='undefined'?AggregateError:null,"
        "  typeof InternalError!=='undefined'?InternalError:null,"
        "  typeof Iterator!=='undefined'?Iterator:null,"
        "  Object,globalThis"
        "];"
        "for(var i=0;i<targets.length;i++){"
        "  var t=targets[i];"
        "  if(t&&(typeof t==='object'||typeof t==='function'))Object.freeze(t);"
        "}"
        "})();";
    JSValue fr = JS_Eval(ctx, freeze_expr, strlen(freeze_expr), "<harden>", JS_EVAL_TYPE_GLOBAL);
    if (JS_IsException(fr)) {
        JSValue ex = JS_GetException(ctx);
        JS_FreeValue(ctx, ex);
        JS_FreeValue(ctx, global);
        return -1;
    }
    JS_FreeValue(ctx, fr);
    JS_FreeValue(ctx, global);
    return 0;
}

__attribute__((export_name("sb_alloc")))
uint32_t sb_alloc(uint32_t len) {
    if (len == 0) {
        return 0;
    }
    void *p = malloc((size_t)len);
    return (uint32_t)(uintptr_t)p;
}

__attribute__((export_name("sb_free")))
void sb_free(uint32_t ptr) {
    if (ptr != 0) {
        free((void *)(uintptr_t)ptr);
    }
}

__attribute__((export_name("sb_init")))
int32_t sb_init(uint32_t memory_limit, uint32_t max_stack_size) {
    if (g_rt != NULL) {
        return 0;
    }
    g_rt = JS_NewRuntime();
    if (!g_rt) {
        return -1;
    }
    if (memory_limit > 0) {
        JS_SetMemoryLimit(g_rt, (size_t)memory_limit);
    }
    if (max_stack_size > 0) {
        JS_SetMaxStackSize(g_rt, (size_t)max_stack_size);
    }
    JS_UpdateStackTop(g_rt);

    g_ctx = JS_NewContextRaw(g_rt);
    if (!g_ctx) {
        JS_FreeRuntime(g_rt);
        g_rt = NULL;
        return -2;
    }
    JS_AddIntrinsicBaseObjects(g_ctx);
    JS_AddIntrinsicEval(g_ctx);
    JS_AddIntrinsicRegExp(g_ctx);
    JS_AddIntrinsicJSON(g_ctx);
    JS_AddIntrinsicMapSet(g_ctx);

    memset(g_slot_used, 0, sizeof(g_slot_used));
    if (harden_context(g_ctx) != 0) {
        JS_FreeContext(g_ctx);
        JS_FreeRuntime(g_rt);
        g_ctx = NULL;
        g_rt = NULL;
        return -3;
    }
    return 0;
}

__attribute__((export_name("sb_clear_slots")))
void sb_clear_slots(void) {
    if (!g_ctx) {
        return;
    }
    for (uint32_t i = 0; i < MAX_SLOTS; i++) {
        if (g_slot_used[i]) {
            JS_FreeValue(g_ctx, g_slots[i]);
            g_slot_used[i] = 0;
        }
    }
    JS_RunGC(g_rt);
}

__attribute__((export_name("sb_check_syntax")))
uint64_t sb_check_syntax(uint32_t code_ptr, uint32_t code_len) {
    if (!g_ctx) {
        return set_output_cstr("{\"err\":{\"kind\":\"runtime\",\"message\":\"sandbox not initialized\"}}");
    }
    JS_UpdateStackTop(g_rt);
    const char *code = (const char *)(uintptr_t)code_ptr;
    /* Compile only: do not execute */
    JSValue val = JS_Eval(g_ctx, code, (size_t)code_len, "<script>",
                          JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_STRICT | JS_EVAL_FLAG_COMPILE_ONLY);
    if (JS_IsException(val)) {
        return format_exception(g_ctx, "compile");
    }
    JS_FreeValue(g_ctx, val);
    return set_output_cstr("{\"ok\":true}");
}

__attribute__((export_name("sb_compile_slot")))
uint64_t sb_compile_slot(uint32_t slot, uint32_t code_ptr, uint32_t code_len) {
    if (!g_ctx) {
        return set_output_cstr("{\"err\":{\"kind\":\"runtime\",\"message\":\"sandbox not initialized\"}}");
    }
    if (slot >= MAX_SLOTS) {
        return make_error_json(g_ctx, "budget", "slot index out of bounds");
    }
    JS_UpdateStackTop(g_rt);
    if (g_slot_used[slot]) {
        JS_FreeValue(g_ctx, g_slots[slot]);
        g_slot_used[slot] = 0;
    }
    const char *code = (const char *)(uintptr_t)code_ptr;
    JSValue fn = JS_Eval(g_ctx, code, (size_t)code_len, "<script>",
                         JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_STRICT);
    if (JS_IsException(fn)) {
        return format_exception(g_ctx, "compile");
    }
    if (!JS_IsFunction(g_ctx, fn)) {
        JS_FreeValue(g_ctx, fn);
        return make_error_json(g_ctx, "compile", "compiled wrapper is not a function");
    }
    g_slots[slot] = fn;
    g_slot_used[slot] = 1;
    return set_output_cstr("{\"ok\":true}");
}

static char *concat_frame(const char *prefix, size_t prefix_len,
                          const char *body, size_t body_len,
                          const char *suffix, size_t suffix_len,
                          size_t *out_len) {
    if (body_len > SIZE_MAX - prefix_len - suffix_len - 1) {
        return NULL;
    }
    size_t total = prefix_len + body_len + suffix_len;
    char *buf = (char *)malloc(total + 1);
    if (!buf) {
        return NULL;
    }
    memcpy(buf, prefix, prefix_len);
    if (body_len > 0) {
        memcpy(buf + prefix_len, body, body_len);
    }
    memcpy(buf + prefix_len + body_len, suffix, suffix_len);
    buf[total] = '\0';
    *out_len = total;
    return buf;
}

__attribute__((export_name("sb_compile_body_slot")))
uint64_t sb_compile_body_slot(uint32_t slot, uint32_t body_ptr, uint32_t body_len) {
    if (!g_ctx) {
        return set_output_cstr("{\"err\":{\"kind\":\"runtime\",\"message\":\"sandbox not initialized\"}}");
    }
    if (slot >= MAX_SLOTS) {
        return make_error_json(g_ctx, "budget", "slot index out of bounds");
    }
    JS_UpdateStackTop(g_rt);
    clear_last_host_err(g_ctx);
    if (g_slot_used[slot]) {
        JS_FreeValue(g_ctx, g_slots[slot]);
        g_slot_used[slot] = 0;
    }

    const char *body = (const char *)(uintptr_t)body_ptr;
    size_t blen = (size_t)body_len;

    /* Dual-grammar breakout proof (zero code execution during syntax check):
     * 1. Frame A (top-level function declaration, COMPILE_ONLY): after an
     *    unmatched `}` closing the body, neither `,` nor `}` is valid at the
     *    start of a Statement (and `super` is disallowed). Never executed so
     *    frozen `globalThis` is untouched.
     * 2. Frame C (object literal method, COMPILE_ONLY -> EvalFunction): after
     *    an unmatched `}` closing the method body, ECMAScript grammar ONLY
     *    permits `,` or `}`.
     * The intersection of legal breakout tokens is empty, so ANY unbalanced
     * delimiter (`}); ...`, `} + function() {`, `}, n() {`, etc.) fails with
     * SyntaxError before a single instruction of user code can execute. */
    static const char frame_a_prefix[] = "function __sparksmith_fn(api,input){\n\"use strict\";\n";
    static const char frame_a_suffix[] = "\n}";
    size_t frame_a_len = 0;
    char *frame_a = concat_frame(
        frame_a_prefix, sizeof(frame_a_prefix) - 1,
        body, blen,
        frame_a_suffix, sizeof(frame_a_suffix) - 1,
        &frame_a_len);
    if (!frame_a) {
        return set_output_cstr("{\"err\":{\"kind\":\"budget\",\"message\":\"out of memory\"}}");
    }
    JSValue check_a = JS_Eval(
        g_ctx, frame_a, frame_a_len, "<script>",
        JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_STRICT | JS_EVAL_FLAG_COMPILE_ONLY);
    free(frame_a);
    if (JS_IsException(check_a)) {
        return format_exception(g_ctx, "compile");
    }
    JS_FreeValue(g_ctx, check_a);

    static const char frame_c_prefix[] = "({m(api,input){\n\"use strict\";\n";
    static const char frame_c_suffix[] = "\n}})";
    size_t frame_c_len = 0;
    char *frame_c = concat_frame(
        frame_c_prefix, sizeof(frame_c_prefix) - 1,
        body, blen,
        frame_c_suffix, sizeof(frame_c_suffix) - 1,
        &frame_c_len);
    if (!frame_c) {
        return set_output_cstr("{\"err\":{\"kind\":\"budget\",\"message\":\"out of memory\"}}");
    }
    JSValue bytecode = JS_Eval(
        g_ctx, frame_c, frame_c_len, "<script>",
        JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_STRICT | JS_EVAL_FLAG_COMPILE_ONLY);
    free(frame_c);
    if (JS_IsException(bytecode)) {
        return format_exception(g_ctx, "compile");
    }
    JSValue obj = JS_EvalFunction(g_ctx, bytecode);
    if (JS_IsException(obj)) {
        return format_exception(g_ctx, "compile");
    }
    JSValue fn = JS_GetPropertyStr(g_ctx, obj, "m");
    JS_FreeValue(g_ctx, obj);
    if (JS_IsException(fn)) {
        return format_exception(g_ctx, "compile");
    }
    if (!JS_IsFunction(g_ctx, fn)) {
        JS_FreeValue(g_ctx, fn);
        return make_error_json(g_ctx, "compile", "compiled script is not a function");
    }
    g_slots[slot] = fn;
    g_slot_used[slot] = 1;
    return set_output_cstr("{\"ok\":true}");
}

static uint64_t invoke_function(JSContext *ctx, JSValue fn,
                                uint32_t api_methods_ptr, uint32_t api_methods_len,
                                uint32_t input_ptr, uint32_t input_len) {
    clear_last_host_err(ctx);
    JSValue argv[2];
    int argc = 0;

    if (api_methods_len > 0) {
        JSValue api = build_api_object(ctx, (const char *)(uintptr_t)api_methods_ptr,
                                       (size_t)api_methods_len);
        if (JS_IsException(api)) {
            return format_exception(ctx, "runtime");
        }
        argv[argc++] = api;
    }
    if (input_len > 0) {
        JSValue input = JS_ParseJSON(ctx, (const char *)(uintptr_t)input_ptr,
                                     (size_t)input_len, "<input>");
        if (JS_IsException(input)) {
            for (int i = 0; i < argc; i++) {
                JS_FreeValue(ctx, argv[i]);
            }
            return format_exception(ctx, "runtime");
        }
        argv[argc++] = input;
    }

    JSValue ret = JS_Call(ctx, fn, JS_UNDEFINED, argc, argv);
    for (int i = 0; i < argc; i++) {
        JS_FreeValue(ctx, argv[i]);
    }
    if (JS_IsException(ret)) {
        return format_exception(ctx, "runtime");
    }
    clear_last_host_err(ctx);

    if (JS_IsUndefined(ret)) {
        JS_FreeValue(ctx, ret);
        return set_output_cstr("{\"ok_undefined\":true}");
    }

    JSValue wrapper = JS_NewObject(ctx);
    if (JS_IsException(wrapper)) {
        JS_FreeValue(ctx, ret);
        return set_output_cstr("{\"err\":{\"kind\":\"budget\",\"message\":\"out of memory\"}}");
    }
    JS_DefinePropertyValueStr(ctx, wrapper, "ok", ret, JS_PROP_C_W_E);
    return set_output_js_json(ctx, wrapper);
}

__attribute__((export_name("sb_call_slot")))
uint64_t sb_call_slot(uint32_t slot,
                      uint32_t api_methods_ptr, uint32_t api_methods_len,
                      uint32_t input_ptr, uint32_t input_len) {
    if (!g_ctx) {
        return set_output_cstr("{\"err\":{\"kind\":\"runtime\",\"message\":\"sandbox not initialized\"}}");
    }
    if (slot >= MAX_SLOTS || !g_slot_used[slot]) {
        return make_error_json(g_ctx, "runtime", "uncompiled script slot");
    }
    JS_UpdateStackTop(g_rt);
    return invoke_function(g_ctx, g_slots[slot],
                           api_methods_ptr, api_methods_len,
                           input_ptr, input_len);
}

__attribute__((export_name("sb_eval_once")))
uint64_t sb_eval_once(uint32_t code_ptr, uint32_t code_len,
                      uint32_t api_methods_ptr, uint32_t api_methods_len,
                      uint32_t input_ptr, uint32_t input_len) {
    if (!g_ctx) {
        return set_output_cstr("{\"err\":{\"kind\":\"runtime\",\"message\":\"sandbox not initialized\"}}");
    }
    JS_UpdateStackTop(g_rt);
    const char *code = (const char *)(uintptr_t)code_ptr;
    JSValue fn = JS_Eval(g_ctx, code, (size_t)code_len, "<script>",
                         JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_STRICT);
    if (JS_IsException(fn)) {
        return format_exception(g_ctx, "compile");
    }
    if (!JS_IsFunction(g_ctx, fn)) {
        JS_FreeValue(g_ctx, fn);
        return make_error_json(g_ctx, "compile", "compiled wrapper is not a function");
    }
    uint64_t res = invoke_function(g_ctx, fn,
                                   api_methods_ptr, api_methods_len,
                                   input_ptr, input_len);
    JS_FreeValue(g_ctx, fn);
    return res;
}
