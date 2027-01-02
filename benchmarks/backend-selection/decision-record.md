# OGM-62 — production native backend decision record

**Status:** NO-GO — reaffirmed 2026-12-26 after exact-head Fast CI #2073 and OGM-62/64 evidence; no production backend or codegen dependency is selected.
**Decision/evidence refresh date:** 2026-12-26
**Repository:** AiratGaliev/ogma
**Latest audited PR code/evidence head:** `380d6c2b468ac64731dba52c19e876dbb5d56944` (PR #83; exact-head Fast CI #2073 and Rustfmt snapshot #8 passed)
**Historical 2026-12-14 baseline:** `8c256479cfde5aa6e03f9c5748098e771657dbe6`
**Historical M0 evidence revision:** 3f9c58e490b4858642439232e5624cd5c5de9a4a
**Historical M0 comparative benchmark revision:** `866bfb74fb2f112830a0b10b45ef00cc40402253`
**Latest exact-head validation:** [Fast CI #2073](https://github.com/AiratGaliev/ogma/actions/runs/51834198176) passed on PR #83 head `380d6c2b468ac64731dba52c19e876dbb5d56944`; [Rustfmt snapshot #8](https://github.com/AiratGaliev/ogma/actions/runs/51834198230) also passed. OGM-62 selection/SIMD/DWARF5, OGM-31, OGM-65/66/67/68, OGM-69, Fast CI and all three OGM-64 target jobs passed.
**Current reassessment:** `benchmarks/backend-selection/reassessment-2026-12-25.md` (PR #83 branch `feat/ogm-52-m3-production-aot-hybrid`)
**M0 measured source revision:** 459305265372347befba90a1e3b3db2c0b4d7dfb


## Current reassessment — 2026-12-26

The 2026-12-20 report below is historical and is superseded by [reassessment-2026-12-25.md](reassessment-2026-12-25.md). The decision remains **NO-GO**. Exact-head PR #83 workflow [#2073](https://github.com/AiratGaliev/ogma/actions/runs/51834198176) passed on `380d6c2b468ac64731dba52c19e876dbb5d56944`. On 2026-12-24 the initial product target scope was approved as x86_64 Windows/MSVC, Linux/GNU and Intel macOS; AArch64 remains portable-only initially. OGM-64 linked and executed both candidates in the real Rust Runtime host on all three approved x64 triples at ABI 1.6.0, using generic x86-64/SSE2 and disabling host AVX. This closes the bounded x64 target-feasibility gap but does not declare production support.

The OGM-62 artifact [17869857324](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17869857324) reports the independent-value Core IR kernel and the frontend-produced `sumFiveMapped` loop separately. On the independent register-only kernel, Cranelift F64X2 is effectively tied with Cranelift scalar (p50 3.0645 vs 3.0648 ns/call); LLVM O2 is about 10% faster at p50 but emits no packed instructions for that kernel. The synthetic loop-carried CFG passes eight bitwise parity cases without vectorization. The source-produced loop now has a single guarded backend-neutral plan consumed by both candidates and completed Cranelift/LLVM native A/B execution.

The shared and Cranelift-candidate lowerers now produce the same verified executable plan for `sumFiveMapped`. A typed `EveryArgumentIsNumber` guard, dominating F64 initialization for mutable Dynamic/Boxed locals, and proven F64 loads/stores admit the guarded profile while the unguarded lowerer remains fail-closed. Dynamic/Boxed return signatures infer F64 or GcRef only when every actual return value agrees; mixed/bare/unknown returns stay portable. Runtime guard misses continue through the original OGMB body. The native source-loop A/B calls unpolled F64 entries directly and excludes Runtime registry/argument guards, per-CFG poll callbacks and portable fallback costs. LLVM O2 p50 is 2.2349 ns/call versus Cranelift 8.0930 ns/call, with LLVM compile time about 707 ms versus 0.262 ms for Cranelift. A separate Cranelift application candidate was linked/executed for four polling-ABI cases (14 work units per poll under a limit of 64); equivalent LLVM application polling remains unproven. The pinned Brick Breaker remains 0/16 generally AOT-eligible; a separate source-derived paddle host-slice test passed in a packaged hybrid Runtime with its wrapper portable, not the full game lifecycle. DWARF5 function/entry-line feasibility passed for all three variants, without variable locations/CFI/debugger stepping.

The remaining selection blockers are full representative consumer AOT coverage and the paired compile/runtime/memory/GC/helper/boxing/package cost model, actual Runtime guard/poll/dispatch costs, production-relevant memory/TypedArray SIMD, and deeper production debugger/unwind evidence. No production backend or codegen dependency is introduced. OGM-62 remains In Progress while PR #83 is Draft/Open and unmerged; OGM-52 remains blocked by OGM-62.

## Historical reassessment — 2026-12-14

**Decision: NO-GO remains.** The explicit reopening condition has been met: OGM-64 object/link evidence and OGM-65 native GC-root/safepoint evidence are both complete and merged; OGM-63 has also delivered a bounded common Core IR lowering proof. These results materially reduce uncertainty, but do not establish the product correctness and target coverage required to select exactly one production backend. No production codegen crate or backend dependency is added.

### New evidence reviewed

| Work | Merged revision on `dev` | Verified evidence | Boundaries |
|---|---|---|---|
| [OGM-63 / PR #68](https://github.com/AiratGaliev/ogma/pull/68) | `bffb4a37c5d817303f48fdb622657e4d9a426c98` (head `0ea7c6a6acdffd7a30bae63dc44a427b55f46b9f`) | [CI 48962775055](https://github.com/AiratGaliev/ogma/actions/runs/48962775055), artifacts [16612176580](https://github.com/AiratGaliev/ogma/actions/runs/48962775055/artifacts/16612176580) and [16612410713](https://github.com/AiratGaliev/ogma/actions/runs/48962775055/artifacts/16612410713). Eight native function profiles, 12 explicit portable fallbacks, exact Cranelift/LLVM/interpreter checksum parity; nine dynamic/add/property/element helper cases, with 5 × 20,000 direct generic Runtime helper samples. | This is a bounded verified subset. Generic `js.add`, property/element operations without proven guards, calls, closures, host calls, async and local exception-handler cases retain portable fallback where needed. Direct Heap helper measurements are not native-to-Runtime FFI trampoline measurements. |
| [OGM-64 / PR #69](https://github.com/AiratGaliev/ogma/pull/69) | `4fb25d937b88f3a472076600af6900a8e1e66bf9` (head `b2d782bcaf894073e948334490b954f7e3fc0a08`) | [CI 49117848283](https://github.com/AiratGaliev/ogma/actions/runs/49117848283), artifact [16677622434](https://github.com/AiratGaliev/ogma/actions/runs/49117848283/artifacts/16677622434). Both candidates deterministically emitted relocatable objects, validated manifests, linked Cargo-managed Rust hosts and executed through `Engine → Runtime → Context`; both returned `7,5` on `x86_64-unknown-linux-gnu`, Runtime ABI 1.0.0. | Cranelift 0.137.2 object: 640 B, 5 sections, 2 symbols, 0 relocations. LLVM 18.1.3/Inkwell 0.11.0 object: 776 B, 6 sections, 2 symbols, 1 relocation. These tiny objects are ABI smoke evidence, not representative application size or production linker coverage. |
| [OGM-65 / PR #70](https://github.com/AiratGaliev/ogma/pull/70) | `8c256479cfde5aa6e03f9c5748098e771657dbe6` (head `118c14457f9373b8068e74b5b201e2f8bb783598`) | [CI Fast 49366079988](https://github.com/AiratGaliev/ogma/actions/runs/49366079988), artifact [16796577735](https://github.com/AiratGaliev/ogma/actions/runs/49366079988/artifacts/16796577735). Real Runtime Heap/mark-sweep integration now provides native shadow roots, validated descriptors, precise safepoint maps and frame lifecycle; embedding ABI 1.1 adds optional native-root helpers. Both candidate hosts passed allocation and constrained CFG-join proofs: 5 allocation safepoints, 10 CFG maps, 4 root transfers, 24 collections and 74 reclaimed objects. | Two synchronous profiles only. No arbitrary CFG or async-suspension proof; native exception/continuation handoffs without Runtime adapters still fail closed. OGM-66 owns general cross-tier calls and exception routing. |

### Updated hard-gate assessment

| Gate | Current state | Evidence / remaining limitation |
|---|---|---|
| Same production Core IR to both candidates | **Verified for OGM-63 bounded subset; broader coverage partial** | Common verified plan reaches both emitters and matches interpreter results. Unsupported dynamic/call/exception cases remain fallback. |
| Real object emission, relocation, link and execution | **Verified on x86-64 Linux only** | OGM-64 closes the old host-link proof gap; Windows, macOS and ARM64 remain unverified. |
| Runtime-managed native roots and safepoints | **Verified for OGM-65 allocation and CFG-join profiles; general lifecycle partial** | Actual collector integration is proven for bounded synchronous profiles, not arbitrary native execution. |
| Native/interpreter calls, exceptions and reentrancy | **Not met for general hybrid dispatch** | OGM-65 validates callback cleanup on normal return, Throw, transport error and C-unwind panic. General cross-tier transitions and native exception/continuation adapters remain fail-closed; OGM-66 is Todo. |
| Product target matrix | **Not met** | Architecture direction is Windows, Linux, macOS and ARM64, but exact supported triples/ABIs/minimum CPU baselines are not ratified. Only `x86_64-unknown-linux-gnu` has object/link/execute evidence. |
| Brick Breaker consumer lifecycle and AOT eligibility | **Partial; per-function classifier added** | The historical OGM-100 report left 16 pinned functions unassessed. The task-scoped OGM-62 runner recompiles the identical TypeScript source through the production frontend/compiler and classifies each function with the OGM-63 lowerer. Native EngineApi/Runtime consumer execution is still absent. |
| SIMD/vectorization over scalar Core IR | **Bounded Core IR and typed loop probes added** | One verified scalar Core IR plan feeds Cranelift scalar, explicit F64X2 and LLVM O2. The production-frontend TypeScript loop remains on portable OGMB because its generated Core IR includes Dynamic/Boxed entry facts and lexical-environment operations; its interpreter results are checked against the unrolled scalar fixture. A separate verifier-accepted typed Core IR loop-carried fixture is measured natively by Cranelift scalar and LLVM O2 with bitwise interpreter equivalence. TypedArray memory alias/type guards and broad JS SIMD semantics are not claimed. |
| Paired performance and total cost | **Partial** | OGM-30 has 101-sample compile/link profiles and isolated RSS for its bounded corpus. There is no whole-consumer native runtime/GC/heap/package comparison using the OGM-64/65 pipeline. |
| Native debug metadata and debugger feasibility | **Bounded DWARF5 feasibility added; production integration open** | Gimli emits function DIE/entry-line companion objects for both candidates, which are linked and inspected with `llvm-dwarfdump-18`. Variable locations, inline chains, CFI/unwind and debugger integration remain with OGM-69/70. |
| Interpreter-only dependency isolation | **Verified** | Fast CI dependency-profile checks pass; neither candidate is introduced into the portable interpreter/runtime path. |

### Why neither candidate is selected

Cranelift remains the stronger compile-time candidate in the bounded OGM-30 benchmark (compile p50 about 0.571–0.575 ms versus LLVM about 5.009–5.010 ms). That does not establish superior whole-application AOT performance: paired link intervals overlap, runtime fixtures are mixed, and OGM-63/64/65 provide bounded correctness and feasibility evidence rather than a paired end-to-end consumer performance comparison. The OGM-64 object sizes are from one tiny ABI smoke function.

The architecture document describes Windows/Linux/macOS and ARM64 as the platform direction. OGM-64 explicitly records that the initial product target matrix is not approved. One Linux x86-64 proof cannot justify a production choice against an unresolved matrix. OGM-65 closes a major native GC-root gap but does not prove general cross-tier exception/continuation routing. OGM-66, OGM-71/81, OGM-69/70 and the consumer/SIMD/whole-cost gates remain unresolved.

Correctness and required-target support are hard gates, not tradeable score inputs. Selecting Cranelift solely for compile-time advantage or LLVM solely for its optimizing mid-end would be premature. Keep both isolated as evidence candidates and retain backend-neutral Core IR plus portable OGMB/interpreter as the production path.

### Next evidence required

1. Ratify the target matrix and obtain object/relocation/link/execute evidence for every claimed target; keep low-/mid-range ARM64 conditional until physical-device measurements exist.
2. Complete OGM-66 native/interpreter transitions, closure/environment lifetime, reentrant callbacks and exception/completion propagation.
3. Complete OGM-71/81 interpreter/AOT semantic equivalence, negative coverage and target-specific CI.
4. Run the pinned Brick Breaker lifecycle through its real host-backed EngineApi and determine per-function native eligibility.
5. Compare LLVM auto-vectorization and Cranelift vector lowering on identical scalar Core IR kernels, including machine code, numeric/tail correctness and alias/type guards.
6. Measure whole-consumer compile/link/runtime latency, RSS/heap/GC/helper/boxing costs and shipped package footprint on ratified targets.
7. Complete native debug metadata feasibility (OGM-69) and document toolchain, licensing, MSRV and maintenance constraints.

**Implementation consequence: NO-GO.** Do not add a production codegen crate, production backend dependency or backend-specific Core IR/Runtime contract. Neither candidate is declared technically unsuitable; neither currently passes the project's complete hard gates.


## Historical assessment (2026-12-11; superseded by the reassessment above)

The following historical evidence record and gate audit preserve the exact state known on 2026-12-11. Its then-open OGM-63/64/65 items are superseded by the current reassessment; original M0 measurements and their limitations remain valid.

## Historical decision (2026-12-11)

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

An earlier OGM-62 screening run [48542290666](https://github.com/AiratGaliev/ogma/actions/runs/48542290666) measured source revision `52e76edb048051b756977e578c1ed9e847f85c62`; it is superseded by the latest production Runtime/ABI evidence below.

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

The game lifecycle is not executed because the benchmark does not provide its EngineApi host implementation for entities, physics, input, audio and time. The historical OGM-100 report therefore left eligibility `not_assessed`; the separate OGM-62 task probe now adds per-function classification via the OGM-63 lowerer. That classification is not a native game run or whole-game parity.

Run 48601795738 and the subsequent pre-PIC profiles are superseded by the PIC-corrected measurements in [48753605130](https://github.com/AiratGaliev/ogma/actions/runs/48753605130). The current arrays and run-specific lock are retained in [OGM-30 artifact 16505975377](https://github.com/AiratGaliev/ogma/actions/runs/48753605130/artifacts/16505975377); the same-Core-IR proof is in [OGM-31 artifact 16503679478](https://github.com/AiratGaliev/ogma/actions/runs/48753605130/artifacts/16503679478). SHA-256 values are in the evidence manifest.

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

The game source includes class-based state, Set-backed collections, object/array operations and host APIs. The OGM-100 source audit reports the exact upstream hashes, 16 production-produced function documents, 16 OGMB artifacts and successful complete-module load through the production interpreter. The OGM-62 task runner now additionally recompiles the pinned TypeScript source and classifies each FunctionDocument with the OGM-63 lowerer, preserving fallback reasons. It still does not execute game logic because the EngineApi host implementation is absent. OGM-100 remains an interpreter-only pilot, not a native AOT comparison.

## Latest OGM-62 PIC-corrected comparative evidence and production Runtime feasibility

The latest full-head benchmark used source revision `866bfb74fb2f112830a0b10b45ef00cc40402253` in [workflow 48757105392](https://github.com/AiratGaliev/ogma/actions/runs/48757105392). Fast CI, OGM-30 and OGM-31 all passed. OGM-30 throughput/size reports, raw arrays, compiler/Runtime RSS data and native/SIMD artifacts are in [artifact 16507504360](https://github.com/AiratGaliev/ogma/actions/runs/48757105392/artifacts/16507504360); the OGM-31 same-Core-IR portable/native proof is in [artifact 16506158599](https://github.com/AiratGaliev/ogma/actions/runs/48757105392/artifacts/16506158599). Both artifacts have 90-day retention. The committed gzip raw-sample archive remains historical; the linked workflow artifacts contain the latest full-head raw arrays.

**Environment:** Linux 7.0.0-1018-aws, Intel(R) Xeon(R) 6975P-C, LLVM target CPU `graniterapids`, `x86_64-unknown-linux-gnu`; Rust 1.100.0, LLVM/Clang 18.1.3; 3 warmups, 101 samples and 50,000 iterations/sample. Both candidates emit PIC: Cranelift sets `is_pic=true`; LLVM uses `RelocMode::PIC`. Cranelift uses `cranelift_native` host feature autodetection; LLVM's target CPU baseline is `graniterapids` on the same runner.

### Fair throughput- and size-oriented Release profiles

The same bounded corpus was measured under two representative Release goals:
- Throughput: Cranelift `opt_level=speed`; LLVM `OptimizationLevel::Default`.
- Size: Cranelift `opt_level=speed_and_size`; LLVM `OptimizationLevel::Less`.

These are equivalent optimization-goal mappings, not identical backend flags. Compile/link warmups and 101 steady-state samples are interleaved in alternating AB/BA order; raw samples are paired by index.

**Throughput profile**

| Metric | Cranelift | LLVM 18 |
|---|---:|---:|
| Compile p50 / p95 / p99 | 570,731 / 625,493 / 632,871 ns | 5,008,998 / 5,067,837 / 5,096,673 ns |
| Link p50 / p95 / p99 | 44,103,643 / 45,828,445 / 46,211,901 ns | 44,179,233 / 45,571,225 / 46,281,787 ns |
| Object size | 3,032 B | 3,368 B |
| Linked shared library | 26,536 B | 26,624 B |

**Size-oriented profile**

| Metric | Cranelift | LLVM 18 |
|---|---:|---:|
| Compile p50 / p95 / p99 | 575,175 / 624,459 / 660,894 ns | 5,009,720 / 5,234,682 / 5,612,785 ns |
| Link p50 / p95 / p99 | 42,745,247 / 43,753,818 / 44,087,028 ns | 42,694,392 / 43,914,137 / 44,298,584 ns |
| Object size | 3,032 B | 3,368 B |
| Linked shared library | 26,536 B | 26,624 B |

The size goal did not change object or linked-library sizes for either candidate on this exact-profile corpus. Cranelift's object is smaller; PIC shared-library sizes are close. These small adapter artifacts are not whole-program or shipped-package evidence.

Paired compile/link deltas are `LLVM - Cranelift`; the 95% intervals below are paired Student-t intervals (101 pairs, df=100):

| Goal / metric | Mean delta | Sample SD | 95% CI |
|---|---:|---:|---:|
| Throughput compile | +4,475,038 ns | 76,738 ns | [+4,459,889, +4,490,187] ns |
| Throughput link | +9,127 ns | 537,211 ns | [-96,925, +115,180] ns |
| Size compile | +4,512,770 ns | 138,808 ns | [+4,485,367, +4,540,172] ns |
| Size link | +18,719 ns | 618,392 ns | [-103,359, +140,797] ns |

Both compile intervals strongly favour Cranelift on this bounded adapter corpus. Both link intervals include zero, so there is no statistically demonstrated link-time winner. Compile-time advantage alone is insufficient to choose a production backend.

### Runtime workload measurements

Each candidate's fixture runtime workloads run serially inside its own initialized OGM-19 proof Runtime because generated fixture entry points publish safepoints and depend on that Runtime's callback/root state. Their 101-sample distributions are **not paired across backends**. The p50 values are mixed:

| Workload (ns/call, p50) | Throughput CRL | Throughput LLVM | Size CRL | Size LLVM |
|---|---:|---:|---:|---:|
| Dynamic add, normal completion | 1,385.589 | 1,365.689 | 1,354.615 | 1,368.608 |
| Dynamic add, Throw completion | 1,512.380 | 1,490.943 | 1,479.556 | 1,487.319 |
| Host call | 1,230.072 | 1,232.820 | 1,237.824 | 1,232.820 |
| JS call boundary | 389.675 | 393.055 | 389.733 | 392.750 |
| Loop add / ToNumber | 575.927 | 588.065 | 581.947 | 585.130 |
| SSA branch | 90.332 | 92.106 | 91.319 | 90.765 |
| Direct dynamic completion helper | 1,185.083 | 1,191.988 | 1,185.471 | 1,195.080 |
| Direct host helper | 1,042.497 | 1,046.823 | 1,045.869 | 1,045.315 |
| Direct JS add / Number helper | 3.059 | 3.080 | 3.039 | 3.333 |
| Source-derived numeric branch | 1.538 | 1.026 | 1.538 | 1.026 |

This is a bounded corpus of fixture adapters and one constant-heavy source-derived branch, not a whole-game workload or a paired cross-backend runtime comparison.

### Compiler and production Runtime memory

Peak RSS uses `/usr/bin/time -v` around isolated processes. Compiler numbers include benchmark-process startup and production Core IR corpus loading; they are not incremental backend-only allocations.

| Process peak RSS | Throughput CRL | Throughput LLVM | Size CRL | Size LLVM |
|---|---:|---:|---:|---:|
| Isolated compiler process | 78,304 KiB | 78,312 KiB | 78,324 KiB | 78,368 KiB |
| Production Runtime probe child | 4,916 KiB | 4,856 KiB | 4,848 KiB | 4,856 KiB |

Installed LLVM/Clang packages total 446,670 KiB (~436.2 MiB) on the runner. This is build-toolchain footprint, not an end-user deployment package measurement.

### Production Runtime/ABI/GC feasibility probe

The separate `ogma-production-runtime-probe` loads the same production-compiler OGMB module and each backend library into production `Engine -> Runtime -> Context`. It registers a production ABI-v1 host callback; the callback invokes the native backend pointer, creates the result through `ogma_context_create_number`, forces a real collection through `ogma_context_collect_unrooted`, and returns the callback-scoped handle.

Both native paths return `11.0`, matching the production interpreter bit-for-bit. Each records 104,001 callback invocations and forced collections (one validation plus 104,000 measured calls: 3 warmups + 101 × 1,000). Interpreter/native timing is interleaved within each backend process:

| Goal / route, ns/call | Cranelift p50 / p95 / p99 | LLVM p50 / p95 / p99 |
|---|---:|---:|
| Throughput interpreter | 1,747.764 / 1,813.762 / 1,865.819 | 1,715.618 / 1,787.527 / 1,828.243 |
| Throughput native via wrapper/ABI | 8,720.954 / 8,954.306 / 8,978.821 | 8,701.934 / 8,907.686 / 8,951.922 |
| Size interpreter | 1,741.580 / 1,847.733 / 1,879.408 | 1,724.979 / 1,800.323 / 1,906.996 |
| Size native via wrapper/ABI | 8,777.164 / 8,995.439 / 9,016.140 | 8,660.317 / 8,921.147 / 8,945.790 |

The interpreter route is direct `Context::execute`; native includes a JavaScript wrapper and C host dispatch. These are different call boundaries and are not an AOT speed comparison. The probe covers one no-argument Number/F64 profile. Direct Runtime-native dispatch, general Core IR lowering, compiler-generated native roots/stack maps and native frame lifecycle remain unimplemented.

### SIMD/vectorization feasibility

The throughput job runs an isolated C scale/add microkernel `dst[i] = a[i] * scale + b[i]`. It is **not canonical Core IR, JavaScript or TypedArray semantics**. LLVM auto-vectorizes to four f64 lanes / 256 bit with interleave count 4. Cranelift's automatic vectorization is not evaluated here; its explicit path uses F64X2 (two lanes / 128 bit).

| Variant | Vector width | p50 ns/element | p95 | p99 | Bandwidth |
|---|---:|---:|---:|---:|---:|
| LLVM auto | 4 × f64 / 256 bit | 0.25486 | 0.25879 | 0.26118 | 94.17 GB/s |
| LLVM scalar | Scalar | 0.38665 | 0.39003 | 0.39531 | 62.07 GB/s |
| Cranelift explicit F64X2 | 2 × f64 / 128 bit | 0.29160 | 0.29474 | 0.29649 | 82.31 GB/s |
| Cranelift scalar CLIF | Scalar | 0.52930 | 0.53287 | 0.53325 | 45.34 GB/s |

Exact f64-bit checks pass for all four variants over lengths `0, 1, 2, 3, 4, 5, 7, 15, 16, 17, 257`. Widths differ; Cranelift auto-vectorization is not assessed, buffers are disjoint by caller precondition with no runtime alias guards, and only x86-64 ran. This is feasibility evidence, not the production SIMD acceptance criterion.

### Pinned Brick Breaker consumer audit

The pinned `cge-experiments` source at commit `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c` and blob `404916d5416077528920d9dbbf5a4769f5c8a502` is byte-identical to the TypeScript copy in the Ogma benchmark crate. The OGM-62 selection binary recompiles the source into Core IR FunctionDocuments and assesses each one with `lower_function`, preserving all fallback diagnostic codes. The historical OGM-100 report remains interpreter/OGMB-only; the new report is a per-function eligibility inventory, not a native game lifecycle. The EngineApi implementation for entities, physics, input, audio and time is not integrated in this selection harness.

### Target evidence and decision boundary

Only `x86_64-unknown-linux-gnu` has native PIC object emission, linking and execution evidence. AArch64 Linux, Windows MSVC x86-64 and Apple Silicon have target lookup only; no physical low-/mid-range ARM64 device was measured. Interpreter-only dependency isolation is verified in default, no-default-features and all-features profiles for `ogma-interpreter` and `ogma-embedding`.

The outcome remains **NO-GO**: neither backend is selected for production and no production codegen crate/dependency is added. The full-head PIC-corrected comparison is complete; general source/Core IR lowering, direct native Runtime dispatch, production GC roots/stack maps, full consumer execution, production SIMD/TypedArray semantics, whole-application cost and additional target execution remain hard gates owned by OGM-63/64/65/69/70/71/81.

## Mandatory gate audit

| Gate | State | Evidence and reason |
|---|---|---|
| Review M0 results and preserve their limitations | Verified | Historical OGM-30/31 caveats are preserved; latest full-head run 48757105392 and artifacts 16507504360/16506158599 are linked. Fast CI, OGM-30 and OGM-31 all passed. M0/mock evidence is not relabelled as general production AOT evidence. |
| Same production-produced Core IR to both backends | Partial | Both candidates consume the same production-produced, verifier-checked FunctionDocument and match production interpreter/OGMB for one no-argument Number/F64 branch. The wider fixture corpus uses exact-profile adapters; a general production Core IR lowerer does not exist (OGM-63). |
| Same production Runtime helpers and host ABI | Partial | OGM-30 production Engine/Runtime/Context probe registers ABI-v1 callback, creates Number via embedding ABI and forces production collection per callback. Both candidates return 11.0 with 104,001 callbacks/collections. This is one JS-wrapper/host-callback profile, not direct Runtime-native dispatch or native frame/stack-map integration. |
| Representative consumer source coverage and fallback | Partial; eligibility inventory added | The pinned source is recompiled through the production frontend/compiler and every function is classified by the OGM-63 lowerer, with portable fallback diagnostics preserved. Native EngineApi lifecycle and whole-consumer native costs are not measured. |
| Calls, closures, dynamic objects, effects, exceptions and host boundary | Partial | Eight OGM-31 observation cases cover branch, loops, normal/Throw completions, indirect calls and host-call traces across portable register/stack and both native adapters. Full Brick Breaker dynamic-object/call/closure semantics are not natively executed. |
| SIMD/vectorization comparison | Bounded independent-value kernel and synthetic loop CFG measured; source-loop AOT eligibility rejected | The same canonical unrolled scalar plan goes to Cranelift scalar, explicit F64X2 and LLVM O2. The production TypeScript loop is retained on portable OGMB because the frontend output has dynamic entry and environment operations. A separate typed Core IR loop-carried fixture is measured with a CFG backedge and interpreter parity. Actual vector instructions/width are inspected per candidate. TypedArray alias/type guards and ARM64 SIMD remain unverified. |
| Fair throughput- and size-oriented Release profiles | Verified (bounded corpus) | Both PIC Release goals measured with 101 samples/backend: CRL speed / LLVM Default and CRL speed_and_size / LLVM Less. Compile/link samples AB/BA interleaved. The size goal did not change object/shared-library sizes on this exact-profile corpus. |
| Repeated samples and complete cost model | Partial | Compile/link arrays are paired/interleaved with 95% intervals; compile intervals favour Cranelift and both link intervals include zero. Compiler RSS 78,304–78,368 KiB; production Runtime child RSS 4,848–4,916 KiB. Runtime fixture arrays remain serial per backend; whole-consumer heap/GC/runtime and deployment costs remain absent. |
| Explicit target matrix with real object/link/execute proof | Not met | PIC object emission, link and execution are proven only for x86_64-unknown-linux-gnu; AArch64 Linux, Windows MSVC and Apple Silicon remain target-lookup-only. |
| Physical low-/mid-range ARM64 evidence | Not met / conditional | No physical low-/mid-range ARM64 evidence exists; ARM64 remains conditional and is not claimed. |
| ABI, exception, GC-root/safepoint and debug metadata feasibility | Partial | OGM-65 bounded production native roots/safepoints remain proven; new Gimli DWARF5 companion objects establish minimal linked function/line metadata feasibility only. Native-emitter variable locations, CFI/unwind, debugger integration, general exceptions and cross-tier lifecycle remain open under OGM-66/69/70/71/81. |
| Interpreter-only dependency isolation | Verified | Final Fast CI checks normal/build dependency edges for ogma-interpreter and ogma-embedding under default, no-default-features and all-features; compiler/Core IR/native backend packages are excluded. |
| Production backend crate/interface | Intentionally not added | The outcome is an explicit NO-GO. No production backend dependency, codegen crate or backend-specific Core IR contract is introduced. |



**Target evidence boundary:** latest full-head run 48757105392 emitted, linked and executed PIC native objects only for `x86_64-unknown-linux-gnu` on the CI host. This is proof-host evidence, not a production support commitment. AArch64 Linux, Windows MSVC and macOS targets were not object/link/execute verified; no low-/mid-range physical ARM64 device was measured, and no production target is claimed.

## Why this is a hard NO-GO

The missing items are not cosmetic benchmark improvements. They determine whether native output preserves Ogma's observable semantics, whether calls and exceptions cross the real Runtime safely, whether allocated objects remain rooted at native safepoints, whether generated objects can actually be linked for supported products, and whether the selected backend works across the target matrix.

A codegen crate created now would freeze a production dependency before the only production Core IR/native execution path has been compared. It would also risk pulling backend implementation details into the portable runtime dependency graph. The smaller and safer outcome is to keep AOT unselected until the proof has the required inputs.

## Re-evaluation triggers

Reopen this decision when a pinned, reproducible evidence run provides:

1. General semantics-preserving lowering of representative production-produced Core IR into both candidate backends, with interpreter/Runtime observable values, Throw completions, host effects and fallback as the oracle.
2. Direct production Runtime native dispatch and a production-managed native frame/root lifecycle; compiler-inserted roots/stack maps/safepoints and exception/debug transitions validated by their owning tasks.
3. The pinned Brick Breaker lifecycle executed through a host-backed EngineApi, with per-function eligibility assessed by a real lowerer and unsupported operations kept on portable fallback.
4. SIMD evidence over identical scalar Core IR/JS semantics, including widths, numerical behavior, machine code, guards, tails, alias/type facts and fallback.
5. Whole-consumer runtime latency, memory/heap/GC/helper costs and deployed package footprint, beyond current bounded fixtures and isolated RSS process measurements.
6. Real object emission, relocation, linking and execution for every additional target claimed as supported; low-/mid-range ARM64 support remains conditional until physical device evidence exists.
7. Toolchain/licensing/MSRV, production exception transitions, debug metadata and maintenance risks reconciled with the owning M3 tasks.

The current two-goal, PIC-corrected benchmark and paired compile/link evidence are complete for the bounded corpus at revision 866bfb74; they are no longer open gates. Only after the remaining production hard gates pass should Ogma choose exactly one production backend and add the minimal build-time codegen crate. The rejected backend should remain a reference adapter, not a second production implementation.

## Scope boundary

This decision does not implement production Core IR lowering, native object emission/link orchestration, GC stack maps, debugger integration or broad interpreter/AOT equivalence. Those remain in their owning Linear tasks. It does not change the canonical Core IR, OGMB, Runtime or embedding ABI.


## OGM-62 task-scoped selection evidence — 2026-12-15

The task-scoped workflow `OGM-62 same-Core-IR SIMD and DWARF5 feasibility` runs the standalone `ogma-ogm62-selection-evidence` binary on the exact PR head. It produces a machine-readable JSON report plus native objects/shared libraries; CI validates the report and uploads the evidence artifact. The report is not treated as a measured result until the corresponding exact-head workflow run and artifact are inspected.

### SIMD comparison over one canonical scalar Core IR

The fixture `benchmarks/backend-codegen/fixtures/ogm62-simd-scalar-kernel.coreir` is a verifier-accepted synthetic Core IR function with 12 Number/F64 parameters and 15 scalar arithmetic operations. It computes five independent multiply/subtract values and then performs an explicit left-associative subtraction reduction from `initial_sum`. The same `NativeFunction` plan is passed to:
- Cranelift's ordinary scalar ObjectModule emitter;
- a separate backend-private Cranelift F64X2 emitter (four elements in two vector groups, one scalar tail);
- LLVM's `default<O2>` optimization pipeline on scalar LLVM IR, including its ordinary auto-vectorization passes.

The explicit-vector fixture is an unrolled scalar Core IR form used to isolate backend-private F64X2 code generation. The production TypeScript loop is compiled and interpreted, but is conservatively kept on portable OGMB because the current frontend output includes Dynamic/Boxed entry facts and lexical-environment operations. Four source-loop cases are checked bit-for-bit against the unrolled Core IR interpreter form (indices 0..4, repeated bias and the same initial accumulator). Separately, `ogm62-loop-carried-number.coreir` is a verified synthetic Number/F64 loop-carried CFG with a real backedge and a subtraction update. Conservative effects remain attached to the Core IR instruction and are elided only after the lowerer proves the Number/F64 operation safe; no boxed intermediate or GC roots are required. Both Cranelift scalar and LLVM O2 consume the same verified NativeFunction and are checked bitwise against the production interpreter. Canonical Core IR still contains no vector types or SIMD opcodes.

Five numerical cases (including signed zero and wide finite magnitudes) are checked bit-for-bit against the production compiler → OGMB → interpreter → Runtime Heap oracle for the unrolled workload. The output records raw interleaved per-call samples (5 warmups, 101 samples × 10,000 calls per candidate), p50/p95/p99, compile/link time, object/shared-library size, actual disassembly, vector FP instruction family and observed width per candidate. For LLVM O2, the workflow saves pre-optimization and post-optimization LLVM IR for the unrolled Core IR kernel and the separate synthetic loop-carried CFG. Loop and SLP vectorization are explicitly enabled; whether LLVM O2 auto-vectorizes either workload is recorded empirically. The production TypeScript loop's portable fallback reasons and interpreter parity are reported separately.

### Candidate DWARF5 feasibility

Gimli 0.33.0 emits a companion DWARF5 object for each scalar candidate: compilation-unit metadata, a function/subprogram DIE, one source-line row and relocations to the candidate function symbol. Each companion is linked with its corresponding shared object and inspected using `llvm-dwarfdump-18`; the probe fails unless DWARF version 5, the source path and function name are visible. The evidence proves minimal metadata and linker feasibility, not native-emitter debug integration, local-variable locations, inline call sites, CFI/unwind, native-frame reconstruction or debugger stepping. OGM-69/70 own those production capabilities.

### Initial target support matrix and consumer boundary

The initial production native support matrix is explicitly **empty** under NO-GO. The only bounded candidate object/link/execute target is `x86_64-unknown-linux-gnu` (OGM-64/65 and this selection probe). The validation matrix also lists `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, `x86_64-apple-darwin` and `aarch64-apple-darwin` as unverified. Minimum OS/ABI/CPU baselines remain unratified. No physical low-/mid-range ARM64 result exists; low-end ARM64 remains conditional/unsupported.

Brick Breaker from OGM-100 remains an interpreter/OGMB result. The task-scoped OGM-62 runner now reclassifies its 16 pinned Core IR functions via the OGM-63 lowerer, but does not execute native game logic: the EngineApi host lifecycle is still absent. Consequently no whole-consumer native throughput/latency, memory, helper/boxing, GC, cold-start or package-size result is reported. Neither the SIMD microkernel nor an eligibility inventory stands in for native consumer execution.

### Build-time dependencies, licenses and MSRV

The candidate versions are pinned in the evidence crate: Cranelift 0.137.2, LLVM 18.1.3 with Inkwell 0.11.0, and object 0.40.0. The bounded selection probe adds Gimli 0.33.0 only to the non-published benchmark crate. Upstream package/project metadata identifies Inkwell as Apache-2.0, Gimli as MIT OR Apache-2.0 with Rust 1.88 minimum, LLVM as Apache-2.0 with LLVM exceptions, and the Cranelift codegen family as Apache-2.0 with LLVM exceptions. The tested compiler toolchain is Rust 1.100.0. A complete legal/transitive-license and independent minimum-supported-Rust-version audit is not claimed. Neither Cranelift nor LLVM is added to production/runtime dependencies; the portable interpreter dependency checks remain authoritative.

### NO-GO remains

The SIMD and DWARF5 probes reduce selection uncertainty, but they do not close cross-target coverage, approved CPU baselines, physical ARM64, representative consumer native execution, complete consumer/runtime cost or general native/interpreter exception/reentrancy/equivalence gates (OGM-66/71/81). Therefore no production backend is selected, no production codegen crate/dependency is introduced, and no target is declared production-supported. Re-evaluation requires new hard-gate evidence, especially an actually AOT-eligible Brick Breaker source function through the real Runtime/host lifecycle and an approved target matrix with real object/link/execute evidence.



### Production-frontend numeric loop and pinned consumer eligibility audit

The task-scoped report includes `ogm62-independent-loop.ts`, a Number-annotated loop compiled by the production TypeScript frontend and Core IR compiler. The production lowerer correctly retains this source-generated function on portable OGMB because its Core IR contains Dynamic/Boxed entry facts and lexical-environment operations; no native Cranelift/LLVM comparison is performed for this source function. Four source-loop results are checked bit-for-bit against an equivalent unrolled scalar Core IR interpreter workload, which establishes semantic equivalence for those cases only. Separately, `ogm62-loop-carried-number.coreir` is a verifier-accepted synthetic Number/F64 CFG loop with a real backedge. Both scalar Cranelift and LLVM O2 consume that same verified native plan and match the production interpreter bit-for-bit; LLVM pre/post optimization IR and both candidates' disassembly are retained. This recurrence is loop-carried, not an independent-lane SIMD kernel, and neither candidate emits packed FP instructions for it. In the separate five-element independent-value scalar Core IR kernel, Cranelift's explicit 128-bit F64X2 path emits packed instructions but is slower at p50 than the scalar Cranelift path on this runner (4.6887 ns/call versus 4.0004 ns/call); LLVM O2 emits no packed FP instructions and measures 3.8712 ns/call. These are bounded, register-only microkernel results without TypedArray memory, alias guards or runtime helper costs, not a production SIMD performance claim.

The report also revalidates the cge-experiments Brick Breaker source against baseline commit `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c` and blob `404916d5416077528920d9dbbf5a4769f5c8a502`. It compiles the exact TypeScript source through the production frontend/compiler and assesses every Core IR function using the same fail-closed OGM-63 native lowerer. The report lists native-eligible signatures and all fallback diagnostics. It does not claim native consumer execution: that requires eligible functions to pass through the actual EngineApi/Runtime/host lifecycle; OGM-64/65 bounded standalone hosts do not establish this general consumer dispatch. Therefore whole-consumer native latency, memory, helper/boxing, GC, cold-start and shipped package costs remain unmeasured and the NO-GO remains.



### Measurement confidence and equal debug payload

The task-specific report now emits sample mean, sample standard deviation, coefficient of variation, standard error and a two-sided 95% Student-t interval for the arithmetic mean (101 samples, 100 degrees of freedom), together with raw samples and p50/p95/p99. The interval describes the observed runner only; it is not a confidence interval for the median or a claim about a different host. The direct-kernel shared-library size comparison includes a same-method DWARF5 companion in Cranelift scalar, Cranelift F64X2 and LLVM O2 outputs, and all three linked images are verified by `llvm-dwarfdump-18`.

### OGM-62 exact-head evidence snapshot — d90c34c (2026-12-15)

The reference selection evidence was generated from exact PR head `d90c34c107b5453af5da44860d72e31a6c28186c` in [successful CI Fast run 49569083140](https://github.com/AiratGaliev/ogma/actions/runs/49569083140). All four relevant jobs passed: `fast-checks`, OGM-30, OGM-31 and OGM-62. The 90-day artifacts are [OGM-30](https://github.com/AiratGaliev/ogma/actions/runs/49569083140/artifacts/16893933179), [OGM-31](https://github.com/AiratGaliev/ogma/actions/runs/49569083140/artifacts/16893602985) and [OGM-62](https://github.com/AiratGaliev/ogma/actions/runs/49569083140/artifacts/16895731996).

The OGM-62 selection runner used AMD EPYC 7763 64-Core Processor, `x86_64-unknown-linux-gnu`, Rust 1.100.0 and LLVM/Clang 18.1.3; 5 warmups, 101 interleaved samples and 10,000 calls per sample.

**Independent-value scalar Core IR kernel.** The verified, unrolled five-value plan passed 15 bitwise interpreter checks. p50/p95/p99 are ns/call:

| Candidate | p50 | p95 | p99 | Packed FP | Object / shared library |
|---|---:|---:|---:|---|---:|
| Cranelift scalar | 3.9974 | 4.0476 | 4.0996 | none | 720 B / 15,720 B |
| Cranelift explicit F64X2 | 4.6888 | 5.3760 | 6.4310 | 128-bit | 768 B / 15,728 B |
| LLVM O2 | 3.9003 | 4.5975 | 5.7167 | none observed | 624 B / 15,720 B |

The explicit Cranelift vector path emitted packed instructions but was slower at p50 than scalar Cranelift on this register-only fixture. LLVM O2 emitted no packed FP instructions.

**Synthetic typed loop-carried Core IR.** Both candidates consumed the same verified CFG plan with a real backedge and passed 8 bitwise interpreter checks. p50/p95/p99: Cranelift scalar 6.4821/7.3206/10.9554 ns/call; LLVM O2 6.1735/6.6384/8.3426 ns/call. Neither emitted packed FP instructions. This recurrence is not an independent-lane SIMD workload.

**Production TypeScript loop.** `sumFiveMapped` was parsed and compiled by the production frontend/compiler but remained on portable OGMB due Dynamic/Boxed entry, lexical-environment operations and dynamic arithmetic/comparison. Four interpreter cases matched the equivalent unrolled scalar Core IR interpreter bit-for-bit; no native comparison was run.

**Pinned Brick Breaker.** The exact pinned source (commit `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c`, blob `404916d5416077528920d9dbbf5a4769f5c8a502`) was recompiled. The task-specific OGM-63 lowering pass accepted 0/16 FunctionDocuments for native AOT and assigned all 16 to portable fallback. This is the current lowerer's result, not a claim that the source functions are inherently ineligible for a future AOT compiler. The native EngineApi/Runtime lifecycle was not executed.

**Supplemental OGM-30 C SIMD kernel.** A separate C memory-loop `dst[i] = a[i] * scale + b[i]` vectorized under LLVM to 8 f64 lanes (512-bit); Cranelift used explicit F64X2 (2 lanes, 128-bit). p50 ns/element: LLVM auto 0.2612, LLVM scalar 0.3461, Cranelift explicit F64X2 0.4124, Cranelift scalar 0.8233. All variants passed 11 bit-exact length checks. The disjoint-buffer contract is a caller precondition, with no runtime alias guard. This is not canonical Core IR or JavaScript/TypedArray evidence and does not close the production SIMD gate.

**Debug and targets.** Three Gimli DWARF5 companions were linked and inspected; each had 7 relocations and `.debug_info`, `.debug_abbrev`, `.debug_line`. This does not prove variable locations, CFI/unwind or debugger stepping. The production native target matrix remains empty; only x86-64 Linux has bounded evidence. Windows, macOS, AArch64 and physical low-/mid-range ARM64 remain unverified.

The decision remains **NO-GO**. Independent-lane loop-shaped canonical Core IR, JS memory/type/alias/bounds guards, native consumer execution, general cross-tier transitions, whole-consumer costs, production debug integration and a ratified target matrix remain open. No production backend or production codegen crate/dependency is introduced.

### Final PR-head verification

The PR's later commits only synchronized this decision record and corrected a future CI validator branch; the measured Rust/codegen implementation is unchanged from the evidence snapshot above. The successful CI run for that validator/documentation follow-up is recorded in the Linear delivery report.


## Historical reassessment — 2026-12-20 (superseded)

The 2026-12-14 assessment is superseded by the current evidence review. OGM-66, OGM-67, OGM-68, OGM-69, OGM-70 and OGM-71 have since been merged to dev; their exact-head Fast CI runs passed. The new work closes or materially advances the prior bounded transition, execution-polling, hybrid-manifest, debug-metadata and evidence-provenance tasks. OGM-107 also adds logical Native requirement resolution through Providers.

The decision remains **NO-GO**. The newer PRs explicitly keep the native candidate limited to the experimental x86_64-unknown-linux-gnu proof host, do not declare a product support matrix, and do not establish general native dispatch. OGM-66's transition proof and OGM-67's work-budget proof remain fixture-scoped; generic Core IR calls continue to fail closed to OGMB. OGM-71 combines five canonical Core IR fixtures and a bounded source proof rather than a broad consumer-native corpus. The task-scoped OGM-63 lowerer accepts 0/16 Brick Breaker functions for native AOT and leaves all 16 on portable fallback; this does not establish inherent function ineligibility. No native EngineApi/Runtime game lifecycle or whole-consumer cost has been measured. The Core IR SIMD proof is not an independent-lane JS/TypedArray memory loop with runtime guards. These are substantive selection gates, not documentation gaps.

Cranelift is a provisional front-runner for the next comparison because the bounded 101-sample PIC Release corpus shows about 8.8x lower compile p50 and a 336-byte smaller native object; link latency is statistically indistinguishable, runtime evidence is not a fair paired whole-consumer comparison, and LLVM's C-kernel auto-vectorization result is not production JS/Core IR evidence. This is a candidate ranking, not backend selection.

The architecture's target direction remains Windows, Linux, macOS and ARM64. The only real object/link/execute target is the Linux x86-64 CI host; other triples have lookup-only or no evidence. The approved production target matrix remains empty. We do not convert the CI proof host into a product commitment without an explicit scope decision and target-specific OS/ABI/minimum-CPU/linker verification.

The full updated gate assessment, merged PR/CI references, candidate comparison, target table and future GO criteria are in [reassessment-2026-12-20.md](reassessment-2026-12-20.md). The machine-readable status is in [gate-matrix.json](gate-matrix.json).
