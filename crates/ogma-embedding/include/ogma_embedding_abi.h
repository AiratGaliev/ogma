#ifndef OGMA_EMBEDDING_ABI_H
#define OGMA_EMBEDDING_ABI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define OGMA_ABI_MAJOR 1u
#define OGMA_ABI_MINOR 8u
#define OGMA_ABI_PATCH 0u
#define OGMA_HOST_DESCRIPTOR_VERSION 1u

#define OGMA_FEATURE_OPAQUE_HANDLES      (UINT64_C(1) << 0)
#define OGMA_FEATURE_ROOT_SCOPES         (UINT64_C(1) << 1)
#define OGMA_FEATURE_PERSISTENT_HANDLES  (UINT64_C(1) << 2)
#define OGMA_FEATURE_CALLBACKS           (UINT64_C(1) << 3)
#define OGMA_FEATURE_COMPLETIONS         (UINT64_C(1) << 4)
#define OGMA_FEATURE_NATIVE_ROOT_FRAMES   (UINT64_C(1) << 5)
#define OGMA_FEATURE_EXECUTION_CALLS      (UINT64_C(1) << 6)
#define OGMA_FEATURE_NATIVE_EXECUTION_POLLS (UINT64_C(1) << 7)
/* Debug/development builds only; omitted from release ABI feature negotiation. */
#define OGMA_FEATURE_NATIVE_DEBUGGER_POLLS (UINT64_C(1) << 8)
#define OGMA_FEATURE_PROPERTY_READS          (UINT64_C(1) << 9)
#define OGMA_FEATURE_PROPERTY_WRITES         (UINT64_C(1) << 10)
#define OGMA_FEATURE_EXECUTION_CONSTRUCTS    (UINT64_C(1) << 11)
#define OGMA_FEATURE_HOST_CAPABILITY_CALLS   (UINT64_C(1) << 12)
#define OGMA_MAX_PROPERTY_KEY_BYTES          4096u
#define OGMA_NATIVE_ROOT_PROTOCOL_VERSION 1u
#define OGMA_NATIVE_SAFEPOINT_COLLECT      (1u << 0)

#define OGMA_STATUS_OK                   0u
#define OGMA_STATUS_INVALID_ARGUMENT     1u
#define OGMA_STATUS_INCOMPATIBLE_ABI     2u
#define OGMA_STATUS_UNSUPPORTED_FEATURE  3u
#define OGMA_STATUS_WRONG_THREAD         4u
#define OGMA_STATUS_STALE_HANDLE         5u
#define OGMA_STATUS_TYPE_MISMATCH        6u
#define OGMA_STATUS_OUT_OF_RANGE         7u
#define OGMA_STATUS_REENTRANCY_LIMIT     8u
#define OGMA_STATUS_CALLBACK_ERROR       9u
#define OGMA_STATUS_INVALID_COMPLETION   10u
#define OGMA_STATUS_BUSY                 11u
#define OGMA_STATUS_PANIC                12u
#define OGMA_STATUS_INTERNAL_ERROR       13u

#define OGMA_COMPLETION_NORMAL   0u
#define OGMA_COMPLETION_THROW    1u
#define OGMA_COMPLETION_RETURN   2u
#define OGMA_COMPLETION_BREAK    3u
#define OGMA_COMPLETION_CONTINUE 4u
/* ABI 1.8+: reserved carries OGMA_EXECUTION_INTERRUPTION_*; value must be zero. */
#define OGMA_COMPLETION_INTERRUPTED 5u

#define OGMA_HOST_SIGNATURE_GENERIC              0u
#define OGMA_HOST_SIGNATURE_F64_BINARY           1u
#define OGMA_HOST_SIGNATURE_NUMBER_HANDLE_BINARY 2u

#define OGMA_HOST_SIGNATURE_ID_GENERIC              UINT64_C(0)
#define OGMA_HOST_SIGNATURE_ID_F64_BINARY           UINT64_C(0x1001)
#define OGMA_HOST_SIGNATURE_ID_NUMBER_HANDLE_BINARY UINT64_C(0x1002)

#define OGMA_HOST_EFFECT_MAY_ALLOCATE (1u << 0)
#define OGMA_HOST_EFFECT_MAY_GC       (1u << 1)
#define OGMA_HOST_EFFECT_MAY_THROW    (1u << 2)
#define OGMA_HOST_EFFECT_MAY_SUSPEND  (1u << 3)
/* ABI 1.2: this callback may invoke ogma_context_call from its active scope. */
#define OGMA_HOST_EFFECT_MAY_REENTER  (1u << 4)

typedef uint32_t OgmaStatus;

typedef struct OgmaAbiVersion {
    uint16_t major;
    uint16_t minor;
    uint16_t patch;
    uint16_t reserved;
    uint32_t struct_size;
    uint32_t reserved2;
    uint64_t features;
} OgmaAbiVersion;

