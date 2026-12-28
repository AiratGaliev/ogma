# Native Runtime boundary, roots and safepoints — OGM-27 M0 proof

## Authority and scope

This document records the OGM-27 M0 prototype in `benchmarks/native-runtime-boundary/`. The authoritative requirements remain the Ogma architecture specification, especially sections 0.4, 7.3 and 9.5. The Core IR v1 contract and Rust ABI v1 proof remain independent upstream contracts; this document composes them and does not redefine either one.

The repository is still in M0. It has no production JavaScript Runtime, interpreter, AOT compiler, object model or runtime heap. The prototype is a Rust model of the boundary rules. It proves root-map validation, root-provider enumeration, frame lifecycle, explicit completion propagation and deterministic interrupt accounting; it does not execute JavaScript or machine code.

## Decisions for the M0 boundary

### 1. Common root protocol

Use one logical root protocol for interpreter and native execution, with backend-specific representations:

- **Interpreter frames** enumerate managed references in live VM locals/registers, operand storage and closure environments. Enumeration is explicit; the collector must not conservatively scan arbitrary Rust stack memory.
- **Native frames** publish a precise shadow/root frame at each GC-capable safepoint. The frame descriptor identifies its slot layout and maps each safepoint ID to the exact slots holding live GC-managed references at that point. The prototype validates map uniqueness, bounds, managed-value type and equality with an independent expected-live-slot set.
- **Persistent host handles** remain an independent external root provider. Releasing a handle removes the root and invalidates its generation-checked token.
- **Temporary root scopes** remain explicit and LIFO, as specified by the ABI/embedding proof.

The internal `GcRef`/object identity is not the same thing as the external `HostHandle`. Generated code must not route ordinary heap accesses through the host-handle registry. The M0 GC comparison recommends non-moving tracing mark-sweep as the next integration candidate, so this prototype does not implement relocation or pointer rewriting.

A native frame is pushed before the function body begins and is popped only when the activation returns. At entry and every later safepoint, the active map must be published before any operation that may collect or re-enter script code. Nested native frames form a strict LIFO chain. A safepoint without a valid map is a runtime contract violation, not permission to guess roots.

For a production AOT backend, either stack maps or explicit shadow/root frames may implement this contract. The choice is backend-specific; the invariant is not. A stack-map encoder must describe register spills and stack slots after register allocation, while a shadow-frame lowering must keep every live managed reference in a registered root slot. It is invalid to publish maps from pre-register-allocation liveness and assume they still describe final machine code.

### 2. Core IR effects and safepoint placement

The Core IR effect model is the semantic source for placement and validation:

- `may_allocate` / `may_gc`: every live managed reference crossing the operation must be in the active root map before the runtime helper can collect.
- `may_call_host` / `may_reenter`: publish the caller frame and preserve its source, lexical/closure and completion state before control leaves generated code. Do not retain an unsafe mutable borrow of Runtime/heap state across user or host callbacks.
- `may_throw`: preserve the pending completion and its managed value as a root until the caller consumes it or transfers it to another activation.
- `may_suspend`: use an explicit continuation/root representation in the future async contract; a native stack frame alone cannot be assumed to remain live across suspension.

At minimum, instrument function entry, every loop back-edge, allocation boundaries and call/host-callback boundaries. A safepoint is a published state at which GC and re-entry are permitted; a budget poll is an interrupt check. They may share a location, but they are separate obligations: a budget poll does not automatically prove the root map is correct.

The prototype represents native root maps by `SafepointId → slot indexes` and rejects unknown safepoints, duplicate slots/IDs, out-of-range slots, non-managed mapped values and a mismatch between the declared map and the expected live references. This is a contract fixture, not a real compiler stack-map encoder.

### 3. Native ↔ interpreter and host callback transitions

All execution backends use one activation/completion model:

- Activation records retain execution kind, function identity, source location and closure context.
- Native → interpreter calls push an interpreter activation without discarding the native caller.
- Interpreter → host callback calls push a callback activation; callback re-entry into the interpreter pushes another interpreter activation with its own closure/source context.
- Returns unwind activations in strict LIFO order. The caller's activation remains available until the callee's completion is consumed.
- Script completions are explicit values: `Normal`, `Return`, `Break`, `Continue` and `Throw`. A `Throw` is not an ABI transport failure. Transport failures remain ABI status values.
- The completion payload is kept rooted while crossing a boundary. A nested callee publishes its completion into the caller activation's pending-completion root before returning. The caller either propagates that same completion or consumes it, transferring a managed value into its own live roots before further execution. On `Throw`, the prototype snapshots the active activation chain (execution kind, function, source location and closure context) before the throwing frame is removed; the snapshot travels with the completion through pending/consumed records and is preserved when the caller rethrows it. At the outermost boundary, both the returned completion and its captured trace remain available through the host-completion record until the host first promotes a managed value to a persistent handle and only then releases that temporary execution root. The modeled source location is an activation location, not a compiler/source-map-accurate throw-site location. The prototype checks that the supplied persistent handle resolves to the same managed reference before it releases the host-completion root; a missing, stale or mismatched handle leaves the execution root intact.

