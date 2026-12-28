# Rust embedding ABI — M0 proof and M1 production boundary

## Authority and scope

This document keeps two distinct evidence sets together without conflating their guarantees. The historical M0 proof lives in `benchmarks/rust-abi/` and uses a mock value store/callback dispatcher. The production synchronous M1 embedding implementation lives in `crates/ogma-embedding/` and uses the verified OGMB interpreter and the real Runtime heap. The M0 statements below apply only to that mock proof; they do not describe the current repository state or replace the production M1 contract later in this document.

This document is not a new permanent architecture authority and does not freeze capabilities beyond the implemented versioned contract. The authoritative requirements remain the Ogma Notion architecture specification, especially sections 0.5 and 8.1–8.9.2. If either implementation or proof conflicts with that specification, the specification wins and the discrepancy must be resolved explicitly.

## M0 proof: Versioning and compatibility

The proof advertises ABI version **1.0.0** and a feature bitset. Consumers negotiate a required major, minimum minor and required feature mask before creating a runtime.

- Major mismatch is incompatible.
- A consumer requiring a minor newer than the implementation is incompatible.
- Unknown required feature bits are rejected.
- Within ABI major 1, a compatible minor revision may add optional exported functions or feature bits while preserving every existing struct layout, token representation, function signature/calling convention, status/completion value and ownership/lifetime rule. It must not append fields to an existing C struct.
- `OgmaAbiVersion` is a fixed 24-byte ABI-v1 record. Its `struct_size` field is a layout sanity marker, not an output-buffer capacity; it does not authorize a newer library to write a larger record into storage allocated by an older consumer. Additional manifest metadata requires a separate size-negotiated query/descriptor (or a new major-version API with distinct symbols).
- A change to an existing field's meaning, token contract, completion convention, calling convention or ownership/lifetime semantics is incompatible and requires a major revision.
- Patch revisions are restricted to fixes that do not change the binary contract.
- Reserved fields are zero in v1.0.0.

The returned v1 descriptor reports its exact fixed size so consumers can verify that the expected record was returned. Future metadata must use a separately size-negotiated descriptor/query rather than extending this record in place. All exposed integer fields have explicit widths. `size_t` is used only for pointer-length pairs and therefore follows the target pointer width. This prototype does not yet implement a complete target-triple/endianness/native-entry manifest because it has no bytecode or AOT artifact contract.

Feature bits are: opaque handles, root scopes, persistent handles, callbacks, explicit completions and MOCK_PROOF. The last bit is deliberately present so a caller cannot mistake the proof harness for an executable JS Runtime.

## M0 proof: ABI surface and representation boundary

The C header is benchmarks/rust-abi/include/ogma_abi.h. OgmaRuntime is an incomplete opaque type. Context, value, root-scope, persistent and callback tokens are fixed-layout structs containing five 64-bit opaque words. The words are private in Rust and have no supported public encoding.

A token is an identity/lifecycle capability, not a pointer. It is validated against runtime identity, context identity/generation, slot index and slot generation. It must not be inspected, persisted across runtime destruction, modified or synthesized by a host. A token from another Runtime/Context or a released/recycled slot is rejected as stale.

The ABI does not expose:
- internal Rust Value/JsValue representations;
- JS object, string, function, heap-cell or GC layouts;
- compiler, parser, IR, VM frame or stack-map layouts;
- raw pointers to JS objects or runtime-owned heap cells.

The opaque runtime owner pointer is valid only as the handle returned from runtime creation. Host user_data is a host-owned pointer passed back unchanged to the callback; it is not an Ogma object reference.

## M0 proof: Threading and lifecycle

Each Runtime captures its creating thread. The safe Rust representation is !Send + !Sync; every C ABI entry verifies the owner thread before touching mutable runtime state. Different runtimes have independent identities and may be owned by different host threads. A single Runtime is not concurrently callable from multiple threads. Cross-thread work is intentionally not implemented here; the architecture requires owned messages/payloads rather than shared mutable JS values.

Destroying a Runtime from inside an active API/callback call returns Busy. Context destruction is also rejected while a callback is executing or a root scope is open. Runtime destruction consumes the unique pointer slot and writes null to it. The host must not duplicate the runtime owner pointer or call through a pointer after destruction.

## M0 proof: Values, conversions and roots

The proof currently models only Number(f64), Boolean and Function tokens. This is enough to exercise type checking and identity/lifecycle; it is not a full JS Value model.

