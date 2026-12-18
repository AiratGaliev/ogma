# Native Debugger contract (OGM-70)

## Ownership and inputs

OGM-70 extends the existing DebuggerPort and DebuggerSession; it does not
create a second Runtime, a second stack or a new source-identity authority.
The Runtime execution journal and OGM-65 native root-frame token remain the
authoritative active-frame and lifecycle state. Native debug metadata is a
validated projection of a backend artifact's OGM-69 manifest. Hosts must
validate the manifest and artifact digests and register metadata before
starting a debugged execution. The production Runtime deliberately does not
depend on the experimental benchmarks/backend-codegen crate: while OGM-62
remains NO-GO and no production native backend is selected, this issue provides
the stable registration/consumption contract and ABI poll path, not a second
compiler or a benchmark-crate adapter. Once a backend is selected, its build
owner must validate the versioned OGM-69 manifest and exact artifact digests,
then construct these DTOs from the matching OGM-65 root descriptor.

NativeDebugFunction binds a non-zero OGM-65 function ID to code-generation
identity, backend, target triple, verified source files, sorted function-
relative source ranges, exact (safepoint_id, native_offset) pairs and optional
source-binding/root-slot locations. A range is half-open
[start_offset, end_offset). Ranges must be non-empty, sorted and
non-overlapping. Source paths are normalized repository-relative POSIX paths;
the source digest must be a valid SHA-256. Source positions are one-based lines,
zero-based UTF-16 columns and half-open spans. Inline chains are rejected
until the ordering and meaning of optimized inline frames are defined.

### OGM-69 manifest adapter mapping

The benchmark/codegen crate remains outside the production Runtime dependency
graph. The owner of the native artifact validates the OGM-69 manifest and
its code/debug/executable/post-mortem artifact digests before adapting it to
the backend-neutral Debugger DTOs:

| OGM-69 field | Native Debugger field / rule |
|---|---|
| NativeDebugManifest.backend, target_triple | Same backend and exact target identity |
| NativeDebugManifest.function_name | NativeDebugFunction.function_name |
| NativeDebugManifest.function_id | Retained as artifact/source provenance; it is not the numeric OGM-65 runtime frame ID |
| OGM-65 NativeFrameDescriptor.function_id | NativeDebugFunction.function_id; the descriptor and debugger record must use the same numeric ID |
| DebugSourceFile.id/path/language/sha256 | DebugSourceFile.source_id/path/language/sha256 |
| DebugSourceRange.start/end | NativeDebugRange.start_offset/end_offset; only a complete, resolved pair is accepted |
| DebugSourceRange.file_id/path/line/column_utf16/end_line/end_column_utf16 | SourceLocation.source_id/source_path/start/end; the file ID, not the instruction-level source_id, identifies the source file |
| DebugSourceRange.scope/bindings | SourceLocation.scope_id/binding_ids and NativeDebugBinding entries |
| NativeDebugManifest.capabilities.separate_postmortem_symbols | NativeDebugFunction.separate_postmortem_symbols |
| OGM-65 NativeFrameDescriptor.safepoints[].live_slots | NativeDebugSafepoint.expected_live_slots; exact sorted mirror of that safepoint's root slots |

The OGM-69 DebugSourceRange.source_id identifies the Core IR source
instruction, while file_id identifies the source file. The runtime's
SourceLocation.source_id is the canonical source-file identity and therefore
maps from file_id. Generated ranges do not become user-source breakpoints.
Ranges with start/end = None (the current LLVM/DWARF candidate) are omitted
from native source-control maps; they do not get an invented address.

NativeDebugSafepoint is produced from the same backend code-generation
pass that emits the OGM-65 safepoint map. It binds that existing safepoint ID
to the final function-relative machine-code offset at which
ogma_native_frame_debug_poll executes, and carries an exact sorted copy of
that map's live slot indexes as expected_live_slots. This is a consistency
mirror, not a second root provider or authority: the Runtime Heap descriptor
remains the single source of truth. On every native debugger poll, the
Debugger compares the registered mirror with the active OGM-65 descriptor;
a mismatch fails closed before the native source offset is exposed to the
mixed-stack snapshot or a source stop is serviced. The adapter must use the
same numeric function ID and safepoint IDs in the native frame descriptor and
debug metadata. The Runtime also checks the function ID carried by
push_native_execution_frame against the function ID owned by the active
OGM-65 token before mutating the shared execution journal. If the backend
cannot prove identity, offset and root-map consistency, it registers
pause-only capability or rejects the source-control metadata.