The existing Rust ABI v1 proof defines opaque handles, callback lifetime, reentrancy and completion-vs-status separation. This prototype composes those rules; it does not add fields to or change the v1 public ABI. Rust panic/unwind must never cross the external ABI. The ABI boundary remains responsible for panic containment; script exceptions use explicit completions.

### 4. Budget and cancellation contract

A single logical execution budget and cancellation token follow an execution across interpreter, AOT helpers, nested script calls and host callbacks. Backend-local instruction counters must not reset the budget when execution changes backend.

The proof uses deterministic **work units**, not wall-clock time. Each uninterrupted region records work and must reach a poll before exceeding its configured maximum poll window. The next poll checks cancellation first, then compares accumulated work with the budget. If a poll interval is bounded by `B` units, budget overshoot is at most `B` units. The default values are policy inputs, not universal timing guarantees.

Required poll locations:

| Location | Required behaviour |
|---|---|
| Function entry | Check cancellation/budget before executing the body |
| Loop back-edge | Check on every taken back-edge, including optimized loops |
| Allocation boundary | Check before an allocation/helper that can allocate or trigger GC |
| Call boundary | Check before and after native, interpreter or host calls; preserve the active frame map |
| Long-operation chunk | Check after each bounded unit of RegExp/JSON/string work |
| Comparator callback boundary | Check before and after every comparator call; managed comparator code polls internally |

Cancellation is cooperative. No poll can interrupt arbitrary native instructions between polls or forcibly preempt a blocking native host callback. Wall-clock deadlines may be layered on top of these deterministic checks, but they do not replace a documented work bound or a safe interruption point.

### 5. Long-running built-ins

The prototype exposes an explicit per-built-in strategy:

| Operation | Interrupt strategy | Required bound / caveat |
|---|---|---|
| RegExp | Cooperative engine-step chunks | Poll at most every 64 abstract matching/backtracking steps in the proof policy. A production regexp VM must instrument all potentially unbounded loops, including backtracking; if an engine path cannot poll, apply an explicit input/step cap or do not expose it in a bounded profile. |
| `Array.prototype.sort` with comparator | Poll before and after every comparator call | Managed JS comparators share the execution budget and poll in their own interpreter/AOT loops. A native host comparator is trusted cooperative code and cannot be forcibly preempted by this in-process contract. |
| JSON parse/stringify | Cooperative parser/writer chunks | Poll at most every 256 abstract input/output units and at bounded nesting/element boundaries; enforce separate depth/size limits. |
| String processing | Cooperative scan/copy/search chunks | Poll at most every 256 abstract code-unit/work units; chunk boundaries must preserve UTF-16 semantics and not expose partially committed mutations. |

The effective chunk size in the proof is the smaller of the built-in policy limit and the active execution meter's `max_unpolled_work`, so a stricter per-execution window cannot be exceeded by a built-in's default chunk. These numbers are initial deterministic prototype limits, not measured production latency or permanent ECMAScript semantics. Every concrete implementation must select and test its own safe chunk size. Operations that cannot be interrupted safely must either impose a documented maximum input/work bound or be unavailable in a constrained profile; they must never silently be described as bounded.

### 6. Security boundary

**AOT quotas and capability checks are not a process or memory sandbox.** Native AOT code runs in the address space of the Rust host process. Budget polls constrain only generated code and runtime/helper paths that cooperate with the contract. Capability checks constrain access through controlled Ogma host APIs; neither mechanism prevents arbitrary native instructions, memory corruption, a compiler defect or a blocking/untrusted native callback.

Untrusted native code requires a separate OS process or WASM isolation boundary with independently enforced memory, CPU and capability limits. Do not claim that verifier checks, AOT quotas, root maps or safepoints make arbitrary machine code safe to execute in-process.

## Prototype layout and reproduction

`benchmarks/native-runtime-boundary/` is a dependency-free standalone Rust crate. It contains:

- a small non-moving mark/sweep heap to exercise the shared root inventory;
- interpreter frame/closure roots, precise native shadow-frame maps and persistent host handles;
- generation/lifecycle checks and LIFO frame rules;
- activation-stack transitions and explicit completion propagation;
- a shared deterministic budget meter, cancellation token and long-operation policies.

With Rust 1.100.0:

```sh
cargo fmt --manifest-path benchmarks/native-runtime-boundary/Cargo.toml --all -- --check
cargo clippy --manifest-path benchmarks/native-runtime-boundary/Cargo.toml --all-targets --all-features --locked -- -D warnings
cargo test --manifest-path benchmarks/native-runtime-boundary/Cargo.toml --all-features --locked
```

The topic-PR CI job runs those focused commands. It does not run full Test262, full differential execution, browser/E2E acceptance or a production runtime test.

## OGM-27 acceptance evidence map

| Acceptance criterion | Prototype / document evidence |
|---|---|
| Native root representation and lifecycle | `FrameDescriptor`, per-safepoint maps, `NativeFrameStack`, validation and LIFO tests |
| GC sees interpreter/native/persistent roots | `RootProviders::collect`; combined-root and safepoint collection tests |
| Native ↔ interpreter transitions preserve completion/context/callbacks | `ActivationStack`, explicit `Completion`, nested host callback and closure/source-context tests |
| Poll locations and bounded overshoot | `PollSite`, shared `BudgetMeter`, max-window enforcement and overshoot test |
| Long built-ins have explicit interrupt policy | RegExp, comparator sort, JSON and string policy table; chunk/callback boundary tests |
| Adversarial cancellation/callback/exception/GC cases | Nested-callback cancellation, all completion variants including `Throw`, GC during a published native safepoint, malformed map and lifecycle tests |
| AOT is not a sandbox | Security boundary section above |

## Explicit limitations and next integration requirements

This proof does **not** establish:

- compiler-generated stack maps, physical register/spill correctness or a selected production AOT backend;
- an executable Ogma interpreter, JavaScript semantics, real Core IR ingestion or real native/interpreter calls;
- production GC integration, allocator behaviour, finalizer/weak-reference semantics or production pause/throughput;
- actual RegExp, sort, JSON or string implementations and their measured chunk costs;
- hard real-time deadlines, preemption of native host callbacks, OS process isolation or a sandbox;
- async continuation/suspension roots.

Those remain implementation/integration work for the appropriate later runtime/backend scope. This M0 result freezes the shared boundary invariants and a testable prototype only; it must not be reported as production Runtime/AOT completion.

## OGM-65 M1 Runtime integration — precise shadow-root frames

The production `ogma-runtime` Heap now implements the common native-root provider selected by the OGM-27 boundary contract. This is an additive integration: it uses the existing non-moving mark-sweep collector and does not add a second heap, collector, object identity or raw-pointer registry.

### Runtime contract v1

- `NativeFrameDescriptor` has a stable non-zero function ID, a fixed root-slot count and one or more unique safepoint IDs. Each map is a strictly increasing, duplicate-free set of in-range slot indexes. Descriptor size, slot count, safepoint count and aggregate map entries are bounded and charged to the Runtime heap budget.
- `enter_native_frame` validates every mapped `Value` against the owning Heap and its generation when it carries a managed reference; immediate primitive values are valid live boxed values and reserve their exact slot without creating a tracing root. A `NativeFrameToken` is owner-thread-only and heap-scoped.
- `publish_native_safepoint` validates the exact map and every managed reference before changing the frame's published values. Immediate values remain stored as full boxed `Value`s while their GC-only root slot is empty; managed references are stored both as the original boxed `Value` and as a generation-checked tracing root. The reserved value-slot, root-slot and live-slot storage is reused; the Heap-side publication does not allocate.
- Collection enumerates only the active map for each registered native frame and validates it against the frame's current published slot set. Missing or mismatched maps are errors, never a reason to conservatively scan the Rust stack.
- Nested frames are strict LIFO. `leave_native_frame` rejects an outer frame while an inner frame is active and releases the frame's charged metadata and shadow-root storage exactly once.
- `native_frame_snapshots`, `native_frame_root` and the Context root snapshot expose function/safepoint/slot identities and checked boxed Values for diagnostics, including immediate primitives; immediate values remain represented by their live slot but do not contribute tracing roots. They do not reveal heap addresses or GC-cell layouts.

The versioned C ABI adds the optional `NATIVE_ROOT_FRAMES` feature in ABI 1.1 and protocol version 1. `OgmaNativeFrameDescriptorV1` and `OgmaNativeSafepointMapV1` are copied and validated at entry. `OgmaNativeRootSlotV1` contains a slot index and a callback-scoped opaque `OgmaHandle`; it never contains a `GcRef` or object pointer. The exact map describes live boxed SSA values, so a slot may contain an immediate primitive or a managed value. The Runtime traces the value only when its tag carries a managed reference; immediate values stay valid in the map but do not contribute a GC root. Native code calls `ogma_native_frame_enter`, publishes a complete exact live-value slot set through `ogma_native_frame_safepoint` before collection/re-entry, and calls `ogma_native_frame_leave` on normal exit. The optional `OGMA_NATIVE_SAFEPOINT_COLLECT` flag forces the shared collector at that published state.