- get_number accepts only Number.
- get_boolean accepts only Boolean, represented as uint8_t restricted to 0/1.
- get_i32 converts a Number only when finite, integral and within the i32 range; it never truncates or wraps.
- Primitive f64 arithmetic is a direct ABI call with no handle conversion.
- Bulk sum validates each handle and its type before returning a result.

A value handle is non-owning. It does not keep a value alive. The host uses explicit root scopes for temporary values and persistent roots for values retained beyond a scope.

Root scopes are strictly LIFO. A scope roots only the handles added to it and is closed exactly once. Closing an outer scope while an inner scope is active returns Busy. Persistent creation promotes a transient handle into a host-owned root; persistent_get resolves it, and persistent_release relinquishes that root. Once no scope, persistent root or active call roots the value, the mock collector invalidates the slot and advances its generation. Stale use returns StaleHandle.

This deterministic collector is only a lifecycle fixture. It does not select or model the production GC algorithm.

## M0 proof: Scoped borrowing, ownership and callbacks

ogma_context_call receives a pointer/length pair for the argument token array. The array is copied into a call frame; argument values and the callable are rooted for the duration of the callback. The callback args pointer is borrowed only until it returns. It must not retain that array pointer or a transient handle after return unless it creates a persistent root during the callback.

user_data remains host-owned. The host must keep it valid until callback unregistration and must arrange its own synchronization/lifetime. Unregistering invalidates the callback token; functions referring to it fail with StaleHandle.

The call path deliberately drops internal collection borrows before invoking user callback code. Nested ABI calls are allowed and have an explicit depth limit of 32 in this proof. Crossing the limit returns ReentrancyLimit; it is not silently converted to a JS exception. No Rust mutable borrow or heap registry lock is kept across callback execution.

The callback-backed mock function is a bridge fixture, not a JavaScript function implementation. It demonstrates the shape of a host → callable → registered Rust callback → host completion roundtrip. A real interpreter must later connect JS call evaluation to the same versioned host contract.

## M0 proof: Completion, errors and panic containment

Transport/ABI failures are represented by OgmaStatus, a transparent uint32_t status code. Script completion is represented separately by OgmaCompletion:

| Kind | Meaning |
|---|---|
| Normal | Successful completion with an optional value handle |
| Throw | JS-style thrown completion with a required value handle |
| Return | Return completion |
| Break | Break completion |
| Continue | Continue completion |

A callback can return Ok with a Throw completion; the ABI call itself succeeds and the caller inspects the completion kind. A host callback/transport failure returns a non-OK status. Invalid completion tags, reserved bits or stale completion handles are rejected.

The Rust callback function pointer uses the C-unwind ABI so a Rust panic can be caught by catch_unwind at the enclosing ABI boundary. A caught panic becomes OgmaStatus::PANIC; it never becomes an unwind across the exported C ABI. C callbacks must return normally and must not throw across this boundary. The C header describes the same pointer representation; a C implementation must return a status normally and must never attempt language-level unwinding through Ogma. A compiled C11 consumer smoke test exercises the header, fixed struct layouts, negotiation, lifecycle, root promotion, callback invocation and stale-handle failure against the shared library. The proof uses the unwind panic strategy; panic-abort builds cannot provide this containment guarantee and are not a supported configuration for this proof.

## M0 proof: Reproducible cost measurements

The standalone runner compares four paths:

1. primitive f64 addition without a Runtime handle;
2. checked handle → f64 conversion;
3. bulk read and conversion of 64 handles in one call;
4. host call through a mock callable and registered callback roundtrip.

For each path it performs configured warmups and repeated samples, then reports min/median/p95/p99/max nanoseconds per call and calls/second at the median. Percentiles use the nearest-rank method over per-sample mean latency; the runner requires at least 101 measurement samples so p95 and p99 are not both collapsed to the maximum in the default proof. The report also records source revision, exact tested revision, rustc version, OS, architecture, build profile, sample count and workload size. The CI job writes and uploads the JSON report.

These paths are not interchangeable workloads: scalar and bulk results must be interpreted with items_per_call, and the roundtrip is a callback bridge proof rather than JS execution. There is no machine-independent performance threshold. Measurements do not establish production interpreter throughput, Rust allocator/GC cost, physical register pressure, or AOT/native-call performance.

## M0 proof: Acceptance evidence map

