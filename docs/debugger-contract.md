# Backend-neutral Debugger API v1

- **Contract:** ogma.debugger-api
- **Version:** 1.0.0
- **Machine-readable contract:** [API schema](../contracts/debugger/v1/api.schema.json)
- **Public facade:** [debugger_api.py](../benchmarks/debugger/debugger_api.py)
- **M0 proof:** [prototype.py](../benchmarks/debugger/prototype.py)
- **M0 DAP proof:** [dap_adapter.py](../benchmarks/debugger/dap_adapter.py)
- **Production DAP transport:** [`ogma-dap`](../crates/ogma-dap/src/lib.rs) (OGM-61)
- **Architecture authority:** Notion specification, section 19 (Developer Tooling & Debugging Architecture).

## 1. Status and boundaries

This document defines the backend-neutral Debugger API and retains the deterministic Python fixture harness as its original proof. OGM-49 connects the contract source-level commands and immutable DTOs to the Rust register-bytecode interpreter and managed Runtime heap. OGM-61 adds an opt-in DAP stdio server over the shared API. OGM-70 extends the same API with registered native-frame metadata, native safe-point pause, mixed execution-stack snapshots and a per-target capability matrix; native capability limits and ABI integration are defined in the Native Debugger Contract. Full real-IDE acceptance remains OGM-80.

The contract fixes the data and ownership boundary before M1 VM implementation. It does not prescribe interpreter internals, registers, operand stacks, object layouts, heap pointers, code addresses, native ABI or a particular backend.

## 2. Source identity and position conventions

A source file has a stable SourceId, normalized repository-relative POSIX path, language and optional SHA-256 of the exact source bytes. Paths are descriptive metadata, not identities: a rename or content change must not cause an old breakpoint to bind to unrelated source.

- Lines are **1-based**.
- Columns are **0-based UTF-16 code units**, matching JavaScript/TypeScript source semantics and common editor/DAP conventions.
- Source spans are half-open: start is included and end is excluded.
- Source offsets in .ogmb are byte offsets into the encoded bytecode section, not source columns.
- User and generated locations are distinct. Generated operations carry a bounded reason and must not invent a user file/line.
- Debugger SourceLocation exposes source ID, optional digest, normalized source path and source language. Scope snapshots carry the active source location when the backend can resolve it.

For a non-indexed external Source Map v3, the frontend derives a deterministic source ID from the normalized workspace-relative source path because the map format does not carry Ogma SourceIds. When sourcesContent is present, its exact UTF-8 bytes supply the source SHA-256. When it is absent, the digest remains unknown; the Debugger API does not infer cross-function identity from path equality and applies the existing function-qualified ID rule instead.

A code-generation identity is the pair (id, version) from the function manifest. Breakpoints/frames are associated with that generation and with the source digest when supplied. A stale generation or digest must be reported as an unverified breakpoint, never silently rebound.

Core IR v1 source-file IDs are function-local. The production interpreter indexes each entry by `(functionId, localFileId)` before exposing it through the session-wide Debugger API. When the same local ID occurs in multiple functions, the adapter reuses it only when all occurrences have the same language and the same present SHA-256; otherwise it derives a deterministic, function-qualified API ID. Generated IDs are checked against every original and already-assigned SourceId so namespacing cannot collide with a legitimate local ID. Missing hashes are not treated as proof that two entries identify the same source. The descriptive path is never used as source identity. This prevents same-string local IDs from silently binding a breakpoint to another file while keeping a shared file ID stable across functions when content identity is verified.

## 3. Frontend → Core IR → bytecode propagation

The frontend owns stable source identity, source spans and semantic binding IDs. Core IR v1 remains the semantic source of truth for function-local bindings, captures and instruction/terminator source provenance. A lowering pass must preserve or explicitly remap this provenance; it must not assign a nearby user line to generated code.

The portable bytecode side reuses the existing optional .ogmb v1 source_map section:

- source files, languages and content hashes;
- per-instruction user/generated locations and inline provenance;
- function-local lexical scopes;
- optional variable storage ranges;
- bytecode instruction-boundary checks performed by the existing .ogmb verifier.

The M0 proof's lower_core_ir_debug_metadata takes explicit Core IR operation → bytecode offsets and explicit backend/encoder-owned variable storage locations. It does not guess a local slot from the position of a binding descriptor. Every mapped offset/range must be an encoded instruction boundary; synthetic operations remain synthetic.

### Capture identities

