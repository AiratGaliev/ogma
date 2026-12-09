# OGM-62 — production native backend decision record

**Status:** NO-GO — production backend selection deferred; no production codegen crate or backend dependency is added.  
**Decision date:** 2026-12-09  
**Repository:** AiratGaliev/ogma  
**Source revision audited:** 9a2f1ccbd45ed4e29eda01809de4a667ac572dfa  
**Working branch:** feat/ogm-62-select-production-native-backend  
**M0 measured source revision:** 459305265372347befba90a1e3b3db2c0b4d7dfb

## Decision

Do not select either Cranelift or LLVM as Ogma's production AOT backend at this revision.

Cranelift remains the leading M0 candidate because its five-fixture prototype showed substantially lower steady-state compile time and a smaller object file. That evidence is not sufficient to pass the hard production gates in OGM-62. LLVM is retained as a benchmark/reference adapter only. No production backend crate, dependency, backend-specific Core IR contract or Runtime dependency is introduced.

This is an explicit NO-GO, not a claim that both backends are technically unsuitable. The unresolved evidence is material to semantics, GC safety, target support and the total cost model. A forced GO would turn a prototype ranking into a production architecture decision without the proof required by the task.

## Existing evidence — what it demonstrates

### OGM-30 prototype result

The committed M0 report records five exact canonical fixture profiles on Ubuntu 24.04 / Linux x86-64, Intel Xeon 6975P-C, Rust 1.100.0 and LLVM 18.1.3. The backend adapters validate the fixture shape before running handwritten profile lowerings. The report uses 101 steady-state samples and preserves the raw sample archive.

Selected reported results:

| Metric | Cranelift | LLVM 18 | Interpretation |
|---|---:|---:|---|
| Compile p50 | 199,704 ns | 3,580,092 ns | Cranelift about 17.9x lower |
| Compile p95 | 225,506 ns | 3,643,641 ns | Same direction |
| Link p50 | 23,060,382 ns | 22,985,812 ns | Effectively equal |
| Object size | 1,632 B | 1,888 B | Cranelift about 13.6% smaller |
| Linked shared library | 16,224 B | 16,272 B | Effectively equal |
| SSA branch median | 1.660 ns | 1.583 ns | LLVM slightly lower |
| Loop-carried add median | 18.179 ns | 40.835 ns | Cranelift about 2.25x faster |
| Dynamic normal completion | 3.589 ns | 3.589 ns | Equal at reported precision |
| Dynamic Throw completion | 4.102 ns | 4.358 ns | Cranelift about 5.9% lower |
| Call-boundary median | 64.808 ns | 64.544 ns | LLVM slightly lower |
| Host-call median | 2.310 ns | 2.564 ns | Cranelift about 9.9% lower |

These data show a mixed runtime result and a strong prototype compile-time advantage for Cranelift. They do not establish production JavaScript performance.

The comparison has material asymmetries and missing dimensions:

- Cranelift used speed optimization; LLVM used its default optimization level. A paired size-oriented Release profile was not measured.
- Both used host CPU/feature detection on the same x86-64 machine, not a shared conservative product CPU baseline across the declared target matrix.
- The lowerers are exact-fixture adapters, not general Core IR lowering.
- The helper path uses deterministic prototype shims and the OGM-32 proof table, not the production Ogma Runtime's complete JavaScript value, allocation, GC and host-call semantics.
- Target-triple lookup covered x86-64 Linux, AArch64 Linux, x86-64 Windows MSVC and AArch64 macOS. Lookup did not emit target objects, resolve relocations, invoke target linkers or execute those targets.
- The report does not provide peak compiler RSS, physical low-/mid-range ARM execution, full deployment-package measurements or production runtime/GC memory and helper costs.

The full M0 report and its historical interpretation remain unchanged in ../backend-codegen/results/ogm30-report.json.gz and ../backend-codegen/decision-record.md.

### OGM-31/32 integration proof

The dual-backend proof demonstrates that the same five pre-authored Core IR fixtures can be routed through a portable prototype and both native fixture adapters. It exercises selected branch, loop, Throw, call and host-call observations, plus modeled safepoint/root transitions.

The proof's own README explicitly limits this to exact-fixture lowerers and a mock ABI/value store. The C helper, OGM-19/32 table and OGM-27 modeled shadow-frame contract are not the production Runtime's general ECMAScript Value ABI, production native stack maps or production collector. It therefore cannot satisfy the OGM-62 production-boundary gate.

## Current production architecture facts

The production source pipeline now exists and has a clear backend-neutral boundary:

1. ogma-frontend::parse produces a parsed source unit.
2. ogma-compiler::compile produces verified Core IR FunctionDocument values.
3. ogma-compiler::bytecode::compile_functions emits portable OGMB artifacts.
4. Engine::create_runtime and Runtime::create_context create the production Runtime/Context.
5. Context::load_module and Context::execute load and run verified OGMB through the production register interpreter and shared Runtime.

This confirms that source-produced Core IR and the real interpreter/Runtime are now available as inputs to a future selection experiment. However, the existing OGM-30/31 benchmark crate does not depend on ogma-frontend, ogma-compiler, ogma-interpreter or ogma-embedding. Its backend corpus is loaded from five pinned fixture JSON files; the matching JavaScript files are source references, not the source of those documents. The production Core IR -> native adapters -> real Runtime path is not implemented by the current proof.

The production Runtime exposes real callback registration and execution, but no native code from either candidate is currently executed through that production ABI. The current prototype C helpers must not be relabelled as production Runtime integration.