| OGM-19 criterion | Proof location |
|---|---|
| Versioning and compatibility policy | This document; ogma_abi_negotiate; version-negotiation tests |
| No internal layouts or raw JS object pointers | OgmaHandle/opaque token definitions; C header; boundary documentation |
| Generational handle and roots lifecycle | Arena/value generation implementation; scope/persistent/collection tests |
| Panic containment and completion mapping | guarded; C-unwind callback; panic, Throw and invalid-completion tests |
| Thread affinity and independent runtimes | OgmaRuntime owner thread and !Send + !Sync; cross-runtime and wrong-thread tests |
| Bidirectional callback and ownership/error paths | callback registration, mock function dispatch, persistent promotion, unregister and reentrancy tests |
| Reproducible primitive/handle/bulk/roundtrip measurements | src/bin/benchmark.rs; CI JSON artifact |

## Production M1 embedding boundary (OGM-47)

The synchronous production embedding path is provided by the `ogma-embedding`
crate and uses the actual verifier, register-bytecode interpreter and Runtime
heap. The M0 benchmark/mock projects remain independent contract evidence and
are not used as the execution backend.

- `Engine` validates the resource policy and creates independent owner-thread
  `Runtime` instances. Each Runtime owns one production Heap/GC and is neither
  `Send` nor `Sync`. A `Context` exclusively borrows its Runtime, loads
  verifier-accepted OGMB artifacts, lists their stable function IDs/names with
  `Context::functions()`, executes a selected function by its canonical OGMB
  ID and is dropped before the Runtime can be reused or destroyed.
- The public Rust API exposes opaque `Value` values, explicit
  generation-checked `PersistentHandle` promotion/release, a strict-LIFO RAII
  `RootScope`, explicit collection and heap accounting. Heap cells, GC
  references, object layouts and interpreter frames are not exposed.
- ABI negotiation uses the fixed 24-byte ABI-v1 `OgmaAbiVersion` record.
  Consumers negotiate required major/minor and feature bits. The production
  C callback contract reuses the canonical opaque records:
  `OgmaContextHandle`, `OgmaHandle`, `OgmaRootScopeHandle`,
  `OgmaPersistentHandle` and `OgmaCallbackHandle` are 40 bytes;
  `OgmaCompletion` is 48 bytes; the host descriptor is 216 bytes on the
  supported 64-bit target; and `OgmaHostFunctionSlot` is 24 bytes.
- One typed host registry backs Rust and C callbacks. It resolves stable ID
  and name to generation-checked slots, validates ABI version, exact descriptor
  size, inline UTF-8 name, signature/signature ID, reserved fields, effects
  and capability requirements, then snapshots the callback before invoking
  user code. The registry also verifies the active HostCallContext belongs to
  the same Runtime heap; a detached/cloned registry cannot dispatch into a
  different Runtime. Unregistration returns `Busy` while dispatch is active.
- C callbacks receive callback-scoped opaque handles rooted in the actual
  Runtime. Handles are released after callback completion and become stale.
  Exported helpers provide checked Number/Boolean reads and writes, checked
  `i32` conversion and bounded bulk Number conversion. Fixed-signature
  `(f64, f64) -> f64` and `(OgmaHandle, OgmaHandle) -> f64` thunks are eligible
  only when descriptor signature, signature ID, argument types and declared
  effects allow the fast path; a generic callback is always required as the
  fallback.
- Rust callbacks receive `HostCallContext`, not a `Heap` reference. The
  callback surface is limited to string creation, explicit collection,
  generation-checked opaque root retention/resolution/release and nested
  execution. Heap cells, GC registries and Runtime internals remain private.
  Nested execution reuses the same Heap, root state, cancellation/deadline,
  instruction fuel, stack quota and call-depth accounting. It does not create
  another Runtime. Registry borrows are released before user callbacks run.
  Rust and C-unwind callback panics are caught and converted to interpreter
  boundary errors rather than being unwound through an exported C ABI function.
  C callback transport failures and malformed completion records remain distinct
  from capability denial and are returned as explicit interpreter boundary errors.
- `Context::create_host_function(slot)` exposes a registered Rust or C callback
  as a GC-managed JavaScript Function value and returns a persistent host root.
  The Function stores only an opaque HostFunctionToken (registry identity,
  slot index/generation and ABI version), never a callback pointer. Ordinary
  JavaScript Call instructions dispatch directly through that token; the
  registry revalidates the token, Runtime heap and capability mask on every
  call. Unregistration invalidates all previously created Function values.
  Invoking a stale or foreign Function produces a JavaScript ReferenceError
  completion; a stale callback already queued as a PromiseJob rejects its child
  Promise and does not abort the host pump or dispatch into a recycled slot.
  Host callbacks receive the original JavaScript receiver through
  HostCallContext::this_value().
