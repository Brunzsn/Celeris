/* Levitas dynamic native plugin C ABI, version 1 (SPEC 10.8).
 *
 * Mirrors crates/abi/src/lib.rs. Host and plugin must agree on
 * LV_ABI_VERSION and struct sizes; incompatible tables are rejected at load
 * time before script code runs.
 */
#ifndef LEVITAS_PLUGIN_H
#define LEVITAS_PLUGIN_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define LV_ABI_VERSION 1u
#define LV_PLUGIN_ENTRY_SYMBOL "lv_plugin_entry_v1"

typedef uint32_t LvStatus;
#define LV_OK 0u
#define LV_ERR_PLUGIN 1u
#define LV_ERR_TYPE 2u
#define LV_ERR_RANGE 3u
#define LV_ERR_INVALID 4u
#define LV_ERR_ABI 5u
#define LV_ERR_NOT_FOUND 6u

typedef struct LvContext LvContext;
typedef void *LvHandle;
typedef void *LvCallback;
typedef void *LvWaker;

#define LV_TAG_NONE 0u
#define LV_TAG_BOOL 1u
#define LV_TAG_INT 2u
#define LV_TAG_FLOAT 3u
#define LV_TAG_STRING 4u
#define LV_TAG_BYTES 5u
#define LV_TAG_LIST 6u
#define LV_TAG_MAP 7u
#define LV_TAG_HOST 8u
#define LV_TAG_FUNCTION 9u
#define LV_TAG_MODULE 10u
#define LV_TAG_ERROR 11u
#define LV_TAG_OTHER 255u

#define LV_ARITY_EXACT 0u
#define LV_ARITY_RANGE 1u
#define LV_ARITY_ANY 2u

typedef struct LvArity {
    uint32_t kind;
    uint32_t unbounded;
    size_t min;
    size_t max;
} LvArity;

#define LV_EXPORT_FUNCTION 0u
#define LV_EXPORT_CONSTANT 1u
#define LV_EXPORT_ASYNC_FUNCTION 2u

#define LV_POLL_PENDING 0u
#define LV_POLL_READY 1u
#define LV_ASYNC_READY 0u
#define LV_ASYNC_PENDING 1u

#define LV_HOST_POLICY_LOCAL 0u
#define LV_HOST_POLICY_TRANSFER 1u
#define LV_HOST_POLICY_SHARED 2u

#define LV_HOST_METHOD_READ_ONLY 0u
#define LV_HOST_METHOD_MUTATING 1u
#define LV_HOST_METHOD_ASYNC 2u

#define LV_HOST_OP_METHOD 0u
#define LV_HOST_OP_ASYNC_METHOD 1u
#define LV_HOST_OP_PROPERTY 2u
#define LV_HOST_OP_DISPLAY 3u
#define LV_HOST_OP_EQ 4u
#define LV_HOST_OP_HASH 5u
#define LV_HOST_OP_STEP 6u
#define LV_HOST_OP_CLOSE 7u
#define LV_HOST_OP_TRANSFER 8u
#define LV_HOST_OP_RESTORE 9u

#define LV_OP_NONE UINT64_MAX
#define LV_OPT_NONE 0u
#define LV_OPT_VALUE 1u

typedef struct LvPair {
    LvHandle key;
    LvHandle value;
} LvPair;

typedef struct LvBuffer {
    uint8_t *ptr;
    size_t len;
    void (*free)(uint8_t *ptr, size_t len);
} LvBuffer;

typedef struct LvOpaqueOut {
    void *ptr;
    void (*drop)(void *ptr);
} LvOpaqueOut;

typedef struct LvStateOut {
    void *ptr;
} LvStateOut;

typedef struct LvBoolOut {
    uint8_t value;
} LvBoolOut;

typedef struct LvU64Out {
    uint64_t value;
} LvU64Out;

typedef struct LvOptValueOut {
    uint32_t kind;
    uint32_t _reserved;
    LvHandle value;
} LvOptValueOut;

typedef struct LvHostOp LvHostOp;
typedef struct LvHostOpPollOut {
    uint32_t kind;
    uint32_t _reserved;
    LvHandle value;
} LvHostOpPollOut;

typedef struct LvHostOpVtable {
    LvStatus (*poll)(LvHostOp *op, LvContext *ctx, LvHostOpPollOut *out);
    void (*cancel)(LvHostOp *op);
    void (*drop)(LvHostOp *op);
} LvHostOpVtable;