Callback teardown is guarded by the embedding Runtime. On normal return, callback error or Rust unwind, the active callback guard removes any still-registered native frames in reverse order before releasing callback-local handles. Explicit leave removes a frame from the guard's pending set, so it is not released twice. Script completion/status separation remains the existing ABI contract; a transport failure is not rewritten as a JavaScript Throw.

### Generated-object proof and current boundary

`benchmarks/backend-codegen/src/native_gc_codegen.rs` emits a real host-native object using both existing Cranelift and LLVM candidate APIs. Each object contains an exported native entry that calls the versioned Runtime frame helpers, an immutable `OGMGC01` metadata symbol with the precise maps used by that entry, and relocations to the exact native-root ABI functions.

The OGM-65 runner inspects object symbols/relocations, re-emits each object to check deterministic output, links it into a separately compiled Rust host, and executes it against the actual `Engine -> Runtime -> Context` embedding path. The linked Cranelift/LLVM proof currently emits two focused profiles: a one-block managed-object allocation profile and a four-block entry/left/right/join CFG profile. In the allocation profile, the incoming object is published in slot 0 before `ogma_context_create_object`; after the helper returns, the native frame publishes the exact two-slot map (input plus allocation result) before a forced collection. The result is then transferred to a callback-scoped handle before frame cleanup. In the CFG profile, the generated branch chooses either predecessor, carries the incoming managed reference through a predecessor-specific slot into the common join slot, and forces collection at each active entry/edge safepoint. Both branch outcomes are executed for each backend. The host also creates and releases an unrooted object, verifies reclamation at native safepoints, passes a closure-captured object through the callback, retains and inspects a published native root after forced collection, and exercises JavaScript Throw, callback transport-error and Rust-unwind cleanup while a native frame is active. The proof is intentionally limited to `x86_64-unknown-linux-gnu` and does not select a production backend.

The backend-neutral liveness analysis derives roots from verified Core IR definitions, instruction uses, normal CFG edges, block-parameter transfers and exceptional-handler edges. Unit tests also cover the separate one-block reference-copy plan, loop back-edge identity transfers, and exception-predecessor/handler root transfers. The linked CFG proof validates ten metadata maps and four exact source-to-destination transfers against the generated Cranelift/LLVM objects; it is still a constrained four-block emitter, not a general native emitter for arbitrary multi-block Core IR or a physical-register stack-map encoder.

The current proof does not establish native lowering for arbitrary closures/calls, local exception-handler routing, tail calls, async continuations or debugger pause/resume inside native code. OGM-66 now has one deliberately narrow Core IR call profile proved through the shared Runtime boundary; all other call shapes remain portable. The remaining paths require their corresponding native semantics/lowering work and subsequent debugger/JIT integration before full task acceptance can be claimed. A native stack frame must not be kept alive across suspension; a future suspension path must transfer its live references into explicit continuation roots.

### OGM-65 evidence map

| Contract | Current implementation/evidence |
|---|---|
| Shared collector sees registered native roots | `Heap::collect`, native root-provider scan and precise collection tests |
| Exact map validation and bounded metadata | `NativeFrameDescriptor::validate`, FFI deep-copy validation and aggregate limits |
| Enter/publish/leave and LIFO | `NativeFrameToken`, Heap lifecycle tests and versioned C ABI helpers |
| Error/unwind cleanup | `ActiveCContextGuard::drop` and linked host callback error/unwind scenarios |
| Generated backend metadata | Cranelift/LLVM object entry and `OGMGC01` data symbol |
| Real object link/runtime interaction | `ogma-ogm65-native-gc-link` and its linked Engine/Runtime/Context hosts |
| Debugger pause and general Core IR liveness | Not established by this proof; requires a later real debugger/AOT lowering integration |


## OGM-66 M1 Runtime integration — reentrant execution transitions

The production interpreter and embedding boundary now compose the shared
activation/completion contract with the OGM-65 Runtime shadow-root protocol.
This is an additive integration over the existing Heap, GC, verified OGMB
interpreter and HostFunctionRegistry; it does not add another Runtime, heap,
collector, callback registry or object identity.

- `HostCallContext::call_function` is the Rust callback entry into a JavaScript
  Function. `ogma_context_call` is the equivalent ABI 1.2 C/native entry. Both
  accept an explicit receiver and arguments and preserve the active module
  owner, closure environment, Heap, cancellation/deadline, instruction fuel,
  call-depth and stack quotas.
- `HostFunctionRegistry` resolves the module that owns a Function before
  dispatch. This supports closures passed between separately loaded modules
  without executing them through an unrelated active module. The shared
  registry clone is a dispatch handle over the same slots, generations,
  capabilities and module-owner set.