- `EngineConfig` validates heap quota, maximum single allocation, estimated
  active VM stack bytes, instruction fuel, call depth, interrupt polling
  interval and pending-job capacity before Runtime creation. The interpreter
  enforces the estimated frame/register-stack quota, call depth and shared
  instruction/cancellation/deadline policy. `max_stack_bytes` is an explicit
  estimate of active frame structures, register windows and local-binding
  tracking; it is not a claim about process RSS or allocator capacity.

The M1 interpreter provides a bounded Runtime-owned PromiseJobs FIFO with
explicit admission, pumping, cancellation, pause/resume and shutdown. OGM-48
implemented queue admission and dispatch using the existing EngineConfig
resource policy; the async Future/Waker bridge remains outside M1.

The public C declarations are kept in
`crates/ogma-embedding/include/ogma_embedding_abi.h`. The Rust consumer
integration tests compile JavaScript to OGMB, discover stable entry IDs from
the loaded module metadata, create and drop real Runtime/Context values,
execute the production interpreter, invoke Rust/C host callbacks, preserve
Return/Throw completion kind, force GC and verify handle invalidation.

## Export metadata (OGM-55)

The OGM-55 `OgmaExport` derive and `ogma_export` attribute macros emit immutable Rust export descriptors. This metadata schema is separately versioned as export-metadata ABI **1.0**; it does not extend or alter the fixed 24-byte Runtime `OgmaAbiVersion` record or the canonical C host-function descriptor.

A function descriptor carries a deterministic non-zero function ID, Rust symbol path, export name, signature hash and canonical signature, ordered parameter/result type categories, receiver model, minimum Runtime ABI version, required capability mask and declared effects. Default function IDs and type IDs use stable FNV-1a over the fully qualified Rust symbol path; the separate signature ID hashes the canonical signature. Consumers can supply explicit non-zero symbol IDs when identity must survive a Rust symbol rename. Duplicate IDs/names are rejected by the existing host registry.

A generated function descriptor is registered explicitly with `Context::register_export`. Registration validates metadata major/minor, Runtime ABI major/minor, signature fingerprint, function ID, name, argument/type metadata and supported effect mask before projecting only function ID, name, required capabilities and effects into the existing `HostFunctionRegistry`. The callback is still supplied by the consumer. Capability checks remain in the same production dispatch path and are enforced on each invocation. The macro never creates an implicit callback, changes ownership, or bypasses capability registration.

Public structs and enums can derive `OgmaExport`. Their descriptors list source-level field/variant names and supported scalar type categories only. `Context::register_exported_type` retains the immutable descriptor in a Context-scoped metadata catalogue; it does not allocate a Runtime value or reveal Rust layout. Re-registering the same static descriptor is idempotent; conflicting names/IDs fail.

The initial compile-time profile accepts `bool`, signed/unsigned fixed-width integers through 64 bits, `f32`, `f64`, owned `String`, and elided shared `&str` inputs. Unit is accepted only as a return type. Exported structs require public fields. Generic items, explicit lifetimes, borrowed return values, raw pointers, arbitrary references, containers, `Option`, `Result`, async/unsafe/extern/variadic functions, by-value receivers and suspending effects are rejected with compiler diagnostics. The complete Rust-to-JavaScript conversion matrix and scoped host handles belong to OGM-57; TypeScript declarations and generated registration wrappers belong to OGM-56.

The export descriptors contain no `JsValue`, Heap cell, GC reference, VM frame, Runtime pointer or Rust object layout. They are descriptive metadata, not a binary-safe FFI struct and not a promise that every accepted Rust type already has a runtime conversion wrapper.

## OGM-47 explicit exclusions

OGM-47 does not add native AOT entry points, the HostExecutionScope-vs-mutex
performance experiment, buffer leases/zero-copy, FrameSnapshot/batch CGE APIs,
the async Future/Waker bridge, bindgen or TypeScript declarations. The
PromiseJobs queue and host pump are OGM-48. M2/M3 provider selection, generated
Rust modules and native AOT remain separate architecture milestones.

## Production ABI 1.1 — native shadow-root frames (OGM-65)