struct LvHostOp {
    void *state;
    const LvHostOpVtable *vtable;
};

typedef struct LvAsyncStartOut {
    uint32_t kind;
    uint32_t _reserved;
    LvHandle value;
    LvHostOp *op;
} LvAsyncStartOut;

typedef LvStatus (*LvNativeFn)(LvContext *ctx, const LvHandle *args, size_t argc, LvHandle *out);
typedef LvStatus (*LvAsyncNativeFn)(LvContext *ctx, const LvHandle *args, size_t argc, LvAsyncStartOut *out);
typedef LvStatus (*LvConstFn)(LvContext *ctx, LvHandle *out);
typedef void (*LvStateDropFn)(void *state);

typedef LvStatus (*LvHostTypeDispatchFn)(
    LvContext *ctx, uint32_t kind, uint64_t type_id, uint64_t op_id,
    void *state, void *state2, const LvHandle *args, size_t argc, void *out);

typedef struct LvExportDesc {
    const uint8_t *name_ptr;
    size_t name_len;
    uint32_t kind;
    LvArity arity;
    LvNativeFn func;            /* LV_EXPORT_FUNCTION */
    LvAsyncNativeFn async_func; /* LV_EXPORT_ASYNC_FUNCTION */
    LvConstFn make_constant;    /* LV_EXPORT_CONSTANT */
} LvExportDesc;

typedef struct LvHostMethodDesc {
    const uint8_t *name_ptr;
    size_t name_len;
    uint32_t kind;
    uint32_t _reserved;
    LvArity arity;
    uint64_t op_id;
} LvHostMethodDesc;

typedef struct LvHostPropertyDesc {
    const uint8_t *name_ptr;
    size_t name_len;
    uint64_t op_id;
} LvHostPropertyDesc;

typedef struct LvHostTypeDesc {
    uint64_t type_id;
    const uint8_t *name_ptr;
    size_t name_len;
    uint32_t policy;
    uint32_t _reserved;
    LvStateDropFn state_drop;
    LvHostTypeDispatchFn dispatch;
    const LvHostMethodDesc *methods_ptr;
    size_t methods_len;
    const LvHostPropertyDesc *properties_ptr;
    size_t properties_len;
    uint64_t display_op;
    uint64_t eq_op;
    uint64_t hash_op;
    uint64_t step_op;
    uint64_t close_op;
    uint64_t transfer_op;
    uint64_t restore_op;
} LvHostTypeDesc;

typedef struct LvModuleDesc {
    size_t struct_size;
    uint32_t abi_version;
    uint32_t _reserved;
    const uint8_t *name_ptr;
    size_t name_len;
    const LvExportDesc *exports_ptr;
    size_t exports_len;
    const LvHostTypeDesc *host_types_ptr;
    size_t host_types_len;
} LvModuleDesc;

typedef struct LvHostApi LvHostApi;
typedef LvStatus (*LvEntryFn)(const LvHostApi *host, LvModuleDesc *out);

struct LvHostApi {
    uint32_t abi_version;
    uint32_t _reserved;
    size_t size;

    LvHandle (*value_new_none)(void);
    LvHandle (*value_new_bool)(uint8_t value);
    LvHandle (*value_new_int)(int64_t value);
    LvHandle (*value_new_float)(double value);
    LvHandle (*value_new_str)(const uint8_t *ptr, size_t len);
    LvHandle (*value_new_bytes)(const uint8_t *ptr, size_t len);
    LvHandle (*value_new_error)(const uint8_t *kind_ptr, size_t kind_len,
                                const uint8_t *message_ptr, size_t message_len);
    LvHandle (*value_new_list)(const LvHandle *items, size_t len);
    LvStatus (*value_new_map)(LvContext *ctx, const LvPair *pairs, size_t len, LvHandle *out);

    LvHandle (*value_retain)(LvHandle handle);
    void (*value_release)(LvHandle handle);

    uint32_t (*value_tag)(LvHandle handle);
    LvStatus (*value_type_name)(LvHandle handle, const uint8_t **ptr, size_t *len);

    LvStatus (*value_as_bool)(LvHandle handle, uint8_t *out);
    LvStatus (*value_as_int)(LvHandle handle, int64_t *out);
    LvStatus (*value_as_float)(LvHandle handle, double *out);
    LvStatus (*value_as_str)(LvHandle handle, const uint8_t **ptr, size_t *len);
    LvStatus (*value_as_bytes)(LvHandle handle, const uint8_t **ptr, size_t *len);

