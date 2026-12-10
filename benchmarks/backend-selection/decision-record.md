# OGM-62 — production native backend decision record

**Status:** NO-GO — production backend selection deferred; no production codegen crate or backend dependency is added.
**Decision date:** 2026-12-10
**Repository:** AiratGaliev/ogma
**Baseline revision audited:** 9a2f1ccbd45ed4e29eda01809de4a667ac572dfa
**Historical M0 evidence revision:** 3f9c58e490b4858642439232e5624cd5c5de9a4a
**Latest measured source revision:** `d0043e2a5cb75ededc045faf97c20b94aa6614c7`
**Final verified CI run:** [48590455762](https://github.com/AiratGaliev/ogma/actions/runs/48590455762) (Fast CI, OGM-30 and OGM-31 all successful)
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

### Previous OGM-62 bounded production-source rerun (historical)

The latest verified run is [48542290666](https://github.com/AiratGaliev/ogma/actions/runs/48542290666), measured on exact source revision `52e76edb048051b756977e578c1ed9e847f85c62`. Fast CI, OGM-30 and OGM-31 all passed on that head.

The production-source branch path remains deliberately narrow: `ogma-frontend::parse` -> `ogma-compiler::compile` -> one verified `FunctionDocument` for `ogm62-source-branch.js`. Both native adapters lower only this no-argument Number/F64 branch profile. Cranelift, LLVM and the production register interpreter return `11.0`. This is shape-specific profile lowering, not a general Core IR native compiler.

Environment: Rust 1.100.0, LLVM/Clang 18.1.3, Linux x86-64, Intel Xeon 6975P-C, LLVM target CPU `graniterapids`, 50,000 iterations/sample, 3 warmups and 101 samples. Cranelift uses `opt_level=speed`; LLVM uses its default optimization level; both use PIC and the same reported host CPU/features.

| Steady-state metric | Cranelift | LLVM 18 | Interpretation |
|---|---:|---:|---|
| Native compile p50 | 409,348 ns | 5,143,877 ns | Cranelift ~12.57x lower |
| Native compile p95 | 426,365 ns | 5,202,650 ns | Same direction |
| Native compile p99 | 430,361 ns | 5,220,930 ns | Same direction |
| Native link p50 | 48,223,128 ns | 47,451,149 ns | Cranelift ~1.6% slower |
| Native link p95 | 48,891,168 ns | 48,290,083 ns | Close |
| Native link p99 | 49,123,475 ns | 48,660,593 ns | Close |
| Object size | 3,104 B | 3,368 B | Cranelift 7.8% smaller |
| Linked shared library | 30,632 B | 26,624 B | Cranelift 15.1% larger |

Runtime p50 per-call results remain close and mixed:

| Workload | Cranelift | LLVM 18 | Lower p50 |
|---|---:|---:|---|
| Core IR dynamic add, normal completion | 1,377 ns | 1,386 ns | Cranelift |
| Core IR dynamic add, Throw completion | 1,502 ns | 1,512 ns | Cranelift |
| Core IR host call | 1,252 ns | 1,248 ns | LLVM |
| Core IR JS add/call boundary | 397 ns | 400 ns | Cranelift |
| Core IR loop JS add/to-number | 575 ns | 582 ns | Cranelift |
| Core IR SSA branch | 90.9 ns | 91.2 ns | Nearly equal |
| Direct dynamic completion helper | 1,192 ns | 1,187 ns | LLVM |
| Direct host helper | 1,056 ns | 1,053 ns | LLVM |
| Direct JS add number helper | 3.16 ns | 3.25 ns | Cranelift |
| Source-derived constant branch | 1.54 ns | 1.03 ns | LLVM |

The source-derived branch is constant and optimized aggressively; it proves a bounded observation match, not representative JavaScript throughput. Compile/link samples are sequential rather than interleaved, and candidates use different optimizer defaults. There is no paired size-oriented profile, peak compiler RSS or complete application/consumer/package cost model. Cold first-invocation measurements are single diagnostics (Cranelift compile/link 868,571/322,474,286 ns; LLVM 521,594,791/49,173,423 ns), not steady-state distributions.

### SIMD/vectorization feasibility probe

The OGM-30 job runs an explicit C microkernel `dst[i] = a[i] * scale + b[i]`; this is a codegen feasibility test, **not** canonical Core IR, JavaScript or TypedArray semantics.

| Variant | Vector width | p50 ns/element | p95 | p99 | Effective bandwidth |
|---|---:|---:|---:|---:|---:|
| LLVM auto-vectorized | 4 × f64 / 256 bit | 0.2223 | 0.2285 | 0.2310 | 107.96 GB/s |
| LLVM scalar | Scalar | 0.3734 | 0.3792 | 0.3833 | 64.27 GB/s |
| Cranelift explicit F64X2 | 2 × f64 / 128 bit | 0.2773 | 0.2867 | 0.2994 | 86.54 GB/s |
| Cranelift scalar CLIF | Scalar | 0.5248 | 0.5295 | 0.5334 | 45.73 GB/s |

Clang 18 `-O3 -march=native` reports vectorization width 4 and interleave count 4. Machine-code inspection found packed `vmulpd`/`vaddpd` in LLVM auto-vectorized and Cranelift explicit F64X2 outputs; neither scalar output contains packed FP instructions. LLVM auto is ~1.68x faster than its scalar path; Cranelift explicit F64X2 is ~1.89x faster than Cranelift scalar. LLVM auto throughput is ~1.25x the Cranelift explicit path, but widths differ (4 lanes vs 2), so this is not a width-matched backend comparison.

Cranelift 0.137.2 x64 accepted F64X2; an initial F64X4 attempt was rejected as an unsupported SSA value type. All four variants passed exact f64-bit checks for lengths `0, 1, 2, 3, 4, 5, 7, 15, 16, 17, 257`. Buffers are contractually disjoint; no runtime alias guards are emitted. A production JS path must prove non-aliasing or add guards and portable fallback.

This closes a **bounded codegen microkernel probe only**. It does not close the production SIMD gate: no identical scalar production-Core-IR kernel or JS TypedArray semantics were measured; no production type/alias facts or guard costs were exercised; vector widths differ; and no ARM64/other-target evidence exists. Canonical Core IR is unchanged; no JS SIMD API was added; the production interpreter remains the only production execution path.

### OGM-31 result on the same evidence revision

The OGM-31 artifact from run [48542290666](https://github.com/AiratGaliev/ogma/actions/runs/48542290666) completed with `all_equal=true` for eight observable cases across portable register, portable stack, Cranelift and LLVM. Normal/Throw completions and host-call traces match; all ten proof acceptance flags are true. Separate Linux x86-64 ELF objects were emitted and executed (Cranelift 3,104 B; LLVM 3,368 B).

This remains the OGM-19/27/32 mock C ABI/value-store and modeled shadow-frame proof. It does not execute generated code through the production embedding Runtime or production collector and does not establish production machine-register stack maps.

### Pinned OGM-100 Brick Breaker audit

The exact pinned TypeScript source at \`cge-experiments\` revision \`91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c\` is vendored and hashed. The production TypeScript frontend accepts it; \`ogma-compiler::compile\` emits 16 function documents; \`compile_functions\` creates 16 OGMB artifacts; and the production interpreter loads the complete module. The fail-closed benchmark gate requires all 16 functions at each stage, and rejects accidental native promotion.

The game lifecycle is not executed because the benchmark does not provide its EngineApi host implementation for entities, physics, input, audio and time. Native eligibility is \`not_assessed\`; no Brick Breaker functions are promoted and all 16 remain on portable OGMB/interpreter fallback. This is source-to-portable coverage, not native eligibility or whole-game parity.

The previous OGM-30/OGM-31 run 48542290666 remains historical. The latest reports, raw sample arrays, generated code and proof artifacts are preserved in workflow [48590455762](https://github.com/AiratGaliev/ogma/actions/runs/48590455762): OGM-30 artifact [16426921822](https://github.com/AiratGaliev/ogma/actions/runs/48590455762/artifacts/16426921822) and OGM-31 artifact [16427520074](https://github.com/AiratGaliev/ogma/actions/runs/48590455762/artifacts/16427520074), each with 90-day retention. The committed `ogm62-raw-samples.json.gz` remains historical from run 48498285503 / revision `3f9c58e490b4858642439232e5624cd5c5de9a4a`; latest raw arrays are in the OGM-30 artifact. The exact standalone Cargo lock remains committed; SHA-256 values and verification commands are in the evidence manifest.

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

The OGM-62 benchmark crate now has isolated path dependencies on `ogma-frontend`, `ogma-compiler`, `ogma-core-ir`, `ogma-interpreter` and `ogma-runtime`. This does not change the normal dependencies of `ogma-interpreter` or `ogma-embedding`: Fast CI verifies that the interpreter-only dependency path still excludes compiler/Core IR/native codegen. The production-source branch probe described above proves one narrow source -> Core IR -> native profile -> production interpreter observation path.

The five legacy backend adapters still consume pre-authored Core IR fixture documents and use exact-profile handwritten lowering. The source-derived probe validates one production compiler document's shape and extracts its numeric constants/branch edges before producing its shape-specific native functions. This is deliberately not described as generic production Core IR lowering. The Brick Breaker audit proves frontend/compiler/OGMB/interpreter loadability only; it does not run game logic or test native functions against the production host environment.

The OGM-19/32 versioned C host-call table and OGM-27 shadow-frame/safepoint model remain mock proof components. The latest OGM-62 run adds a separate, bounded child-process feasibility probe that executes one generated no-argument Number/F64 native function through a registered production `ogma-embedding` host callback and forces collection using the production C ABI. This does not replace the mock proof suite or establish direct Runtime-native dispatch, native frame/root lifecycle, compiler-inserted machine-code stack maps, production exception transitions or a complete production helper/GC cost model.

## OGM-100 consumer boundary

OGM-100 pins the cge-experiments Brick Breaker at commit 91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c, including scripts/game.ts and generated assets/game.js. OGM-100's objective and exclusions explicitly define it as an M2 portable-bytecode/interpreter pilot and exclude Native AOT, hybrid dispatch and native packaging.

The game source includes class-based state, Set-backed collections, object/array operations and host APIs. The OGM-62 source audit now reports the exact upstream/source hashes, all 16 production-produced function documents, their per-function block/parameter/capture/operation summaries, 16 OGMB artifacts and successful complete-module load through the production interpreter. It does not execute the game lifecycle because its EngineApi implementation is absent from this harness. Native eligibility for those functions is explicitly `not_assessed`; no Brick Breaker function is promoted and all 16 remain on portable fallback. OGM-100's interpreter parity/performance result is useful consumer evidence, but is not a native AOT comparison.

## Latest OGM-62 production Runtime/ABI feasibility run

The latest code/evidence revision is `d0043e2a5cb75ededc045faf97c20b94aa6614c7`. Fast CI, OGM-30 and OGM-31 all passed in [workflow 48590455762](https://github.com/AiratGaliev/ogma/actions/runs/48590455762). This run supersedes the older OGM-62 measurements above for current evidence; the M0 and 48542290666 records remain historical.

### Production Runtime path

The benchmark now builds `ogma-production-runtime-probe` as a separate executable. It is separate because the M0 mock OGM-19 proof crate and production `ogma-embedding` export identical canonical ABI C symbol names and cannot be linked into one process. The main harness passes the exact backend shared library and the same production-compiler OGMB artifacts to the child process.

For each backend, the probe:
1. Creates a production `Engine -> Runtime -> Context` and loads the same compiler-produced OGMB module.
2. Registers a production ABI-v1 host callback with `Context::register_c_host_function` and creates a Function value with `Context::create_host_function`.
3. Passes that Function to the compiler-produced JavaScript wrapper as an explicit argument (no unresolved global is used).
4. Enters the backend shared-library function, creates the callback result with `ogma_context_create_number`, forces `ogma_context_collect_unrooted` while the callback-scoped result handle is live, and returns the normal completion.
5. Compares the result bit-for-bit with the production interpreter and verifies callback/collection accounting.

Both Cranelift and LLVM return `11.0`, matching the production interpreter. Each records 104,001 callback invocations and 104,001 forced collections: one pre-timing validation call plus 104,000 measured calls (3 warmups + 101 samples × 1,000 iterations). This is genuine production embedding ABI/GC feasibility evidence for one narrow host-call route.

| Route | Cranelift p50 / p95 / p99 | LLVM p50 / p95 / p99 |
|---|---:|---:|
| Direct production interpreter, ns/call | 2,084.837 / 2,368.959 / 2,490.119 | 2,083.849 / 2,312.406 / 2,437.562 |
| Native function through JS wrapper + production host ABI, ns/call | 11,408.159 / 11,749.456 / 11,834.101 | 11,820.633 / 12,895.748 / 13,589.512 |

The timing paths are not equivalent: native execution includes JavaScript wrapper dispatch and the production C host callback, while the reference is a direct interpreter call. These figures measure bridge overhead and callback/GC feasibility; they must not be presented as an AOT speed comparison or as evidence of direct native Runtime dispatch.

### Latest backend/SIMD measurements

Environment: Linux 7.0.0-1020-azure, AMD EPYC 9V74, Rust 1.100.0, LLVM/Clang 18.1.3, target `x86_64-unknown-linux-gnu`, LLVM CPU `znver4`; 3 warmups and 101 samples. Cranelift used speed optimization and LLVM its default optimization profile.

| Metric | Cranelift | LLVM 18 |
|---|---:|---:|
| Compile p50 | 476,277 ns | 5,249,119 ns |
| Compile p95 / p99 | 504,409 / 533,573 ns | 5,397,140 / 5,747,330 ns |
| Link p50 | 55,440,665 ns | 55,425,475 ns |
| Object size | 3,104 B | 3,368 B |
| Shared library size | 30,632 B | 26,624 B |

Cranelift's exact-profile adapter compile p50 is about 11.02× lower; its object is 7.8% smaller. Link p50 is effectively equal; its shared library is 15.1% larger. This remains an exact-profile comparison, not a broad application/compiler workload result.

The separate C SIMD microkernel reports LLVM auto-vectorization at 8 f64 lanes (p50 0.2594 ns/element) and Cranelift explicit F64X2 at 2 lanes (0.4130), with scalar baselines 0.3449 and 0.8223 respectively. Correctness passes bit-exactly across 11 buffer lengths. The widths are not matched, no runtime alias guards are present, and this is not Core IR/JavaScript/TypedArray semantics.

### Revised interpretation

The production Runtime probe raises the production host-ABI gate from `not_met` to **partial**. It does not make it verified: this is one no-argument Number/F64 profile routed through a JavaScript wrapper and host callback. It does not implement general native dispatch, native frame lifecycle, compiler-inserted root maps/stack maps, production exception/debug transitions or full Runtime semantics.

The decision therefore remains **NO-GO**. No production backend is selected and no production backend dependency or codegen crate is added. The outstanding hard gates remain general production Core IR lowering, direct Runtime native dispatch and native roots/stack maps, representative Brick Breaker execution/per-function eligibility, matched throughput/size profiles, peak compiler RSS/full cost model, production SIMD/TypedArray semantics, cross-target object/link/execute and physical low-/mid-range ARM64 evidence. See the updated `gate-matrix.json` for the gate-by-gate status and reopening conditions.

## Mandatory gate audit

| Gate | State | Evidence and reason |
|---|---|---|
| Review M0 results and preserve their limitations | Verified | Historical OGM-30/31 reports and caveats were reviewed; OGM-62 repeats key comparisons without relabelling M0 mock evidence as production Runtime evidence. |
| Same production-produced Core IR to both backends | Partial | Both adapters consume the same single verified production-produced FunctionDocument for one restricted Number/F64 branch profile; five other measured cases remain pre-authored fixture profiles. This is not general Core IR lowering. |
| Same production Runtime helpers and host ABI | Partial | The latest OGM-62 child-process probe loads the same compiler-produced OGMB module into production `Engine -> Runtime -> Context`; the registered host Function invokes the generated Cranelift/LLVM function, returns a Number with `ogma_context_create_number`, and forces production collection with `ogma_context_collect_unrooted`. Both return 11.0 and pass 104,001 callbacks/collections per backend. It is still one exact-profile JS-wrapper/host-callback route, not direct Runtime-native dispatch, general lowering or native frame/stack-map integration. |
| Representative consumer source coverage and fallback | Partial | The pinned Brick Breaker source compiles to 16 Core IR documents and 16 loadable OGMB artifacts. The game lifecycle is not executed; per-function native eligibility is not assessed; all 16 functions remain on portable fallback. |
| Calls, closures, dynamic objects, effects, exceptions and host boundary | Partial | Eight OGM-31 observation cases cover selected branch/loop/Throw/call/host-call profiles with matching traces; Brick Breaker inventory exposes dynamic object/call/closure operations but is not native-executed. General language lowering is not present. |
| SIMD/vectorization comparison | Partial | The latest C microkernel probe reports LLVM width-8 auto-vectorization (p50 0.2594 ns/element) and Cranelift explicit F64X2 (0.4130), with scalar baselines 0.3449/0.8223. It is not production Core IR/JS/TypedArray semantics, widths are not matched, no alias guards exist and only x86-64 ran; the production SIMD gate remains unmet. |
| Fair throughput- and size-oriented Release profiles | Not met | OGM-62 measured Cranelift speed vs LLVM default at one Release configuration. A paired size-oriented profile was not run. |
| Repeated samples and complete cost model | Partial | 101 samples and raw per-workload distributions exist for compile/link/runtime on one runner. Samples are sequential rather than interleaved; no compiler peak RSS, whole-consumer runtime, runtime memory/GC or complete package cost model exists. |
| Explicit target matrix with real object/link/execute proof | Not met | Native objects were emitted/linked/executed only for x86-64 Linux. Other targets and linkers are not validated. |
| Physical low-/mid-range ARM64 evidence | Not met / conditional | No physical ARM64 device measurement exists. Do not claim verified low-end ARM support. |
| ABI, exception, GC-root/safepoint and debug metadata feasibility | Partial | OGM-31/32 validates mock ABI callbacks, explicit completions, modeled roots/safepoints, cancellation and fallback; production ABI integration, machine-register stack maps, collector transitions, general exception lowering and native debug information remain unverified. These remain connected to OGM-63/64/65/69/70/71/81 ownership boundaries. |
| Interpreter-only dependency isolation | Verified | Benchmark-only dependencies include compiler/Core IR/interpreter for this evidence harness, but normal `ogma-interpreter` and `ogma-embedding` dependency profiles remain free of compiler/Core IR/native codegen. Fast CI verifies this boundary. |
| Production backend crate/interface | Intentionally not added | The outcome is an explicit NO-GO. No production backend dependency, codegen crate or backend-specific Core IR contract is introduced. |



**Target evidence boundary:** this run emitted, linked and executed native objects only for `x86_64-unknown-linux-gnu` on the CI host. This is proof-host evidence, not a production support commitment. AArch64 Linux, Windows MSVC and macOS targets were not object/link/execute verified; no low-/mid-range physical ARM64 device was measured, and no production target is claimed.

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