The production embedding ABI now advertises **1.1.0** and the optional `FEATURE_NATIVE_ROOT_FRAMES` bit. ABI 1.0 consumers remain compatible when they do not require this feature. Existing ABI-v1 record layouts and existing function signatures are unchanged; the feature adds new symbols and new versioned records only.

The native-root protocol version is independently identified as `NATIVE_ROOT_PROTOCOL_VERSION == 1`. A live-slot map describes boxed SSA values; a published value may be an immediate primitive or a managed reference, and the collector traces only managed references. Its C records are:

- `OgmaNativeFrameHandle`: a 40-byte opaque, generation-checked, callback-scoped frame token.
- `OgmaNativeFrameDescriptorV1`: fixed-size/version fields, stable function ID, root-slot count and pointer/length to immutable safepoint records.
- `OgmaNativeSafepointMapV1`: fixed-size/version fields, safepoint ID and pointer/length to sorted live slot indexes.
- `OgmaNativeRootSlotV1`: slot index plus an opaque 40-byte callback value handle. It is not a pointer to a managed object or a Rust `Value`.

`ogma_native_frame_enter` deep-copies and validates the descriptor, validates the entry map and callback-scoped handles against the active Runtime, then registers the frame. `ogma_native_frame_safepoint` validates the supplied slot set against the registered descriptor and replaces the published live-value slots before allowing collection. A slot may carry an immediate primitive or a managed value; only the latter contributes a tracing root. Passing `OGMA_NATIVE_SAFEPOINT_COLLECT` requests an immediate collection using that map. `ogma_native_frame_leave` requires the top frame and releases it exactly once. `ogma_native_frame_retain_root` can create a callback-scoped opaque handle for any currently published boxed value in a live slot, including immediate primitives and managed references; only managed references contribute tracing roots. `ogma_context_release_value` relinquishes a callback-local handle after it has been transferred into a native slot. `ogma_context_create_object` creates a managed object through the same active `HostCallContext`.

The C header contains fixed layout assertions for these new records on the supported 64-bit ABI. Native callbacks must pass the addresses of the context and frame records to the new pointer-based helpers. Descriptors are copied at registration; their source arrays need remain valid only for the call. Safepoint input arrays must remain valid for the helper call. Each root-slot handle must be a valid callback-scoped value; it may denote an immediate primitive or a managed reference. Slot indexes must exactly equal the descriptor's live-slot map, and the Heap traces only values that carry managed references.

Every active callback has a native-frame stack. The embedding guard unregisters frames in reverse order on callback return, transport error or Rust unwind, then releases callback-scoped value handles. Rust panic is caught at the existing C-unwind boundary; it must not unwind through a C caller. Native frames are synchronous activations and must not cross a suspension boundary.

The generated-object evidence for this additive feature is described in the OGM-65 section of `native-runtime-boundary-contract.md`. That proof executes a backend-emitted helper-call object against the real embedding Runtime on `x86_64-unknown-linux-gnu`. It does not establish general Core IR managed-value liveness or production backend selection.

## Production ABI 1.2 — reentrant native/interpreter calls (OGM-66)

The production embedding ABI now advertises **1.2.0** and the optional
`FEATURE_EXECUTION_CALLS` bit. ABI 1.0/1.1 consumers remain compatible when
they do not require the new feature. No existing ABI-v1 record was extended or
reinterpreted. The new `OgmaExecutionCompletionV1` is a separate fixed 56-byte
record; the C header asserts its layout.

`ogma_context_get_this_value` returns the receiver of the active host callback
as a callback-scoped `OgmaHandle`. `ogma_context_call` invokes a
generation-checked JavaScript Function handle from that callback, with an
explicit receiver and a bounded pointer/length argument array. It reuses the
active Runtime heap, verified module ownership, host registry, instruction
budget, cancellation/deadline, call-depth ceiling and stack quota. It is
owner-thread-only and valid only during the active callback; it does not create
another Runtime or extend any handle lifetime.

The output `OgmaExecutionCompletionV1` has three tags: Return, Throw and
Interrupted. Interrupted carries one of FuelExhausted, Cancelled or
DeadlineExceeded. A JavaScript Throw is returned with `OGMA_STATUS_OK`; it is
not an ABI transport failure. Interruption preserves the shared fuel,
cancellation and deadline reason. When a C host callback adapts an Interrupted
nested call to its older Return/Throw-only `OgmaCompletion`, it returns a
callback-scoped neutral value; the active VM then polls the shared execution
state and propagates the original Interrupted completion. It must not map
ordinary cancellation/deadline to reentrancy or callback transport errors.
Malformed pointers, stale/foreign handles, wrong value kinds, unavailable
re-entry, callback transport failures and caught Rust panics remain non-OK
`OgmaStatus` values. Callback-scoped Return
and Throw handles must be copied to a persistent root or a published native
shadow-root slot before another operation that may allocate or collect.