/* Opaque owner-thread Runtime pointer; its Rust implementation is private. */
typedef struct OgmaRuntime OgmaRuntime;

/* Opaque, generation-checked ABI records. Each is exactly 40 bytes. */
typedef struct OgmaContextHandle { uint64_t opaque[5]; } OgmaContextHandle;
typedef struct OgmaHandle { uint64_t opaque[5]; } OgmaHandle;
typedef struct OgmaRootScopeHandle { uint64_t opaque[5]; } OgmaRootScopeHandle;
typedef struct OgmaPersistentHandle { uint64_t opaque[5]; } OgmaPersistentHandle;
typedef struct OgmaCallbackHandle { uint64_t opaque[5]; } OgmaCallbackHandle;
typedef struct OgmaNativeFrameHandle { uint64_t opaque[5]; } OgmaNativeFrameHandle;

/* Versioned precise shadow-root metadata; all pointers are call-scoped input. */
typedef struct OgmaNativeSafepointMapV1 {
    uint32_t struct_size;
    uint32_t safepoint_id;
    uint32_t live_slot_count;
    uint32_t reserved;
    const uint32_t *live_slots;
} OgmaNativeSafepointMapV1;

typedef struct OgmaNativeFrameDescriptorV1 {
    uint32_t struct_size;
    uint32_t protocol_version;
    uint64_t function_id;
    uint32_t root_slot_count;
    uint32_t safepoint_count;
    const OgmaNativeSafepointMapV1 *safepoints;
} OgmaNativeFrameDescriptorV1;

/* A live boxed JS value slot. The Heap traces value only when it is a managed reference. */
typedef struct OgmaNativeRootSlotV1 {
    uint32_t slot;
    uint32_t reserved;
    OgmaHandle value;
} OgmaNativeRootSlotV1;

/* Script completion kind is separate from OgmaStatus transport status.
 * ABI 1.8 host callbacks may return OGMA_COMPLETION_INTERRUPTED: reserved then
 * carries a non-zero OGMA_EXECUTION_INTERRUPTION_* reason and value must be zero.
 * All other completion kinds require reserved == 0. */
typedef struct OgmaCompletion {
    uint32_t kind;
    uint32_t reserved;
    OgmaHandle value;
} OgmaCompletion;

/* Additive ABI 1.2 record: script completion remains separate from status. */
#define OGMA_EXECUTION_COMPLETION_RETURN       0u
#define OGMA_EXECUTION_COMPLETION_THROW        1u
#define OGMA_EXECUTION_COMPLETION_INTERRUPTED  2u

#define OGMA_EXECUTION_INTERRUPTION_NONE           0u
#define OGMA_EXECUTION_INTERRUPTION_FUEL_EXHAUSTED 1u
#define OGMA_EXECUTION_INTERRUPTION_CANCELLED      2u
#define OGMA_EXECUTION_INTERRUPTION_DEADLINE       3u

typedef struct OgmaExecutionCompletionV1 {
    uint32_t struct_size;
    uint32_t kind;
    uint32_t interruption;
    uint32_t reserved;
    OgmaHandle value;
} OgmaExecutionCompletionV1;

/* Callback argument handles are borrowed and valid only during the callback. */
typedef OgmaStatus (*OgmaHostCallback)(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    const OgmaHandle *arguments,
    size_t arguments_len,
    OgmaCompletion *completion,
    void *user_data);

typedef OgmaStatus (*OgmaPrimitiveF64Thunk)(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    double left,
    double right,
    double *out_result,
    void *user_data);

typedef OgmaStatus (*OgmaNumberHandleF64Thunk)(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    OgmaHandle left,
    OgmaHandle right,
    double *out_result,
    void *user_data);

/* Canonical ABI-v1 typed host-function descriptor. */
typedef struct OgmaHostFunctionDescriptor {
    uint32_t struct_size;
    uint16_t descriptor_version;
    uint16_t abi_major;
    uint16_t abi_minor;
    uint16_t reserved;
    uint64_t function_id;
    uint8_t name[128];
    uint16_t name_len;
    uint16_t reserved_name;
    uint32_t signature;
    uint64_t signature_id;
    uint32_t effects;
    uint32_t reserved_effects;
    uint64_t required_capabilities;
    OgmaPrimitiveF64Thunk primitive_f64_thunk;
    OgmaNumberHandleF64Thunk number_handle_f64_thunk;
    OgmaHostCallback generic_callback;
    void *user_data;
} OgmaHostFunctionDescriptor;

typedef struct OgmaHostFunctionSlot {
    uint64_t registry_id;
    uint32_t slot_index;
    uint32_t slot_generation;
    uint16_t abi_major;
    uint16_t abi_minor;
} OgmaHostFunctionSlot;