A Core IR capture descriptor has a stable capture ID distinct from the binding ID in the enclosing function. Within the captured function, source-level metadata references that capture ID. In .ogmb v1 the corresponding canonical storage location is kind: "capture" and index equal to that capture descriptor's index in environment.captures. It is not a slot in environment.bindings. The verifier checks capture IDs against the descriptor array and rejects conflicting/unknown identifiers or mismatched location indexes.

A lexical scope in one function artifact is function-local. References to an outer function's lexical environment are represented through capture descriptors; they are not dangling cross-artifact scope-parent references. The production interpreter projects the active function's capture aliases into its root scope and resolves them through the corresponding `variable_locations` capture entries. It does not fabricate a lexical parent scope in another function artifact.

## 4. Backend-neutral API

The stable facade is DebuggerPort. The production Rust interpreter implements the backend-neutral `DebuggerPort` trait through a thread-safe `DebuggerHandle` and owner-thread `DebuggerSession`; only immutable DTOs cross the control boundary. The handle reports its backend name, session identity and capability map. `safeInspection` reflects whether live frame inspection is currently safe; `executionFinished` is a separate monotonic lifecycle signal that becomes true only when the owner-thread execution reaches completion, not when the debugger is detached. The DAP adapter uses this distinction to avoid reporting `terminated` for an attached Runtime that merely lost its debugger controller. Public results are immutable snapshots:

| DTO | Responsibility |
|---|---|
| CodeGeneration | Stable code-generation identity/version. |
| SourceLocation | User/generated provenance, source ID/path/language/digest, span, scope, binding IDs and inline chain. |
| Breakpoint | Requested source position, generation/digest binding, verified state and diagnostic. |
| StackFrameSnapshot | Opaque frame ID, function identity, generation, source location, scope IDs and backend label. |
| ScopeSnapshot, VariableSnapshot | Lexical scope with its active source location and immutable variable values/availability. |
| DebugValue | Bounded preview, optional opaque object ID and explicit availability. |
| StoppedEvent, ExceptionEvent | Pause reason and structured exception data. |
| InspectedObject, InspectedProperty | Bounded descriptor-level object view. |

The synchronous Rust host callback boundary exposes its calling VM instruction through `HostCallContext::call_site()`: the immutable location includes source provenance and the matching source-file descriptor. Completion contexts or callbacks outside active JavaScript execution return no call site. Rust macro/binding diagnostics remain Rust compiler diagnostics carrying original `syn` token spans; they are not relabeled as JavaScript source locations.

The host/transport integration owns launch and attach orchestration and supplies execution sessions through the backend-neutral DebuggerPort. OGM-61's `ogma-dap` crate provides a host-owned `DebuggeeProvider`/`DebuggeeSession` boundary: `DapServer` can launch or attach through a provider, while `serve_attached_stdio` wraps an already-running interpreter `DebuggerHandle` without transferring Runtime ownership. The `ogma-cli dap` provider launches verified Script `.ogmb` artifacts and their validated compilation-unit sidecars; ESM module-graph launch is not implemented. External hosts can attach to sessions they already own. The port exposes source breakpoints, pause/resume, step into/over/out, call stack, scopes, variables, explicit identifier evaluation, object inspection and detach. Each backend reports real capabilities; an adapter must not advertise operations unsupported by the active backend/profile.

A value optimized away or unavailable in the selected frame is returned as optimized_out or unavailable. The debugger must not synthesize a value from a type annotation or infer it from unrelated state.

## 5. Thread ownership and safe points

Runtime/Isolate remains owner-thread-affine. Transport or host-control threads may enqueue a pause request; they may not inspect or mutate VM frames/heap directly. The owner thread applies commands at defined interpreter safepoints. Resume and stepping commands operate only on a paused session and are serialized with execution and GC.

A pause request is not an arbitrary asynchronous interruption of native code. The M0 proof checks requests at interpreter instruction boundaries. Native AOT pause latency and safepoint strategy require a separate backend design and capability declaration.

For the register interpreter, a step boundary is a change of source line or function identity, not merely a different bytecode offset or source column on the same line. `stepInto` stops when execution enters another function or reaches another source line. `stepOver` and `stepOut` apply the same source boundary with the corresponding frame-depth constraint. While a step request is active, a breakpoint on the request's base source line is suppressed so the same statement does not immediately re-trigger; breakpoints on other source lines remain eligible.

## 6. Runtime Inspector and GC roots

The Inspector is separate from the source debugger and consumes opaque object IDs only while the target is paused. Ordinary inspection is descriptor-only:

- it never invokes getters, setters, Proxy traps, toString, user repr or arbitrary JavaScript;
- accessors are shown as not evaluated;
- Proxy values are identified without querying the target or invoking traps;
- result count and string previews are bounded;
- unsupported values are rendered as unavailable, not stringified by executing user code.

An inspected object is rooted in a temporary Runtime scope for the duration of the descriptor walk; that scope is closed on success and failure. DebugValue object references returned from a paused production frame are backed by the frame existing register/environment roots and are invalidated on resume, detach or shutdown. The M1 adapter also retains opaque host handles for those paused references so collection cannot invalidate a reference between the variables and inspect requests; all such handles are released on resume, detach and execution completion. No object reference is available after the target resumes. The production inspector reads own data descriptors only and does not invoke user code. String and property-key previews are capped in UTF-16 code units before decoding, while the returned text is limited to the Debugger API character bounds. Own-property enumeration also applies the 128-key limit while selecting the ordered key prefix, so temporary key storage is bounded by the requested result limit rather than the object's total property count. The M0 proof harness separately injects collection at inspection safepoints.

Expression evaluation is a separate explicit operation and may have side effects. The M0 proof implements identifier-only evaluation; it does not claim general ECMAScript expression evaluation.

## 7. DAP adapter boundary

DAP is an IDE transport adapter over DebuggerPort, not a VM/ECMAScript Runtime dependency. OGM-61's `ogma-dap` crate provides a host-owned `DebuggeeProvider`/`DebuggeeSession` boundary: `DapServer` can launch or attach through a provider, while `serve_attached_stdio` wraps an already-running interpreter `DebuggerHandle` without transferring Runtime ownership. The `ogma-cli dap` provider launches verified Script `.ogmb` artifacts and their validated compilation-unit sidecars; ESM module-graph launch is not implemented. External hosts can attach to sessions they already own. The port exposes source breakpoints, pause/resume, step into/over/out, call stack, scopes, variables, explicit identifier evaluation, object inspection and detach. Each backend reports real capabilities; an adapter must not advertise operations unsupported by the active backend/profile.

The transport serves stdio using bounded `Content-Length` framing, a dedicated input reader, monotonic response/event sequence numbers and asynchronous stop/exception event delivery. It supports `initialize`, `launch`/`attach`, `configurationDone`, `threads`, `setBreakpoints`, `pause`, `continue`, `next`, `stepIn`, `stepOut`, `stackTrace`, `scopes`, `variables`, `evaluate` (one identifier only), `exceptionInfo`, `loadedSources`, `setExceptionBreakpoints` (empty filter set only), `disconnect` and `terminate`. An explicit `removeBreakpoint` extension is also provided. The `terminate` request asks the provider to stop execution but keeps the DAP connection open until completion events; `disconnect` closes the adapter connection and optionally asks the host to terminate the debuggee. Attached sessions require a host-supplied cancellation token for the `terminate` request; without one, termination is rejected rather than silently translating it into detach. `exceptionInfo` returns a per-session exception ID, the unhandled break mode, the thrown value preview and a source-level stack trace when available. The current interpreter backend emits unhandled exception stops only; configurable caught/uncaught exception filters are not exposed. The adapter does not advertise conditional breakpoints, hit conditions, logpoints, step-back, hover evaluation, arbitrary expression evaluation or `setVariable`.

Focused protocol tests cover framed transport, exceptionInfo availability only during an exception stop, source breakpoint removal and stale frame references. The CLI provider integration test compiles a real TypeScript Script artifact and exercises breakpoint setup/removal, source-level stack and locals, identifier evaluation, step-over and detach/Runtime completion. The CLI launch adapter currently accepts Script compilation units only; ESM module-graph debugging remains unsupported because the module-graph evaluator does not yet run through `DebuggerSession`. Launch arguments are:
- `program` (required): path to a verified `.ogmb` Script artifact;
- `cwd` (optional): launch working directory;
- `sourceRoot` (optional): original source workspace root used to resolve TypeScript debug metadata paths; defaults to `cwd`. For CLI compilation units, the adapter projects the verified sidecar's relative source path onto the matching Debugger API source identity, keeping absolute workspace paths out of the portable artifact;
- `stopOnEntry` (optional boolean), `fuel` (optional positive instruction budget) and `timeoutMs` (optional positive execution deadline).

Build and start the opt-in CLI endpoint with:

```bash
cargo build --release -p ogma-cli --features dap-transport
ogma dap --stdio
```