Re-entry is explicit, not implicit. A registered callback can call
`HostCallContext::call_function` / `ogma_context_call` only when its
descriptor declares `EFFECT_MAY_REENTER`. For the C descriptor this effect is
defined only from ABI minor 2 onward; registering it on an ABI 1.0/1.1
descriptor is rejected so an older consumer cannot reinterpret a formerly
reserved bit. The existing host registry performs the same generation,
Runtime identity, capability and callback-lifecycle checks for both Rust and
C registrations. A cloned dispatcher shares that
registry and its module-owner table; it does not create a second source of
truth. The module owner is resolved for each JavaScript Function, so a closure
passed from another loaded module keeps its original code and lexical
environment. The receiver and arguments are rooted during the nested call.

The interpreter maintains a shared LIFO execution journal with Interpreter,
HostCallback and Native frame kinds. Interpreter frames retain their source
location and lexical environment identity. Host callback frames retain the
registered function identity/name and call-site source metadata. A native
frame is linked to the existing OGM-65 GC shadow-root frame and carries its
stable function ID and current source call site when available. On a Throw, the
journal is snapshotted before the throwing activation is removed; the snapshot
survives completion propagation and native-frame cleanup. Native frame teardown
removes both the GC root record and the mixed execution entry, including
reverse-order cleanup after callback error or Rust unwind.

This ABI is a backend-neutral boundary and does not select a production AOT
backend. It makes the interpreter/host transition executable from a C/Rust
native callback and lets generated native entries use the same execution
contract through the ABI 1.3 poll helper. OGM-70 adds the optional Debugger API
integration through ABI 1.4 without selecting a production backend; async
continuations and general Core IR lowering remain separately scoped. Native
frames must not cross suspension.


## Production ABI 1.3 — generated native execution polls (OGM-67)

The production embedding ABI advertises **1.3.0** and the optional
`FEATURE_NATIVE_EXECUTION_POLLS` capability. This additive minor revision does
not extend or reinterpret any existing ABI record. ABI 1.0, 1.1 and 1.2
consumers remain compatible when they do not request the new feature.

The new `ogma_native_frame_poll` helper publishes the exact root map for the
active native frame and accounts completed compiler-defined work units against
the same `ExecutionState` used by interpreter dispatch and re-entrant calls.
It then checks the invocation's cancellation token and monotonic deadline and
returns one of NONE, FUEL_EXHAUSTED, CANCELLED or DEADLINE_EXCEEDED through a
separate output value; `OgmaStatus` remains reserved for ABI transport and
validation failures. The helper validates the active owner-thread Context,
top-of-stack native frame, safepoint identity, exact root-slot set and
boolean continuation flag. A work chunk larger than
`EngineConfig::interrupt_poll_interval` is rejected before it changes fuel or
work counters.

Native work units are defined by the verified Core IR accounting contract,
not physical CPU instructions or elapsed time. A backend charges each
completed canonical work unit before continuing. It must poll at function
entry, every loop back-edge, and at operations/edges that require an interrupt
or safepoint. The same poll interval is a hard maximum on compiler-reported
work per chunk; when a chunk of at most B units is charged after at least
one unit remains, fuel overshoot is at most B - 1 units. When
exactly the remaining fuel is consumed at a terminal return, the Runtime does
not report exhaustion unless more work would continue. Cancellation and
deadline expiry take precedence when observed at the same poll as fuel
exhaustion.

The interruption reason is latched in the shared invocation state. This is
necessary because the existing C callback completion record carries only
Return/Throw: when an older callback adapter returns its neutral callback
value after the native poll observed interruption, the interpreter's next
ordinary poll still observes the original interruption. Native frame/root
teardown remains reverse-order and is performed on normal completion,
interruption, callback error and unwind.

