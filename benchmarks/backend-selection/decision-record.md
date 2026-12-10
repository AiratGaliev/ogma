# OGM-62 — production native backend decision record

**Status:** NO-GO — production backend selection deferred; no production codegen crate or backend dependency is added.
**Decision date:** 2026-12-09
**Repository:** AiratGaliev/ogma
**Baseline revision audited:** 9a2f1ccbd45ed4e29eda01809de4a667ac572dfa
**Measured/evidence revision:** 7525bc35d9a68b7e5d16b8d6fbe068a5bf85f334
**Final verified CI run:** [48492432141](https://github.com/AiratGaliev/ogma/actions/runs/48492432141) (Fast CI, OGM-30 and OGM-31 all successful)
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

### OGM-62 bounded production-source rerun

The PR adds production source and consumer evidence while retaining the M0 fixture limits:

- `ogma-frontend::parse` -> `ogma-compiler::compile` -> a verified `FunctionDocument` for `benchmarks/backend-codegen/sources/ogm62-source-branch.js`.
- Both native adapters validate and lower only this exact no-argument Number/F64 branch profile. The compilation unit is also emitted as OGMB and run through the production register interpreter. Native Cranelift, native LLVM and the interpreter all return `11.0`.
- The adapters still use profile-specific lowering after verifying the production Core IR shape. This is not a general Core IR lowerer and does not exercise arbitrary source programs through native code.

The current OGM-30/31 run is [48492432141](https://github.com/AiratGaliev/ogma/actions/runs/48492432141), measured at source revision `7525bc35d9a68b7e5d16b8d6fbe068a5bf85f334`. Fast CI, OGM-30 and OGM-31 all passed on that exact head. Environment: Rust 1.100.0, LLVM/Clang 18.1.3, Linux x86-64, AMD EPYC 9V45 96-Core Processor, LLVM host target `generic`, 50,000 iterations/sample, 3 warmups and 101 samples.

The steady-state backend costs on this runner were:

| Metric | Cranelift | LLVM 18 | Reading |
|---|---:|---:|---|
| Native compile p50 | 292,185 ns | 4,121,920 ns | Cranelift ~14.11x lower |
| Native compile p95 | 313,718 ns | 4,295,473 ns | Same direction |
| Native link p50 | 46,881,395 ns | 47,396,867 ns | Nearly equal |
| Native link p95 | 48,950,058 ns | 48,459,956 ns | Nearly equal |
| Object size | 3,104 B | 3,368 B | Cranelift 7.8% smaller |
| Linked shared library | 30,632 B | 26,624 B | Cranelift 15.1% larger |

Runtime p50 per-call results remain mixed and close:

| Workload | Cranelift | LLVM 18 | Lower p50 |
|---|---:|---:|---|
| Dynamic add, normal completion | 1,195 ns | 1,212 ns | Cranelift |
| Dynamic add, Throw completion | 1,280 ns | 1,312 ns | Cranelift |
| Host call | 1,089 ns | 1,101 ns | Cranelift |
| JS add/call boundary | 302 ns | 297 ns | LLVM |
| Loop-carried JS add/to-number | 487 ns | 480 ns | LLVM |
| SSA branch | 74.1 ns | 73.4 ns | LLVM, effectively equal |
| Source-derived constant branch | 1.62 ns | 1.56 ns | LLVM |

The source-derived branch is constant and can be optimized aggressively; it is evidence that the bounded native and interpreter observations agree, not representative JavaScript throughput. The complete report includes raw samples and p50/p95/p99. Cranelift uses speed optimization and LLVM uses its default optimization; measurements are sequential, not interleaved; there is no paired size-oriented profile, peak compiler RSS, full application packaging cost, or production Runtime execution. Cold first-invocation measurements are one-off diagnostics and are not interchangeable with steady-state medians.

### SIMD/vectorization feasibility probe

The OGM-30 job now runs an explicit opt-in C microkernel probe (`dst[i] = a[i] * scale + b[i]`) alongside the fixture/source benchmark. It is a codegen capability probe, **not** canonical Core IR, JavaScript or TypedArray semantics.

| Variant | Vector width | p50 ns/element | p95 ns/element | p99 ns/element | Effective bandwidth |
|---|---:|---:|---:|---:|---:|
| LLVM auto | 8 × f64 / 512 bit | 0.1972 | 0.2150 | 0.2235 | 121.69 GB/s |
| LLVM scalar | scalar | 0.2980 | 0.3044 | 0.3073 | 80.55 GB/s |
| Cranelift explicit | 2 × f64 / 128 bit | 0.2389 | 0.2498 | 0.2584 | 100.44 GB/s |
| Cranelift scalar | scalar | 0.4537 | 0.4608 | 0.4628 | 52.90 GB/s |

The emitted-instruction scan found packed `vmulpd`/`vaddpd` in LLVM auto and explicit Cranelift F64X2 output, and no packed FP instructions in either scalar output. On this isolated kernel, explicit Cranelift F64X2 is ~1.90x faster than its scalar path; LLVM auto-vectorized is ~1.51x faster than LLVM scalar. LLVM auto is ~21% higher throughput than Cranelift F64X2 on this runner, but it emits 8-wide vectors versus Cranelift's 2-wide vector, so this is not a width-matched backend comparison.

The initial Cranelift F64X4 (256-bit) attempt failed in the x64 backend with `Unexpected SSA-value type: f64x4`; the successful Cranelift path is constrained to F64X2. Correctness passed exact f64-bit comparisons for lengths 0, 1, 2, 3, 4, 5, 7, 15, 16, 17 and 257, exercising vector loops and scalar tails. No alignment assumption is attached to either path. Inputs are contractually disjoint; no runtime overlap guard is emitted, and a production JS implementation would need to prove non-aliasing or add guards and portable fallback. The probe ran 101 samples with 3 warmups over 65,536 elements × 64 iterations per sample on this x86-64 host. Peak RSS and other targets were not measured.

This closes only a **bounded codegen microkernel feasibility probe**. It does not close the task's production SIMD gate: no identical scalar production-Core-IR kernel or JS Runtime/TypedArray semantics were measured, no production type/alias facts or guard costs were exercised, target widths differ, and no ARM64/other-target vectorization evidence exists. SIMD remains a hard partial production-selection gate.

### OGM-31 result on the same evidence revision

The OGM-31 artifact from run [48492432141](https://github.com/AiratGaliev/ogma/actions/runs/48492432141) completed with `all_equal=true` for eight observable cases across portable register, portable stack, Cranelift and LLVM. Normal/Throw completions and host-call traces match; all ten proof acceptance flags are true. The proof emitted and executed separate Linux x86-64 ELF objects (Cranelift 3,104 B; LLVM 3,368 B), while OGMB artifacts were independently verified before execution.

This remains the OGM-19/27/32 mock C ABI/value-store and modeled shadow-frame proof. It does not execute generated code through the production embedding Runtime or production collector and does not establish production machine-register stack maps.

### Pinned OGM-100 Brick Breaker audit

The exact pinned TypeScript source at `cge-experiments` revision `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c` is vendored and hashed. The production TypeScript frontend accepts it; `ogma-compiler::compile` emits 16 function documents; `compile_functions` creates 16 OGMB artifacts; and the production interpreter loads the complete module. The audit records per-function source identity, block/parameter/capture counts and an operation histogram (including `js.call`, `js.get_property`, `js.set_property`, closures, object spread and numeric/control-flow operations).

The Brick Breaker game lifecycle is not executed because the benchmark does not provide its EngineApi host implementation for entities, physics, input, audio and time. The bounded native probe reports `selection_status=not_assessed` and no eligible game functions; all 16 functions remain on portable OGMB/interpreter fallback. This is evidence of current source-to-portable coverage, not native eligibility or whole-game parity.

The full machine-readable summary is committed at `results/ogm62-evidence-summary.json`. The full OGM-30 raw JSON, generated Cargo lock, OGM-31 report, native objects and portable artifacts are preserved in Actions run [48381924672](https://github.com/AiratGaliev/ogma/actions/runs/48381924672) as downloadable artifacts (90-day CI retention).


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

The OGM-19/32 versioned C host-call table and OGM-27 shadow-frame/safepoint model remain mock proof components. No candidate-generated code is executed through the production `ogma-embedding` Runtime/Context host ABI. Production helper/GC costs, machine-code root maps and real exception transitions are not verified by this issue's harness.

## OGM-100 consumer boundary

OGM-100 pins the cge-experiments Brick Breaker at commit 91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c, including scripts/game.ts and generated assets/game.js. OGM-100's objective and exclusions explicitly define it as an M2 portable-bytecode/interpreter pilot and exclude Native AOT, hybrid dispatch and native packaging.

The game source includes class-based state, Set-backed collections, object/array operations and host APIs. The OGM-62 source audit now reports the exact upstream/source hashes, all 16 production-produced function documents, their per-function block/parameter/capture/operation summaries, 16 OGMB artifacts and successful complete-module load through the production interpreter. It does not execute the game lifecycle because its EngineApi implementation is absent from this harness. Native eligibility for those functions is explicitly `not_assessed`; no Brick Breaker function is promoted and all 16 remain on portable fallback. OGM-100's interpreter parity/performance result is useful consumer evidence, but is not a native AOT comparison.

## Mandatory gate audit

| Gate | State | Evidence and reason |
|---|---|---|
| Review M0 results and preserve their limitations | Verified | Historical OGM-30/31 reports and caveats were reviewed; OGM-62 repeats key comparisons without relabelling M0 mock evidence as production Runtime evidence. |
| Same production-produced Core IR to both backends | Partial | Both adapters consume the same single verified production-produced FunctionDocument for one restricted Number/F64 branch profile; five other measured cases remain pre-authored fixture profiles. This is not general Core IR lowering. |
| Same production Runtime helpers and host ABI | Not met | OGM-31/32 uses mock ABI/value-store helpers and modeled shadow frames. The OGM-62 production-source branch uses the production interpreter only as its oracle; generated code is not invoked through the production embedding Runtime. |
| Representative consumer source coverage and fallback | Partial | The pinned Brick Breaker source compiles to 16 Core IR documents and 16 loadable OGMB artifacts. The game lifecycle is not executed; per-function native eligibility is not assessed; all 16 functions remain on portable fallback. |
| Calls, closures, dynamic objects, effects, exceptions and host boundary | Partial | Eight OGM-31 observation cases cover selected branch/loop/Throw/call/host-call profiles with matching traces; Brick Breaker inventory exposes dynamic object/call/closure operations but is not native-executed. General language lowering is not present. |
| SIMD/vectorization comparison | Not met | No paired scalar production-Core-IR kernels, LLVM vectorizer diagnostics, Cranelift auto-vectorization evidence, emitted machine-code vector audit, vector-width/tail/guard analysis or target speedups are recorded. |
| Fair throughput- and size-oriented Release profiles | Not met | OGM-62 measured Cranelift speed vs LLVM default at one Release configuration. A paired size-oriented profile was not run. |
| Repeated samples and complete cost model | Partial | 101 samples and raw per-workload distributions exist for compile/link/runtime on one runner. Samples are sequential rather than interleaved; no compiler peak RSS, whole-consumer runtime, runtime memory/GC or complete package cost model exists. |
| Explicit target matrix with real object/link/execute proof | Not met | Native objects were emitted/linked/executed only for x86-64 Linux. Other targets and linkers are not validated. |
| Physical low-/mid-range ARM64 evidence | Not met / conditional | No physical ARM64 device measurement exists. Do not claim verified low-end ARM support. |
| ABI, exception, GC-root/safepoint and debug metadata feasibility | Partial | OGM-31/32 validates mock ABI callbacks, explicit completions, modeled roots/safepoints, cancellation and fallback; production ABI integration, machine-register stack maps, collector transitions, general exception lowering and native debug information remain unverified. These remain connected to OGM-63/64/65/69/70/71/81 ownership boundaries. |
| Interpreter-only dependency isolation | Verified | Benchmark-only dependencies include compiler/Core IR/interpreter for this evidence harness, but normal `ogma-interpreter` and `ogma-embedding` dependency profiles remain free of compiler/Core IR/native codegen. Fast CI verifies this boundary. |
| Production backend crate/interface | Intentionally not added | The outcome is an explicit NO-GO. No production backend dependency, codegen crate or backend-specific Core IR contract is introduced. |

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