- Node-compatible builtin metadata remains in `ogma-node-compat`; it is not a
  host implementation and does not grant capabilities. OGM-66 adds no Node
  facade or alternate Node ABI. The Node adapters owned by OGM-101/96/98 must
  register through the same Context/HostFunctionRegistry descriptors and
  capability path; a callback that needs JS re-entry declares
  `EFFECT_MAY_REENTER` and uses `HostCallContext::call_function`. Those
  facade implementations and their package-level behavior remain separately
  scoped and are not claimed by this transition proof.
- Re-entry is gated by the registered descriptor's `EFFECT_MAY_REENTER`.
  The capability check and token validation remain in the existing dispatch
  path. A callback that attempts re-entry without the effect fails closed;
  an ordinary JavaScript Throw remains a script completion.
- `ogma_context_get_this_value` returns the active callback receiver as a
  callback-scoped opaque handle. `ogma_context_call` returns
  `OgmaExecutionCompletionV1`, a separate ABI 1.2 record for Return, Throw or
  Interrupted. Interruption reasons distinguish instruction fuel exhaustion,
  cancellation and deadline expiry. Existing ABI records retain their layout.
- The interpreter maintains one mixed LIFO journal for Interpreter,
  HostCallback and Native entries. Interpreter entries retain function/source
  metadata and lexical environment identity. Callback entries retain the
  registered function ID/name and source call site. Native entries are linked
  to their OGM-65 GC frame and retain the stable native function ID and source
  call site when available. A Throw snapshots this chain before unwinding and
  keeps the snapshot attached to the outer execution report.
- Explicit native leave and callback-guard cleanup remove both the GC frame
  and execution-journal entry. Callback teardown runs native cleanup in reverse
  order before callback handles are released. Nested interpreter calls return
  before a native frame can leave; suspension is not supported across this
  synchronous boundary.

The production regression tests compile JavaScript closures in one module,
pass them to a host callback in another module, preserve the receiver and
captured environment through a forced collection, and verify both Return and
Throw propagation through Interpreter → HostCallback → Native → Interpreter.
A separate Rust callback test exercises the same Function-call contract,
verifies Return and nested Throw propagation through
Interpreter → HostCallback → Interpreter, and checks that the parent
cancellation token interrupts a nested call. Negative cases prove that
`EFFECT_MAY_REENTER` is required for both callback types.

This is a runtime/ABI transition integration, not a general native backend
implementation. OGM-62 explicitly left production backend selection at NO-GO;
therefore these APIs do not claim that arbitrary Core IR functions are already
lowered to production AOT machine code. A bounded generated-object proof is wired into the existing OGM-65 Linux evidence runner. The fixture is parsed and verified as canonical Core IR, then a bounded `js.call` with a FunctionRef callee, one boxed `thisArg` and zero to six boxed explicit arguments, one synchronous block and a direct returned result is lowered to `NativeOperation::JsCall`. Both Cranelift and LLVM candidate emitters consume the same verified native plan and emit an OGM66R03 entry. Its arity-derived descriptor covers all live inputs and the call result; five exact maps cover entry, pre-call, post-call, function return and cleanup. The generated entry publishes only the arity-derived live input records on entry, forces collection before calling the public `ogma_context_call` ABI 1.2 adapter, then publishes the Return/Throw/Interrupted completion value into the precise result slot and forces another collection before teardown. The linked host verifies that a managed object result remains usable after this post-call collection, alongside immediate-number results. The linked object executes a captured closure with explicit receiver and nested Rust callback, an immediate-number argument/result case, a nested JavaScript Throw and cancellation propagated as Interrupted rather than a host transport error. The host validates descriptor metadata against Core IR liveness and verifies frames/roots are released after each path; object re-emission remains deterministic. This proof is bounded to `x86_64-unknown-linux-gnu`: arbitrary `js.call`, `js.construct`, `host.call`, closures as native entry functions and local handler routing remain portable fallback. It is generated candidate evidence, not general native codegen or production backend selection. Fast CI runs this linked proof for the OGM-52 M3 branch as well as the OGM-65/66/67/68 topic branches. OGM-67 adds the shared native/runtime-helper budget polling
contract below; debugger pause/resume, async continuation roots and general
handler routing remain separate work.

### OGM-66 evidence map