The OGM-67 generated-object evidence uses the existing Core IR verifier,
native lowering and GC liveness plan. It emits a bounded Number/F64 loop
through Cranelift and LLVM candidate emitters, imports the ABI 1.3 poll helper,
and carries the exact (empty) root maps for that fixture. It validates both
the object metadata/relocations and execution against the real
Engine → Runtime → Context path, including mixed interpreter/native fuel,
fuel exhaustion, cancellation, deadline expiry, frame cleanup and polling
overhead measurement. This bounded candidate proof does not select a
production AOT backend or establish general lowering of arbitrary Core IR.


## Production ABI 1.4 — native Debugger safe-point polling (OGM-70)

The embedding ABI advertises 1.4.0 and the optional
FEATURE_NATIVE_DEBUGGER_POLLS bit only in Debug/Development configurations
(debug_assertions) or when the embedding host explicitly enables the debugger
feature. The default Release feature set does not advertise the bit. This is
additive: the ABI 1.3 ogma_native_frame_poll remains the budget/cancellation-
only path and all existing ABI records retain their layouts.

The new ogma_native_frame_debug_poll helper accepts the same exact OGM-65
frame/safepoint root set and OGM-67 completed-work accounting, plus a
function-relative native code offset. It validates the active Context and top
native frame, publishes the exact GC root map, charges the shared execution
budget and checks cancellation/deadline before servicing Debugger commands.
A pending interruption is returned to the native caller and does not enter
the blocking debugger wait. Otherwise, the helper reaches the active
DebuggerSession at the published safe point; the session validates the
(function_id, safepoint_id, native_offset) tuple and compares the sorted
NativeDebugSafepoint.expected_live_slots mirror with the exact active OGM-65
Heap descriptor before resolving a source location or pausing. The Heap
descriptor remains authoritative; a mirror mismatch fails closed and leaves
the published root map and execution frame unchanged. Resume/step/detach
commands are serialized on the Runtime owner thread. Native code must not
call this helper before publishing roots or from a location that is not a
declared safe point.

Native metadata is registered before debugged execution. It is bound to the
OGM-65 function identity and carries OGM-69 source identity/digest, verified
function-relative source ranges, code-generation identity, root-slot bindings,
the exact native offsets corresponding to root safepoint IDs and a sorted
expected-live-slot mirror for each corresponding OGM-65 map. The mirror is
checked against the Heap descriptor at every debugger poll; it is not a second
root authority. Ranges are validated as ordered, non-overlapping and
half-open. The Debugger never invents a machine-code offset or maps a source
breakpoint to a nearby range.

Native local inspection is descriptor-only and reads only a root slot named
by the active safepoint's exact OGM-65 map. The corresponding metadata mirror
must contain that slot and must match the Heap descriptor at the last debugger
poll. Values without a valid location or currently live root slot are
reported unavailable. The root-mapped-locals capability is not advertised
merely because a frame reserves a slot. The Rust execution-frame bridge also
rejects a supplied native function ID that differs from the function identity
on its OGM-65 frame token, before changing the shared execution journal.
Lexical scope trees,
inline-frame reconstruction, tail-call frames and native unwind/exception
metadata are not inferred from the presence of DWARF line tables.

The capability matrix is declared per backend/target. The current OGM-69
Cranelift candidate exposes function-relative ranges on its verified
x86_64-unknown-linux-gnu proof target. The current LLVM candidate's source
ranges have unresolved offsets and rely on relocated DWARF; until a DWARF
address resolver is integrated, LLVM may expose native pause at declared
safepoints but must report native source breakpoints and source stepping as
unsupported. Neither candidate is a selected production backend: OGM-62
remains NO-GO for production backend selection. No Windows, macOS or ARM64
native-AOT support is implied.

The DAP adapter exposes the backend/target matrix through the explicit
ogma/nativeCapabilities request. It does not add capabilities to DAP
initialize by guessing from the backend name. Live IDE-client acceptance,
including VS Code, remains OGM-80; this engineering change is validated
through contract, integration and protocol tests, not claimed as manual IDE
acceptance.


## Production ABI 1.5 - callback-scoped named-property reads (OGM-52)

The production embedding ABI advertises **1.5.0** and the optional
FEATURE_PROPERTY_READS bit. ABI 1.4 clients remain compatible when they do
not require this feature. The revision adds the ogma_context_get_property
symbol only; it does not change an existing C record layout, calling
convention, opaque-handle representation or completion record.