/* Active-callback-only helpers. All handles expire when their callback ends. */
OgmaStatus ogma_context_get_this_value(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    OgmaHandle *out_value);
OgmaStatus ogma_context_call(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    OgmaHandle callee,
    OgmaHandle this_value,
    const OgmaHandle *arguments,
    size_t arguments_len,
    OgmaExecutionCompletionV1 *out_completion);
/* ABI 1.8: invoke a static host capability through the active Runtime registry. */
OgmaStatus ogma_context_host_call(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    uint64_t capability_identity,
    const OgmaHandle *arguments,
    size_t arguments_len,
    OgmaExecutionCompletionV1 *out_completion);
/* ABI 1.7: reentrant JavaScript construction with standard new/return semantics. */
OgmaStatus ogma_context_construct(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    OgmaHandle constructor,
    const OgmaHandle *arguments,
    size_t arguments_len,
    OgmaExecutionCompletionV1 *out_completion);
/* ABI 1.5: static named-property reads stay inside the shared Runtime. */
OgmaStatus ogma_context_get_property(
    const OgmaRuntime *runtime,
    const OgmaContextHandle *context,
    const OgmaHandle *object,
    const uint8_t *key_utf8,
    size_t key_len,
    OgmaHandle *out_value);
/* ABI 1.6: static named-property writes use the shared Runtime. */
OgmaStatus ogma_context_set_property(
    const OgmaRuntime *runtime,
    const OgmaContextHandle *context,
    const OgmaHandle *object,
    const OgmaHandle *value,
    const uint8_t *key_utf8,
    size_t key_len);
OgmaStatus ogma_context_collect_unrooted(
    const OgmaRuntime *runtime,
    OgmaContextHandle context);
/* Native code must publish the exact live-root map before a GC-capable call. */
OgmaStatus ogma_native_frame_enter(
    const OgmaRuntime *runtime,
    const OgmaContextHandle *context,
    const OgmaNativeFrameDescriptorV1 *descriptor,
    uint32_t entry_safepoint,
    const OgmaNativeRootSlotV1 *roots,
    size_t roots_len,
    OgmaNativeFrameHandle *out_frame);
OgmaStatus ogma_native_frame_safepoint(
    const OgmaRuntime *runtime,
    const OgmaContextHandle *context,
    const OgmaNativeFrameHandle *frame,
    uint32_t safepoint,
    uint32_t flags,
    const OgmaNativeRootSlotV1 *roots,
    size_t roots_len);
/*
 * Publishes the exact live-root map, charges completed canonical work units to
 * the active invocation's shared fuel, then checks cancellation and deadline.
 * completed_work_units must not exceed the execution's interrupt_poll_interval.
 * will_continue is exactly 0 or 1. out_interruption receives one of the
 * OGMA_EXECUTION_INTERRUPTION_* values (NONE means continue).
 */
OgmaStatus ogma_native_frame_poll(
    const OgmaRuntime *runtime,
    const OgmaContextHandle *context,
    const OgmaNativeFrameHandle *frame,
    uint32_t safepoint,
    const OgmaNativeRootSlotV1 *roots,
    size_t roots_len,
    uint64_t completed_work_units,
    uint32_t will_continue,
    uint32_t *out_interruption);
/*
 * Debug/development builds only (OGMA_FEATURE_NATIVE_DEBUGGER_POLLS).
 * Publishes roots and charges work before servicing a debugger pause at native_offset.
 */
OgmaStatus ogma_native_frame_debug_poll(
    const OgmaRuntime *runtime,
    const OgmaContextHandle *context,
    const OgmaNativeFrameHandle *frame,
    uint32_t safepoint,
    const OgmaNativeRootSlotV1 *roots,
    size_t roots_len,
    uint64_t completed_work_units,
    uint32_t will_continue,
    uint32_t native_offset,
    uint32_t *out_interruption);
OgmaStatus ogma_native_frame_leave(
    const OgmaRuntime *runtime,
    const OgmaContextHandle *context,
    const OgmaNativeFrameHandle *frame);
OgmaStatus ogma_native_frame_retain_root(
    const OgmaRuntime *runtime,
    const OgmaContextHandle *context,
    const OgmaNativeFrameHandle *frame,
    uint32_t slot,
    OgmaHandle *out_value);
OgmaStatus ogma_context_release_value(
    const OgmaRuntime *runtime,
    const OgmaContextHandle *context,
    const OgmaHandle *value);
OgmaStatus ogma_context_create_object(
    const OgmaRuntime *runtime,
    const OgmaContextHandle *context,
    OgmaHandle *out_value);
OgmaStatus ogma_context_create_number(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    double number,
    OgmaHandle *out_value);