| Contract | Production implementation / evidence |
|---|---|
| Interpreter → native/host call | Ordinary JavaScript Function dispatch to the existing generation-checked Rust/C HostFunctionRegistry |
| Native callback → interpreter Function | `ogma_context_call` ABI 1.2 and `HostCallContext::call_function`; narrow verified Core IR `js.call` lowering and linked generated Cranelift/LLVM OGM-66 object proof |
| Receiver, arguments and closure ownership | Callback tests invoke a foreign-module closure with explicit `this`, arguments and captured lexical state |
| Shared heap roots and GC | Native Function/receiver published in OGM-65 shadow roots; forced collection before nested call |
| Return/Throw/Interrupted separation | ABI `OgmaExecutionCompletionV1`; generated native entry and C/Rust callback tests assert Return/Throw payloads and Fuel/Cancel/Deadline completion tags |
| Mixed stack/source metadata | Interpreter, callback and native frame journal captured before Throw unwind |
| Rust callback re-entry and cancellation | Dedicated Rust and generated Cranelift/LLVM native-entry tests exercise effect-gating, nested cancellation and shared CancellationToken |
| Teardown | Native leave plus ActiveCContextGuard reverse cleanup; existing callback error/unwind root tests |


### OGM-66 named-property Runtime transition - ABI 1.5

A second bounded Core IR operation is now covered by the native GC/object proof:
a static js.get_property from a receiver proven as ObjectRef, ArrayRef or
FunctionRef. The key remains the exact verified Core IR key attribute and
is embedded as read-only object data. Cranelift and LLVM call the additive
ogma_context_get_property ABI 1.5 helper; neither backend dereferences a
Runtime object or property layout. The helper validates the active callback,
Context, callback-scoped object handle, UTF-8 key and 4096-byte key limit,
then delegates ordinary own/inherited data-property lookup to the shared
Runtime.

The generated frame has two exact root slots: receiver slot 0 is live at entry
and immediately before the helper; the boxed property result is live in slot 1
after the helper and at return; cleanup is empty. The linked host executes the
same canonical Core IR function through portable OGMB and through each native
candidate against the same Runtime object, comparing the exact Number result
and forcing GC around the helper. The CI report also checks the native object's
exact Runtime import set, deterministic re-emission, OGMGC01 metadata and
the matching portable fallback artifact in the hybrid manifest.

This is deliberately not a property inline cache or shape-specialized load.
Dynamic keys, primitive/unproven receivers, js.get_element, unsupported
coercion, accessors and Proxy semantics remain on the portable path. The
current Runtime object model does not claim features it has not implemented.
This evidence extends the bounded OGM-66 native/interpreter boundary; it does
not select a production backend or establish broad application AOT coverage.

## OGM-67 — shared execution budgets, cancellation and helper policy

ABI 1.3 adds the optional `NATIVE_EXECUTION_POLLS` feature. Generated code
uses `ogma_native_frame_poll` with the active native frame and the exact
safepoint root map. The Runtime publishes that map, accounts completed logical
work against the invocation's existing interpreter fuel, then checks the
same cancellation token and monotonic deadline. Native code does not create a
second counter or an independent time budget.

The work unit is one completed canonical Core IR operation or control-flow
edge. It is deliberately independent of CPU instruction count, optimization
level and backend. A candidate must provide polls at function entry,
loop-header/back-edge transitions and required allocation/call/safepoint
boundaries. `interrupt_poll_interval` is the maximum number of reported
units in one chunk; an over-sized chunk is rejected without charging it.
The generated OGM-67 numeric-loop proof publishes the unchanged BlockEntry
root map immediately after its pure NumberEqual comparison, then polls the
selected CFG edge separately. Every operation and edge is therefore charged
in its own one-unit chunk, including when the Runtime interval is configured
to the minimum value of one. The OGM-67 `OGM67EX1` poll metadata is an explicit 80-byte `repr(C)` record: ten safepoint IDs occupy bytes 36–75 and a zero reserved `u32` occupies bytes 76–79. The reserved field makes the wire size match the host C layout explicitly; no consumer relies on implicit trailing structure padding. The versioned object metadata records this
maximum chunk size. The proof demonstrates zero fuel overshoot. Exact fuel
consumption at a terminal return is allowed; exhaustion is raised when
further work would continue.
Native root maps are first derived conservatively from Core IR declarations. After native value facts prove the physical representation, the frame plan is specialized: values proven to be F64/I1 are removed from GC slots, while GcRef and unknown values remain rooted. Slot indexes are rebuilt consistently across safepoint maps and normal/exceptional root transfers, then the specialized plan is validated before code generation. For a scalarized final block instruction with exactly one outgoing CFG edge, lowering also materializes a distinct InstructionAfter map from that edge pre-transfer live roots, without copying its edge transfers. Ambiguous multi-edge blocks do not get a guessed map; a codegen profile requiring one must provide a more precise map or fall back.

Cancellation/deadline are checked at the same safe points and take precedence over fuel when simultaneously observed.