    LvStatus (*value_list_len)(LvHandle handle, size_t *len);
    LvStatus (*value_list_get)(LvHandle handle, size_t index, LvHandle *out);
    LvStatus (*value_map_len)(LvHandle handle, size_t *len);
    LvStatus (*value_map_get)(LvHandle handle, size_t index, LvHandle *key_out, LvHandle *value_out);

    LvStatus (*ctx_call)(LvContext *ctx, LvHandle callee, const LvHandle *args, size_t argc, LvHandle *out);
    LvStatus (*ctx_check_cancelled)(LvContext *ctx);
    uint64_t (*ctx_interpreter_id)(LvContext *ctx);
    LvStatus (*ctx_write_stdout)(LvContext *ctx, const uint8_t *ptr, size_t len);
    LvStatus (*ctx_flush_stdout)(LvContext *ctx);
    LvStatus (*ctx_write_stderr)(LvContext *ctx, const uint8_t *ptr, size_t len);
    LvStatus (*ctx_flush_stderr)(LvContext *ctx);

    void (*error_set)(LvContext *ctx, const uint8_t *kind_ptr, size_t kind_len,
                      const uint8_t *message_ptr, size_t message_len);
    LvStatus (*error_get)(LvContext *ctx, const uint8_t **kind_ptr, size_t *kind_len,
                          const uint8_t **message_ptr, size_t *message_len);

    LvStatus (*host_value_new)(LvContext *ctx, uint64_t type_id, void *state_ptr,
                               LvStateDropFn state_drop, LvHandle *out);
    LvStatus (*value_host_state)(LvContext *ctx, LvHandle handle, uint64_t type_id,
                                 void **out_state);
    LvStatus (*ctx_new_cell)(LvContext *ctx, LvHandle initial, LvHandle *out);
    LvStatus (*cell_get)(LvHandle handle, LvHandle *out);
    LvStatus (*cell_set)(LvHandle handle, LvHandle value);
    LvStatus (*ctx_callback)(LvContext *ctx, LvHandle callee, LvCallback *out);
    LvCallback (*callback_retain)(LvCallback cb);
    void (*callback_release)(LvCallback cb);
    LvStatus (*ctx_invoke)(LvContext *ctx, LvCallback cb, const LvHandle *args,
                           size_t argc, LvHandle *out);
    LvStatus (*ctx_task_spawn)(LvContext *ctx, LvHandle task, LvHandle *out);
    LvStatus (*ctx_task_yield_now)(LvContext *ctx, LvHandle *out);
    LvStatus (*ctx_task_cancel)(LvContext *ctx, LvHandle task, LvHandle *out);
    LvStatus (*ctx_task_scope)(LvContext *ctx, LvHandle callable, const LvHandle *args,
                               size_t argc, uint8_t shielded, LvHandle *out);
    LvStatus (*ctx_channel_new)(LvContext *ctx, size_t capacity, LvHandle *out);
    LvStatus (*ctx_isolate_spawn)(LvContext *ctx, LvHandle callable, const LvHandle *args,
                                  size_t argc, LvHandle *out);
    LvStatus (*ctx_read_line)(LvContext *ctx, LvBuffer *out);
    LvWaker (*op_ctx_waker)(LvContext *ctx);
    LvWaker (*waker_retain)(LvWaker waker);
    void (*waker_release)(LvWaker waker);
    void (*waker_wake)(LvWaker waker);
    uint8_t (*waker_same)(LvWaker a, LvWaker b);
    LvStatus (*op_ctx_register_pending)(LvContext *ctx);
    LvStatus (*op_ctx_schedule_wake_after)(LvContext *ctx, uint64_t delay_secs,
                                           uint32_t delay_nanos);
    void (*op_ctx_unregister_pending)(LvContext *ctx);
    void (*op_ctx_wake)(LvContext *ctx);
};

/* Every plugin library exports this entry point:
 *
 *   LvStatus lv_plugin_entry_v1(const LvHostApi *host, LvModuleDesc *out);
 *
 * The plugin checks host->abi_version == LV_ABI_VERSION and
 * host->size >= sizeof(LvHostApi), stores host for later calls, and fills
 * *out. The host validates the returned descriptor before any script code
 * runs. The SDK exposes helper shims; plugin code should not implement this
 * function by hand unless targeting the C ABI directly.
 */

#ifdef __cplusplus
}
#endif

#endif /* LEVITAS_PLUGIN_H */