## Native poll ordering

Generated native code calls ogma_native_frame_debug_poll only at an OGM-65
safe point for which the compiler emits the exact root map and native offset.
The helper and DebuggerSession:

1. Validate the owner-thread Context, top native frame and root-slot set.
2. Publish the exact OGM-65 roots.
3. Charge completed Core IR work through OGM-67's shared budget and observe
   cancellation, deadline and fuel interruption.
4. Return a pending interruption without blocking for debugger commands.
5. Otherwise let the active DebuggerSession validate the function ID,
   safepoint ID, offset and exact OGM-65 live-slot mirror against the active
   Heap descriptor before resolving source metadata or blocking for debugger
   commands.

A debug poll cannot interrupt arbitrary machine instructions. Pause latency is
bounded by the next compiler-emitted debugger poll. The ordinary
ogma_native_frame_poll remains the budget-only ABI 1.3 path; ABI 1.4 adds a
separate optional feature bit and function without reinterpreting old records.
The optional bit is advertised only in Debug/Development builds or when the
embedding host opts into the debugger feature. A function ID supplied to the
Rust execution-frame bridge must match the identity copied into its active
native root-frame descriptor; disagreement fails before the mixed stack is
modified.

## Mixed stack and locals

Stack snapshots project the already-existing execution journal in LIFO order:
interpreter VM frames, Rust host callback frames and native frames. A native
machine-code source location wins when a registered range contains the current
offset. If it does not, the original JS call site can be shown as transition
metadata; it is not used to synthesize a native source breakpoint or stepping
location. Host callback frames retain the nearest active interpreter caller
identity even when a reentrant C callback has no direct FunctionImage
call-site. This keeps the host transition and pause-only native fallback tied
to the caller's verified source map rather than looking it up under a host
function ID.

A native binding is inspectable only if its metadata maps the source binding ID
to an OGM-65 shadow-root slot, the registered safepoint mirror includes that
slot, and the mirror matches the exact active Heap descriptor at the debugger
poll. The debugger creates an immutable value snapshot from that root. A
reserved slot that is absent from the active safepoint's live set does not
enable the root-mapped-locals capability.
Missing root locations and optimized-out values are returned as unavailable;
the debugger never guesses a value from type or source declaration metadata.
General lexical scope trees and object-register locations are not currently
represented by this contract.

Native frame leave removes the mixed-stack entry and debugger per-frame source
step state before returning to the C callback's outer cleanup. Callback error,
Throw and unwind retain the existing reverse-order ActiveCContextGuard
cleanup. Exception snapshots are copied before activation unwind, preserving
the mixed stack while the native root token itself is subsequently released.
Native frames do not survive async suspension.

## Capability declaration

NativeDebugTargetCapabilities is reported per backend/target and the DAP
adapter exposes it through the explicit ogma/nativeCapabilities request.
Capabilities are enabled only when corresponding metadata and runtime safe
points exist. A source breakpoint requires at least one mapped source range
intersecting a registered debugger poll. Source stepping is a stronger claim:
at least two distinct (source_id, line) positions must be observable at
registered polls in the same function. A single mapped poll can pause or hit a
breakpoint, but cannot prove that execution can advance to another source line.