The interruption is sticky in the shared execution state. This preserves
cancellation/fuel/deadline through legacy native C callback adapters whose
completion record can carry only Return/Throw. The native frame is left on
the generated cleanup path, and the embedding callback guard also removes
any still-active frames in reverse order after callback failure or unwind.
Nested interpreter calls use the existing OGM-66 transition: they share the
parent budget and cancellation/deadline and return to the native frame before
that frame can be left. A native frame may not cross async suspension.

### Runtime helper and host-call interrupt policy

Compiler polls cannot preempt a helper while control is executing inside it.
The current implementation therefore documents the following distinct policies:

| Operation | Interrupt/budget policy |
|---|---|
| Generated primitive Number/F64 operations and CFG transfers | One canonical work unit per operation/edge; mandatory entry, loop/back-edge and safepoint polls. |
| `Set.prototype.add`, `has` and `delete` scans | One shared work unit per examined element, cancellation/deadline poll between elements; mutating operations build/update under roots and do not publish a partially-built replacement after interruption. |
| `Math.min` / `Math.max` argument scans | One shared work unit per converted argument and cancellation/deadline polls between arguments. |
| Interpreter `CallKind::IterableSnapshot` and `CallKind::ObjectSpread` | Portable VM operations consume their enclosing dispatch unit and have forced cancellation/deadline polls on entry and return. Their internal per-element/per-property copy loops are not charged separately and cannot be preempted mid-operation. Source/destination objects and snapshots remain subject to managed-heap and maximum-allocation quotas; those quotas constrain storage, not worst-case latency. These operations are not lowered by the current native candidate and remain on portable OGMB. |
| Nested interpreter calls from native code | OGM-66 `ogma_context_call` transition uses the same execution state; nested entry/return and VM loop polls observe the parent's limits. |
| Rust host callbacks doing their own long-running work | Must cooperatively call `HostCallContext::poll_execution_work` with at most `interrupt_poll_interval` completed logical units per chunk and return `HostCallCompletion::Interrupted`; ordinary VM/native polls cannot interrupt arbitrary Rust code that does not cooperate. |
| Native C helpers and external host functions that cannot expose safe incremental state | Non-preemptible while inside the helper. Such helpers must have an independently documented input/work cap or be unavailable in a bounded profile. The host must not assume a compiler poll can interrupt a blocking callback. |
| Number/string conversion and one-shot Heap helpers | No internal asynchronous interruption. Inputs/allocations are subject to the Runtime's maximum-allocation and aggregate heap quotas; call sites must poll before/after the helper. These limits bound accepted input/memory, not worst-case wall-clock time. |
| Mark/sweep collection and other heap-wide maintenance | Not interrupted mid-collection because partially applied GC is unsafe. Work is bounded by the configured managed-heap quota and object/allocation limits; cancellation is observed at the next safe point after return. |
| RegExp, JSON traversal, sorting and other long-running bulk builtins | Not currently exposed as Runtime builtins. They remain unavailable until an incremental poll/cancel implementation or an explicit input/work cap is part of the feature contract. |

A host callback that blocks in foreign I/O, waits indefinitely or runs arbitrary
native code is not preemptible by Ogma. Hosts needing a hard wall-clock bound
must use their own interruptible I/O/process boundary. A capability check is
not a substitute for cooperative cancellation.

### Security and quota boundary

Execution budgets, stack limits, heap quotas, maximum-allocation limits and
capabilities are resource/policy controls inside the Ogma Runtime. They are
**not** an operating-system process boundary, memory-safety boundary or
security sandbox for arbitrary native instructions. Native code executes in
the host process and can violate process memory outside the managed Heap if
the code generator, ABI consumer or native extension is defective. Untrusted
native code requires a separate OS sandbox/process isolation mechanism.


## OGM-70 — Native Debugger safe points and mixed execution frames

Runtime embedding ABI 1.4 adds FEATURE_NATIVE_DEBUGGER_POLLS and
ogma_native_frame_debug_poll. The optional feature is advertised in Debug
and Development builds (or with the explicit debugger feature); it is not
part of default Release negotiation. The new entry point is additive and
does not change the ABI 1.3 budget poll or the OGM-65 descriptor layout.

The debug poll is valid only for the top active native frame. It copies and
validates the supplied callback-scoped handles against the exact OGM-65
safepoint live-slot map, publishes those roots, charges completed logical work
through the same OGM-67 execution state and observes interruption. A pending
fuel/cancellation/deadline interruption is returned without waiting for the
IDE. Only after the map is published and budget checks pass does the helper
notify the owner-thread DebuggerSession with the native function identity,
safepoint identity and function-relative offset. Each registered
NativeDebugSafepoint carries an exact sorted mirror of its OGM-65 live-slot
set; the Debugger compares it with the active Heap descriptor on every poll.
The Heap remains authoritative, and a mismatch fails closed before publishing
a source location or servicing a pause. Root-mapped-locals capability is
advertised only when a source binding's slot is live in at least one matching
safe-point map, not merely reserved in the native frame.