The helper is valid only during the active owner-thread host callback and
requires the active Runtime and Context, a callback-scoped opaque object handle,
an explicit UTF-8 byte pointer/length pair and writable output handle storage.
The key is bounded to MAX_C_PROPERTY_KEY_BYTES (4096 bytes), validated as
UTF-8, and interned by the existing Runtime. The property read is delegated to
HostCallContext::read_property and the shared Heap, preserving the Runtime's
ordinary own/inherited data-property and prototype-chain lookup. The helper
returns a new callback-scoped OgmaHandle; it does not expose an object layout,
property cell, atom index or raw managed pointer.

This is not a general property-access ABI. The current M1 object model does not
implement accessors, Proxy traps or primitive boxing, and the helper does not
claim them. Native lowering currently selects only a verified static
js.get_property whose receiver is independently proven as ObjectRef,
ArrayRef or FunctionRef, whose key is a build-time UTF-8 string within the
ABI bound, and whose canonical Core IR effects/exception continuation are
preserved. Dynamic keys, primitive/unproven receivers, js.get_element and
unsupported object semantics remain on the portable Runtime path. Native code
must publish the returned handle into the exact post-operation shadow-root map
before another GC-capable operation and release the callback-scoped handle
when ownership is transferred to the frame/result boundary.

The capability is independently negotiated through FEATURE_PROPERTY_READS;
a consumer requiring it must not silently fall back to assuming the symbol
exists on an ABI 1.4 Runtime.

## Production ABI 1.6 - callback-scoped named-property writes (OGM-52)

The production embedding ABI advertises **1.6.0** and the optional
FEATURE_PROPERTY_WRITES bit. ABI 1.5 clients remain compatible when they do
not require this feature. The additive revision introduces
ogma_context_set_property without changing any existing record layout,
calling convention or completion structure.

The helper resolves both the receiver and assigned value from the active
owner-thread callback's opaque handle registry, validates a bounded UTF-8
static key, and delegates the write to HostCallContext::write_property and
the shared Heap. Both callback-scoped handles remain borrowed and valid for
the duration of the helper call. The setter never exposes raw managed
pointers, object layouts, shape IDs or property storage to native code.

Native lowering may select only a verified js.set_property with a static
UTF-8 key, a receiver proven as ObjectRef/ArrayRef/FunctionRef, and a boxed
assigned value/result. Its before-operation shadow-root map must retain
both values; the result map must retain the assigned value returned by the
Core IR operation. Dynamic keys, unproven/primitive receivers, computed
element writes, local exception edges, suspension and object semantics not
implemented by the current Runtime remain portable.

The helper preserves the current Runtime's write behavior and error path;
it does not claim support for accessors or Proxy traps that the object model
does not implement. FEATURE_PROPERTY_WRITES is independently negotiated;
consumers must require it before using the new symbol.


## Production ABI 1.7 - native-to-interpreter constructor calls (OGM-66)

The embedding ABI advertises 1.7.0 and the optional
FEATURE_EXECUTION_CONSTRUCTS bit. Existing ABI-v1 records are unchanged.
ABI 1.6 consumers remain compatible when they do not require this capability.

ogma_context_construct is valid only during an active C host callback. It
accepts a callback-scoped Function handle and a bounded argument array, and
returns OgmaExecutionCompletionV1 with the same Return, Throw and Interrupted
tags as ogma_context_call. A Throw is a JavaScript completion with
OGMA_STATUS_OK, not a transport error. Interruption preserves the shared
fuel/cancellation/deadline reason.

Construction uses the Runtime FunctionKind and binding metadata. Bound Ordinary
JavaScript functions and registered host functions are constructable in the
current Runtime model; Arrow and unbound Function values are rejected. This
entrypoint uses the constructor itself as newTarget and does not expose a
distinct Reflect.construct newTarget argument. The Runtime reads the
constructor prototype property, creates the instance, roots it for the
entire nested call, binds it as this, and applies the object/function return
override rule. A primitive return leaves the allocated instance as the
completion value. The root is released on normal, Throw, Interrupted, error
and unwind paths. The nested execution shares the active module registry,
Heap, host registry, instruction fuel, cancellation/deadline, call-depth and
stack limits.

Native callers must keep the constructor and arguments in their exact live
shadow-root map across the call and publish any returned managed value before
another allocation or collection. The new feature is optional; the original
call API and all ABI 1.0-1.6 feature bits retain their existing meanings.

This adds an executable Runtime/embedding transition; it does not claim that
Core IR js.construct is lowered to native machine code. The bounded
OGM66R03 generated-object proof still lowers js.call only. js.construct
remains portable fallback until the Core IR lowering and emitted root maps are
verified on each target backend.