| Capability | Required evidence | Current support |
|---|---|---|
| Native pause | Debug poll at a published OGM-65 safe point | Supported for registered functions in debug-enabled builds |
| Native source breakpoint | Final function-relative source range intersects a debugger safe point | Cranelift OGM-69 candidate: available on verified x86_64 Linux ranges; LLVM: unavailable until relocated DWARF addresses are resolved |
| Native source stepping | At least two distinct source lines intersect debugger safe points in the same function | Cranelift candidate only where both lines are mapped and polled; LLVM unavailable until relocated DWARF addresses are resolved |
| Native root-mapped locals | Source binding IDs tied to root slots present in an exact OGM-65 live-slot map that matches the active Heap descriptor at a debugger poll | Available where explicitly emitted and cross-validated |
| Lexical scopes | Valid optimized scope tree | Unsupported |
| Inline / tail-call frames | Defined and validated optimized frame ordering | Unsupported |
| Unwind / exception metadata | Native unwind and exception mapping through the shared Runtime | Unsupported |
| Separate post-mortem symbols | OGM-69 manifest confirms external symbol artifact | Reported from validated input metadata |

OGM-69's LLVM candidate currently leaves DebugSourceRange.start/end
unresolved and relies on relocated DWARF. Until a DWARF address resolver is
connected, LLVM must not claim source breakpoints or source stepping merely
because it emits line tables. Cranelift's current bounded candidate reports
function-relative offsets on x86_64-unknown-linux-gnu. Source range lookup uses
binary search over the validated sorted, non-overlapping intervals; the poll
hot path does not linearly scan every source range. OGM-62 explicitly
remains NO-GO for production backend selection; neither candidate is a
production backend. No Windows, macOS or ARM64 native AOT support is implied.

## DAP surface and acceptance boundary

The shared DAP endpoint accepts ogma/nativeCapabilities after a session is
attached. Each target includes backend, target triple, pause, source
breakpoint/step, root-mapped locals, lexical scopes, inline/tail-call frames,
unwind/exception metadata and post-mortem symbol flags. These are not inferred
from the backend name and are not promoted into optimistic standard DAP
initialize fields. Existing standard DAP stackTrace, scopes and variables
requests consume the mixed-stack DTOs through DebuggerPort.

Unit, integration and protocol tests establish the implementation contract.
They do not prove a live IDE workflow. Full VS Code/IDE runtime acceptance,
including real user-facing stepping workflows and target capability evidence,
remains OGM-80.

A targeted manual IDE smoke was also exercised with VS Code 1.147.0 against a
temporary attach adapter and a host-backed OGM-65 native-frame fixture. VS Code
started the DAP session, verified a native source breakpoint, observed the
`native_worker -> nativeBridge -> main` stack, read a root-mapped native local
and expanded its object property, then observed normal debug-session
termination. This verifies the shared native-frame/DAP protocol with a real IDE
client; it does not execute a production Ogma-generated AOT artifact or replace
the broader OGM-80 IDE/GC/async/step acceptance.


## Safe-point hook overhead measurement

The interpreter unit test
native_debugger_safe_point_overhead_is_measured_with_and_without_session is
a reproducible microbenchmark. Both sides publish the same one-slot live
OGM-65 root map and charge the same alternating 0/1 logical work units via
OGM-67. The enabled side additionally invokes the active
DebuggerSession::before_native_instruction hook at a registered source range.
There are three warm-up rounds followed by nine measured rounds of 5,000
polls; the reported value is the median nanoseconds per poll. The benchmark
does not pause, perform GC or include C ABI argument conversion, backend
instruction emission or DAP transport.

Local optimized-profile result (final implementation, Windows x86-64):

| Metric | Result |
|---|---:|
| Disabled debugger hook (root publication + budget poll) | 9 ns/poll |
| Enabled DebuggerSession hook | 677 ns/poll |
| Incremental debugger hook cost | 668 ns/poll |
| Enabled / disabled ratio | 75.22x |

Environment: AMD Ryzen 5 5600H, Windows 11 IoT Enterprise LTSC 10.0.26100,
x86_64-pc-windows-msvc, rustc/cargo 1.100.0 (LLVM 23.1.5). The value is the
median of nine measured rounds after three warm-up rounds, 5,000 polls per
round. Command:
cargo test --release -p ogma-interpreter --features debugger --locked
native_debugger_safe_point_overhead -- --nocapture

This isolates the additional source lookup, per-frame source-step tracking,
breakpoint matching and pause-state check. It is not a production AOT
end-to-end throughput claim; the backend must account for this per-safe-point
cost when selecting polling frequency and source-map density.