The shared Debugger API snapshots the existing execution journal in LIFO
order: interpreter frames, Rust host callback frames and native shadow-root
frames remain in one stack. A native PC mapping takes precedence for the
native frame; if the current PC has no source range, the original interpreter
call site remains a distinct transition-site fallback for stack traces, never
as a guessed native breakpoint location. Native locals are exposed only when
source metadata binds a binding ID to a root slot that is live at the active
safepoint. Optimized-out or unmapped values are unavailable.

The native capability matrix is per backend/target. Source stepping is
advertised only when at least two distinct source lines in a function intersect
registered debugger polls; a single mapped safe point is sufficient for pause
and a source breakpoint, not for stepping. The Rust bridge also checks that
the function identity passed to push_native_execution_frame matches the
identity owned by its OGM-65 root token before publishing a mixed-stack frame.
Current Cranelift OGM-69 candidate ranges can be used on the verified x86_64
Linux target. LLVM's
current manifest leaves source offsets unresolved; without a DWARF address
resolver it must not claim source breakpoints or stepping. Lexical scopes,
inline/tail-call reconstruction and native unwind/exception metadata remain
unsupported. Neither candidate is selected as the production backend:
OGM-62 remains NO-GO. This proof does not claim native-AOT execution on Windows,
macOS or ARM64 and does not replace the OGM-80 real-IDE acceptance.


## OGM-52 ? Static named-property writes through the shared Runtime (ABI 1.6)

Embedding ABI 1.6 adds the independently negotiated FEATURE_PROPERTY_WRITES
capability and ogma_context_set_property. The helper accepts callback-scoped
opaque receiver/value handles and a bounded UTF-8 key, resolves both handles
against the active Runtime and delegates mutation to HostCallContext::write_property
and the shared Heap. It does not expose object layouts, shapes, property cells
or raw managed pointers. The assigned-value handle is borrowed; the helper
does not consume or release it.

The current native proof admits only a verified js.set_property with a
static key and a receiver proven as ObjectRef, ArrayRef or FunctionRef. The
native shadow frame publishes both the receiver and assigned value before the
Runtime helper. The Core IR assignment result is then published in its own
result slot, preserving the ECMAScript value-of-assignment contract. The
linked proof forces collection before and after the setter and at the return
safepoint, compares the result and property value with portable OGMB, and
checks callback handle validation and frame cleanup.

Computed element writes, dynamic keys, primitive/unproven receivers, local
exception handlers, suspension, accessors and Proxy traps remain portable or
unimplemented according to the current Runtime object model. This is a
bounded host proof on x86_64-unknown-linux-gnu; it does not select a
production backend, approve a product target matrix or claim broad consumer
AOT eligibility. OGM-62 remains NO-GO.


## OGM-66 ABI 1.7 - native-to-interpreter constructor transitions

ABI 1.7 adds the optional FEATURE_EXECUTION_CONSTRUCTS capability and
ogma_context_construct. It complements ogma_context_call rather than changing
its call semantics. A native callback can now request construction of an
bound ordinary JavaScript Function in the same Runtime/module registry,
passing a bounded argument slice and receiving the same Return/Throw/Interrupted
completion record.

HostCallContext::construct_function implements the constructor operation
through the existing call_function dispatch path. It validates FunctionKind,
reads the constructor prototype property, allocates the instance, publishes
a callback-local GC root for that instance, invokes the constructor with the
instance as this, and applies the object/function-return override rule.
Primitive returns preserve the allocated instance; Throw and Interrupted pass
through unchanged. The temporary instance root is released after the nested
completion has been obtained, including error and Rust-unwind paths. Arrow and
unbound Function values are rejected as non-constructable by the same Heap
predicate used by VM Construct dispatch. The ABI entrypoint uses the constructor
itself as newTarget; it does not expose a distinct Reflect.construct
newTarget parameter.

The embedding regression exercises an interpreter-to-native C callback that
calls ogma_context_construct for a closure owned by a separately loaded
module. It collects before re-entry and again from inside the constructor,
then verifies the instance receiver, object-return override, primitive-return
fallback and Throw propagation. Runtime Heap tests separately assert that
Bound Ordinary functions are constructable; Arrow and unbound Function values
are not. ABI negotiation advertises this as minor 1.7; 1.6 callers remain compatible when
they do not require the new capability.

This is a Runtime/embedding transition API, not a new production AOT
lowering claim. The current generated OGM66R03 object proof lowers a narrow
js.call profile only; js.construct, arbitrary host.call and local
exception-handler routing remain portable fallback until their own Core IR
lowering, root-map and cross-target link evidence is added. The public
constructor API does not make unsupported source operations native by itself.