## OGM-100 consumer boundary

OGM-100 pins the cge-experiments Brick Breaker at commit 91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c, including scripts/game.ts and generated assets/game.js. OGM-100's objective and exclusions explicitly define it as an M2 portable-bytecode/interpreter pilot and exclude Native AOT, hybrid dispatch and native packaging.

The game source includes class-based state, Set-backed collections, object/array operations and host APIs. The current OGM-62 evidence does not report which functions from that exact consumer compile into production Core IR, which are eligible for each native backend, or which must remain on portable fallback. OGM-100's interpreter parity/performance result is useful consumer evidence, but is not a native AOT comparison.

## Mandatory gate audit

| Gate | State | Evidence and reason |
|---|---|---|
| Review M0 results and preserve their limitations | Partial / satisfied for review | OGM-30/31 records were reviewed; this decision preserves their scope and does not promote them to production evidence. |
| Same production-produced Core IR to both backends | Not met | The existing harness consumes five pre-authored fixture documents and profile-specific handwritten lowerings. It is not wired to ogma-compiler::compile output. |
| Same production Runtime helpers and host ABI | Not met | OGM-31/32 uses prototype helper shims and mock AOT dispatch. No candidate-generated code runs through the production embedding Runtime. |
| Representative consumer AOT eligibility and fallback | Not met | OGM-100 explicitly excludes Native AOT; no per-function eligibility/fallback report exists for the pinned Brick Breaker. |
| Calls, closures, dynamic objects, effects, exceptions and host boundary | Partial | The prototype exercises selected fixed shapes. It does not cover the required breadth under production semantics, nor generic lowering. |
| SIMD/vectorization comparison | Not met | No paired scalar production-Core-IR kernels, matched optimizer diagnostics, emitted machine-code inspection, vector-width/tail/guard analysis or target speedups are recorded. |
| Fair throughput- and size-oriented Release profiles | Not met | The M0 optimization settings differ, and the size-oriented paired profile was not measured. |
| Repeated paired/interleaved measurements and complete cost model | Partial | M0 stores repeated samples for selected prototype metrics; paired ordering, production compile/link costs, peak RSS, runtime memory/GC and deployment packaging are incomplete. |
| Explicit target matrix with real object/link/execute proof | Not met | Existing non-host target support is target lookup only. Actual evidence is Linux x86-64 only. |
| Physical low-/mid-range ARM64 evidence | Not met / conditional | No physical ARM64 measurement is present. Do not claim low-end ARM64 support. |
| ABI, exception, GC-root/safepoint and debug metadata feasibility | Partial | Prototype ABI and modeled roots/safepoints exist, but production ABI, machine-register roots/stack maps and native exception transitions are not verified. These remain connected to OGM-63/64/65/71/81 ownership boundaries. |
| Interpreter-only dependency isolation | Verified by source graph; regression guard added in this PR | ogma-interpreter and ogma-embedding normal dependencies do not include compiler/Core IR or native backend crates. Fast CI now enforces that separation. |
| Production backend crate/interface | Intentionally not added | The issue requires no production backend dependency or codegen crate for a NO-GO decision. |

## Why this is a hard NO-GO

The missing items are not cosmetic benchmark improvements. They determine whether native output preserves Ogma's observable semantics, whether calls and exceptions cross the real Runtime safely, whether allocated objects remain rooted at native safepoints, whether generated objects can actually be linked for supported products, and whether the selected backend works across the target matrix.

A codegen crate created now would freeze a production dependency before the only production Core IR/native execution path has been compared. It would also risk pulling backend implementation details into the portable runtime dependency graph. The smaller and safer outcome is to keep AOT unselected until the proof has the required inputs.

## Re-evaluation triggers

Reopen this decision when all of the following are available in one pinned, reproducible run:

1. Both candidate adapters accept byte-identical, verified FunctionDocument values emitted by the production frontend/compiler. Direct fixture-only cases remain explicitly labelled.
2. The compared subset uses identical production Runtime helpers, the same host ABI and the production interpreter as semantic oracle. Observable returns, Throw values, host traces, allocation/GC transitions and fallback decisions are compared.
3. The pinned Brick Breaker functions are enumerated by source/function identity and classified as native-eligible or portable-fallback, with the same consumer host API.
4. Both candidates are measured under documented, equivalent throughput- and size-oriented release goals, the same target triple/CPU baseline and paired/interleaved sampling. Raw samples, variance, compile/RSS/object/link/package/runtime costs are retained.
5. Scalar loop-shaped Core IR is used to compare LLVM auto-vectorization with Cranelift's actual auto-vectorization behaviour and separately measured explicit vector lowering. Machine code, guards, spills, tails, vector width and speedups are inspected without adding SIMD operations to canonical Core IR.
6. Every target called supported has real object emission, relocation, linking and execution evidence. ARM64 low-end support remains conditional until a physical low-/mid-range device has been measured.
7. Native roots/safepoints, exception transitions, debug metadata, toolchain/licensing/MSRV and cross-target limitations are documented against the owning production tasks.

Only after these gates pass should Ogma choose exactly one production backend and add the minimal build-time codegen crate. The rejected backend should remain a reference adapter, not a second production implementation.

## Scope boundary

This decision does not implement production Core IR lowering, native object emission/link orchestration, GC stack maps, debugger integration or broad interpreter/AOT equivalence. Those remain in their owning Linear tasks. It does not change the canonical Core IR, OGMB, Runtime or embedding ABI.

