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

#define LV_TAG_NONE 0u
#define LV_TAG_BOOL 1u
#define LV_TAG_INT 2u
#define LV_TAG_FLOAT 3u
#define LV_TAG_LIST 6u
#define LV_TAG_STRING 4u
#define LV_TAG_BYTES 5u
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

typedef struct LvPair {
    LvHandle key;
    LvHandle value;
} LvPair;

typedef LvStatus (*LvNativeFn)(LvContext *ctx, const LvHandle *args, size_t argc, LvHandle *out);
typedef LvStatus (*LvConstFn)(LvContext *ctx, LvHandle *out);

typedef struct LvExportDesc {
    const uint8_t *name_ptr;
    size_t name_len;
    uint32_t kind;
    LvArity arity;
    LvNativeFn func;            /* present for LV_EXPORT_FUNCTION */
    LvConstFn make_constant;    /* present for LV_EXPORT_CONSTANT */
} LvExportDesc;

typedef struct LvModuleDesc {
    size_t struct_size;
    uint32_t abi_version;
    uint32_t _reserved;
    const uint8_t *name_ptr;
    size_t name_len;
    const LvExportDesc *exports_ptr;
    size_t exports_len;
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