OgmaStatus ogma_context_get_number(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    OgmaHandle value,
    double *out_number);
OgmaStatus ogma_context_create_boolean(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    uint8_t boolean,
    OgmaHandle *out_value);
OgmaStatus ogma_context_get_boolean(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    OgmaHandle value,
    uint8_t *out_boolean);
OgmaStatus ogma_context_get_i32(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    OgmaHandle value,
    int32_t *out_integer);
OgmaStatus ogma_context_sum_numbers(
    const OgmaRuntime *runtime,
    OgmaContextHandle context,
    const OgmaHandle *handles,
    size_t count,
    double *out_sum);

OgmaAbiVersion ogma_abi_version(void);
OgmaStatus ogma_abi_negotiate(
    uint16_t required_major,
    uint16_t minimum_minor,
    uint64_t required_features,
    OgmaAbiVersion *out_version);
OgmaStatus ogma_primitive_add_f64(double left, double right, double *out_result);

#if defined(__cplusplus)
static_assert(sizeof(OgmaAbiVersion) == 24, "OgmaAbiVersion ABI layout mismatch");
static_assert(sizeof(OgmaContextHandle) == 40, "OgmaContextHandle ABI layout mismatch");
static_assert(sizeof(OgmaHandle) == 40, "OgmaHandle ABI layout mismatch");
static_assert(sizeof(OgmaRootScopeHandle) == 40, "OgmaRootScopeHandle ABI layout mismatch");
static_assert(sizeof(OgmaPersistentHandle) == 40, "OgmaPersistentHandle ABI layout mismatch");
static_assert(sizeof(OgmaCallbackHandle) == 40, "OgmaCallbackHandle ABI layout mismatch");
static_assert(sizeof(OgmaCompletion) == 48, "OgmaCompletion ABI layout mismatch");
static_assert(sizeof(OgmaExecutionCompletionV1) == 56, "OgmaExecutionCompletionV1 ABI layout mismatch");
static_assert(sizeof(OgmaHostFunctionDescriptor) == 216, "OgmaHostFunctionDescriptor ABI layout mismatch");
static_assert(sizeof(OgmaHostFunctionSlot) == 24, "OgmaHostFunctionSlot ABI layout mismatch");
static_assert(sizeof(OgmaNativeFrameHandle) == 40, "OgmaNativeFrameHandle ABI layout mismatch");
static_assert(sizeof(OgmaNativeSafepointMapV1) == 24, "OgmaNativeSafepointMapV1 ABI layout mismatch");
static_assert(sizeof(OgmaNativeFrameDescriptorV1) == 32, "OgmaNativeFrameDescriptorV1 ABI layout mismatch");
static_assert(sizeof(OgmaNativeRootSlotV1) == 48, "OgmaNativeRootSlotV1 ABI layout mismatch");
#else
_Static_assert(sizeof(OgmaAbiVersion) == 24, "OgmaAbiVersion ABI layout mismatch");
_Static_assert(sizeof(OgmaContextHandle) == 40, "OgmaContextHandle ABI layout mismatch");
_Static_assert(sizeof(OgmaHandle) == 40, "OgmaHandle ABI layout mismatch");
_Static_assert(sizeof(OgmaRootScopeHandle) == 40, "OgmaRootScopeHandle ABI layout mismatch");
_Static_assert(sizeof(OgmaPersistentHandle) == 40, "OgmaPersistentHandle ABI layout mismatch");
_Static_assert(sizeof(OgmaCallbackHandle) == 40, "OgmaCallbackHandle ABI layout mismatch");
_Static_assert(sizeof(OgmaCompletion) == 48, "OgmaCompletion ABI layout mismatch");
_Static_assert(sizeof(OgmaExecutionCompletionV1) == 56, "OgmaExecutionCompletionV1 ABI layout mismatch");
_Static_assert(sizeof(OgmaHostFunctionDescriptor) == 216, "OgmaHostFunctionDescriptor ABI layout mismatch");
_Static_assert(sizeof(OgmaHostFunctionSlot) == 24, "OgmaHostFunctionSlot ABI layout mismatch");
_Static_assert(sizeof(OgmaNativeFrameHandle) == 40, "OgmaNativeFrameHandle ABI layout mismatch");
_Static_assert(sizeof(OgmaNativeSafepointMapV1) == 24, "OgmaNativeSafepointMapV1 ABI layout mismatch");
_Static_assert(sizeof(OgmaNativeFrameDescriptorV1) == 32, "OgmaNativeFrameDescriptorV1 ABI layout mismatch");
_Static_assert(sizeof(OgmaNativeRootSlotV1) == 48, "OgmaNativeRootSlotV1 ABI layout mismatch");
#endif

#ifdef __cplusplus
}
#endif

#endif