Embedding hosts attach to an existing Context by calling `serve_attached_stdio(debugger_handle, source_files, source_root, cancellation_token)`, or provide a custom `DebuggeeProvider` to `DapServer`. An attached host must pass the cancellation token if it wants `terminate` or `disconnect(terminateDebuggee=true)` to cancel execution. If no token is supplied, both requests return an unsupported-operation error rather than silently treating detach as successful termination. The server does not open network listeners and does not claim remote attach or authentication support.

Abrupt client shutdown detaches the Debugger API controller, which resumes a paused owner-thread interpreter, clears frame/step state and releases retained inspection handles. CLI-launched scripts pump queued PromiseJobs before sending `exited`; async/generator continuation stepping remains outside the existing Debugger API.

The adapter advertises only the implemented subset. It advertises `supportsExceptionInfoRequest` for the implemented unhandled-exception details, but does not advertise unsupported conditional breakpoints, logpoints, step-back, hover evaluation or arbitrary expression evaluation.
## 8. Metadata profiles and stripping

- **Debug:** retain source maps, scope/binding locations, breakpoints and inspection metadata for the selected backend.
- **Development:** retain available metadata and generation identities; optimized-out values are explicit.
- **Release:** may omit the optional source-map section, source text, IDE transport and interactive Inspector unless explicitly requested by the host. DAP remains excluded from the default release graph; explicitly build the CLI with `--features dap-transport` to include the transport and interpreter debugger hooks.

Stripping debug metadata must not change executable bytecode, Core IR semantics, exceptions, effects, module identity or runtime behaviour. Do not strip metadata required by the bytecode verifier or Runtime contract: .ogmb function identity, code-generation/cache identity, frame layout, environment/capture descriptors, suspension state and verifier summary remain in the existing manifest when required by that contract. The proof helper strips only source/debug additions and verifies the executable instruction payload is unchanged.

## 9. M0 proof capabilities and limitations

| Capability | Implementation status | Limitation |
|---|---|---|
| Source digest/generation-bound line breakpoints | M0 fixture and M1 production interpreter adapter; direct TypeScript spans and external Source Map v3 locations feed the same metadata path | No conditional/log breakpoints; external indexed source maps are not accepted. |
| Pause/resume at safe points | M0/M1 interpreter dispatch and OGM-70 registered native debugger safe points | Native pause is cooperative and available only where the backend emits the matching root map and debug poll. |
| Step into/over/out | M0/M1 interpreter and native ranges with matching OGM-70 safe points; real C ABI coverage steps from native into a re-entered JS closure and back out to its original caller; native step-over is covered across mapped source lines | Native source stepping is advertised only when at least two distinct source lines are observable at safe points in the same function. Unmapped native offsets, LLVM unresolved ranges, async/generator continuations and optimized code without line mappings are unsupported. |
| Call stack and locals/captures | M1 VM frames plus OGM-70 native/root-mapped and host-callback frames | Native locals require explicit live root-slot mappings; lexical scopes, inline/tail-call frames and async stacks are not inferred. |
| Exception event | M0 fixture and M1 propagated interpreter throw events | No complete caught/uncaught ECMAScript exception policy. |
| Safe object inspection | M1 managed Runtime heap, own data descriptors, bounded preview and temporary roots | Current M1 Runtime has no Proxy/accessor representation; accessors are never executed. |
| Frontend/Core IR → .ogmb source metadata projection | Compiler preserves direct TypeScript identity/spans and maps external transforms before OGMB emission | Unmapped or ambiguous external spans are explicitly generated; no guessed source location. |
| DAP boundary | OGM-61 production stdio DAP server and protocol unit tests over DebuggerPort; M0 translator remains a separate proof | CLI launch supports Script artifacts; ESM module graphs and remote network attach are not implemented; external hosts attach through an existing Context session. IDE-client/browser acceptance is not claimed. |
| Release stripping | Interpreter hooks/API are gated by `debug_assertions` or the explicit non-default `debugger` feature; DAP CLI is gated by `dap-transport` | Default Release excludes DAP; explicitly opted-in diagnostic Release builds retain the selected debug hooks and metadata. |

These boundaries are intentional. OGM-49 supplies the interpreter adapter and Runtime-backed inspection; OGM-60 supplies TypeScript source identities/spans; OGM-61 supplies the opt-in DAP transport; OGM-70 supplies native debugger safe-point integration and the explicit per-target capability matrix. OGM-70 does not select a production backend, implement a DWARF address resolver, support unsupported optimized/native constructs, implement async/generator continuation or Hot Reload, add general expression evaluation or ESM module-graph launch, or claim IDE-client acceptance; the latter remains OGM-80.
