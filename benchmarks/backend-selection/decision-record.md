# OGM-62 — production native backend decision record

**Status:** NO-GO — production backend selection deferred; no production codegen crate or backend dependency is added.
**Decision/evidence refresh date:** 2026-12-11
**Repository:** AiratGaliev/ogma
**Baseline revision audited:** 9a2f1ccbd45ed4e29eda01809de4a667ac572dfa
**Historical M0 evidence revision:** 3f9c58e490b4858642439232e5624cd5c5de9a4a
**Latest measured source revision:** `4458bd6c62901420bc1481b111d468860516a4d4`
**Latest OGM-62 measurement/verification CI run:** [48740999115](https://github.com/AiratGaliev/ogma/actions/runs/48740999115) (Fast CI, OGM-30 and OGM-31 successful)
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

The game lifecycle is not executed because the benchmark does not provide its EngineApi host implementation for entities, physics, input, audio and time. Native eligibility is \`not_assessed\`; no Brick Breaker functions are promoted and all 16 remain on portable OGMB/interpreter fallback. This is source-to-portable coverage, not native eligibility or whole-game parity.

Run 48601795738 / revision `b6d75b7d194412f4d40b92a064d897a2fbecd001` is superseded by the latest current-head evidence in [48624869459](https://github.com/AiratGaliev/ogma/actions/runs/48624869459). The committed gzip archives remain historical; current arrays and the run-specific lock are retained in [OGM-30 artifact 16444617947](https://github.com/AiratGaliev/ogma/actions/runs/48624869459/artifacts/16444617947). SHA-256 values are in the evidence manifest.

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

## Latest OGM-62 comparative evidence and production Runtime feasibility

The benchmark implementation measured source revision 4458bd6c62901420bc1481b111d468860516a4d4 in [workflow 48740999115](https://github.com/AiratGaliev/ogma/actions/runs/48740999115). Fast CI, OGM-30 and OGM-31 all passed. OGM-30 throughput/size reports, raw arrays, compiler RSS data and native/SIMD artifacts are in [artifact 16498688962](https://github.com/AiratGaliev/ogma/actions/runs/48740999115/artifacts/16498688962); the OGM-31 same-Core-IR portable/native proof is in [artifact 16498364386](https://github.com/AiratGaliev/ogma/actions/runs/48740999115/artifacts/16498364386). Both workflow artifacts have 90-day retention. The committed gzip raw-sample archive is historical; the new workflow artifacts contain the current raw arrays.

**Environment:** Linux 7.0.0-1020-azure, Intel Xeon Platinum 8573C, LLVM target CPU sapphirerapids, x86_64-unknown-linux-gnu; Rust 1.100.0, LLVM/Clang 18.1.3; 3 warmups, 101 samples and 50,000 iterations/sample. Both candidates use matched host CPU/features and PIC.

### Fair throughput- and size-oriented Release profiles

The benchmark now runs the same bounded corpus twice:
- Throughput goal: Cranelift opt_level=speed; LLVM OptimizationLevel::Default.
- Size goal: Cranelift opt_level=speed_and_size; LLVM OptimizationLevel::Less.

These are representative optimizer mappings for the two goals, not flag-for-flag equivalence. Compile/link warmups and 101 steady-state samples are interleaved in alternating AB/BA order. Raw sample arrays and profile metadata are preserved in the OGM-30 artifact.

**Throughput profile**

| Metric | Cranelift | LLVM 18 |
|---|---:|---:|
| Compile p50 / p95 / p99 | 755,561 / 826,366 / 859,338 ns | 6,193,388 / 6,371,676 / 6,459,565 ns |
| Link p50 / p95 / p99 | 59,590,354 / 60,637,684 / 62,012,757 ns | 59,826,775 / 61,092,691 / 63,302,578 ns |
| Object size | 3,104 B | 3,368 B |
| Linked shared library | 30,632 B | 26,624 B |

**Size-oriented profile**

| Metric | Cranelift | LLVM 18 |
|---|---:|---:|
| Compile p50 / p95 / p99 | 738,548 / 823,364 / 872,448 ns | 6,188,714 / 6,633,603 / 6,808,859 ns |
| Link p50 / p95 / p99 | 58,631,497 / 59,952,201 / 71,865,264 ns | 58,656,971 / 60,669,136 / 65,193,215 ns |
| Object size | 3,104 B | 3,368 B |
| Linked shared library | 30,632 B | 26,624 B |

The size goal did not change object or linked-library sizes for either candidate on this exact-profile corpus. It did not establish whole-program or shipped-package size.

The paired compile/link arrays permit a paired comparison by sample index (delta = LLVM minus Cranelift). The 95% intervals below are paired Student-t intervals (101 pairs, df=100):

| Goal / metric | Mean delta | Sample SD | 95% CI |
|---|---:|---:|---:|
| Throughput compile | +5,505,813 ns | 141,454 ns | [+5,477,902, +5,533,724] ns |
| Throughput link | +70,601 ns | 1,237,666 ns | [-173,610, +314,813] ns |
| Size compile | +5,545,135 ns | 180,424 ns | [+5,509,535, +5,580,736] ns |
| Size link | -49,919 ns | 2,874,279 ns | [-617,060, +517,222] ns |

The intervals strongly favour Cranelift for the bounded adapter compile measurements, but both link intervals include zero. These are one-host measurements of exact-profile adapters, not a generalized production backend ranking.

### Runtime workload measurements

Each candidate's fixture runtime workloads execute serially inside its own initialized OGM-19 proof Runtime, because the generated fixture entry points publish safepoints and depend on that Runtime's callback/root state. Their 101-sample distributions are therefore **not paired across backends**. The p50 values show mixed results:

| Workload (ns/call, p50) | Throughput CRL | Throughput LLVM | Size CRL | Size LLVM |
|---|---:|---:|---:|---:|
| Dynamic add, normal completion | 1,811.374 | 1,819.035 | 1,834.570 | 1,833.315 |
| Dynamic add, Throw completion | 1,975.493 | 2,000.514 | 2,005.080 | 2,007.078 |
| Host call | 1,681.194 | 1,685.992 | 1,681.753 | 1,686.397 |
| JS call boundary | 532.197 | 537.399 | 531.532 | 534.108 |
| Loop add / ToNumber | 794.529 | 817.572 | 796.543 | 805.129 |
| SSA branch | 126.466 | 123.547 | 126.199 | 123.630 |
| Direct dynamic completion helper | 1,580.905 | 1,573.886 | 1,585.328 | 1,588.006 |
| Direct host helper | 1,404.931 | 1,413.243 | 1,415.142 | 1,424.841 |
| Direct JS add / Number helper | 5.173 | 5.820 | 5.173 | 5.820 |
| Source-derived numeric branch | 2.587 | 1.946 | 2.587 | 1.947 |

This corpus is deliberately bounded. Some adapters are exact-profile lowerings and the source-derived branch is constant-heavy; no whole-game workload or direct paired runtime winner is claimed.

### Compiler and production Runtime memory

Peak RSS is now measured by /usr/bin/time -v around isolated processes. Compiler values include benchmark process startup and production Core IR corpus loading; they are not incremental backend-only allocation measurements.

| Process peak RSS | Throughput CRL | Throughput LLVM | Size CRL | Size LLVM |
|---|---:|---:|---:|---:|
| Isolated compiler process | 78,500 KiB | 78,464 KiB | 78,464 KiB | 78,504 KiB |
| Production Runtime probe child | 4,968 KiB | 4,860 KiB | 4,860 KiB | 4,860 KiB |

The installed LLVM/Clang packages total 446,670 KiB (~436.2 MiB) on this build runner (llvm-18-dev 329,066 KiB, llvm-18 117,229 KiB, clang-18 375 KiB). This is build-toolchain footprint, not an end-user deployment package measurement.

### Production Runtime/ABI/GC feasibility probe

The separate ogma-production-runtime-probe loads the same production-compiler OGMB module and each backend library into production Engine -> Runtime -> Context. It registers a production ABI-v1 host callback, creates a Function and passes it explicitly to the compiler-produced JavaScript wrapper. The callback invokes the native backend pointer, creates the result through ogma_context_create_number, forces a real collector call via ogma_context_collect_unrooted, and returns the callback-scoped handle.

Both native paths return 11.0, bit-for-bit equal to the production interpreter. Each records 104,001 callback invocations and forced collections (one validation plus 104,000 measured calls: 3 warmups + 101 × 1,000). Interpreter/native timing samples are interleaved within each backend process:

| Goal / route, ns/call | Cranelift p50 / p95 / p99 | LLVM p50 / p95 / p99 |
|---|---:|---:|
| Throughput interpreter | 2,242.184 / 2,372.154 / 2,452.334 | 2,129.271 / 2,252.596 / 2,306.151 |
| Throughput native via wrapper/ABI | 13,601.501 / 13,997.685 / 14,045.938 | 13,520.135 / 13,857.304 / 14,522.018 |
| Size interpreter | 2,216.754 / 2,314.687 / 2,358.129 | 2,139.513 / 2,256.863 / 2,484.195 |
| Size native via wrapper/ABI | 13,571.338 / 14,042.594 / 14,190.332 | 13,393.374 / 13,867.643 / 14,054.730 |

The interpreter path is a direct Context::execute; native includes a JavaScript wrapper and C host dispatch. These are different call boundaries and are not an AOT speed comparison. This remains one no-argument Number/F64 feasibility profile; direct Runtime-native dispatch, general Core IR lowering, compiler-generated native roots/stack maps and native frame lifecycle remain unimplemented.

### SIMD/vectorization feasibility

The throughput job runs an isolated C scale/add microkernel dst[i] = a[i] * scale + b[i]. It is **not canonical Core IR, JavaScript or TypedArray semantics**. Clang 18 -O3 -march=native reports LLVM auto-vectorization width 4 and interleave count 4. Cranelift's auto-vectorizer is not used in this comparison; its explicit vector path uses F64X2.

| Variant | Vector width | p50 ns/element | p95 | p99 | Bandwidth |
|---|---:|---:|---:|---:|---:|
| LLVM auto | 4 × f64 / 256 bit | 0.32059 | 0.33080 | 0.33421 | 74.86 GB/s |
| LLVM scalar | Scalar | 0.46145 | 0.47669 | 0.54593 | 52.01 GB/s |
| Cranelift explicit F64X2 | 2 × f64 / 128 bit | 0.42191 | 0.43840 | 0.44160 | 56.88 GB/s |
| Cranelift scalar CLIF | Scalar | 0.67398 | 0.95724 | 0.97063 | 35.61 GB/s |

Exact f64-bit checks pass for all four variants over lengths 0, 1, 2, 3, 4, 5, 7, 15, 16, 17, 257. Machine-code inspection confirms packed vmulpd/vaddpd in LLVM auto and Cranelift explicit F64X2 output; scalar variants contain no packed FP instructions. LLVM emits scalar tails. Buffers are disjoint by caller precondition; no runtime alias guards are emitted. Widths differ and only x86-64 ran. This is a microkernel feasibility result, not the production SIMD acceptance criterion.

### Pinned Brick Breaker consumer audit

The exact pinned cge-experiments source at commit 91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c is accepted by the production TypeScript frontend and Core IR compiler, creates 16 FunctionDocuments, 16 OGMB artifacts and loads all 16 in the production interpreter. Each of the 16 functions now has an explicit per-function fallback record. native_eligibility is not_assessed, not "ineligible"; each selects portable_ogmb_interpreter until a general lowerer/eligibility classifier exists. The game lifecycle is not executed because the benchmark has no EngineApi host implementation for entities, physics, input, audio and time.

### Target evidence and decision boundary

Only x86_64-unknown-linux-gnu has real native object emission, linking and execution evidence. AArch64 Linux, Windows MSVC x86-64 and Apple Silicon have target lookup only; no physical low-/mid-range ARM64 device was measured. Interpreter-only dependency isolation is verified in default, no-default-features and all-features profiles for ogma-interpreter and ogma-embedding.

The outcome remains **NO-GO**: neither backend is selected for production, and no production codegen crate/dependency is added. The bounded comparison, source probe and fallback audit now provide a stronger evidence base, but general source/Core IR lowering, direct native Runtime dispatch, production GC roots/stack maps, full consumer execution, production SIMD/TypedArray semantics, full deployment cost and additional target execution remain hard gates owned by OGM-63/64/65/69/70/71/81.

## Mandatory gate audit

| Gate | State | Evidence and reason |
|---|---|---|
| Review M0 results and preserve their limitations | Verified | Historical OGM-30/31 caveats are preserved; the current source revision and successful Fast CI/OGM-30/31 run 48740999115 are linked in the evidence manifest. M0/mock evidence is not relabelled as general production AOT evidence. |
| Same production-produced Core IR to both backends | Partial | Both adapters consume the same single verified production-produced FunctionDocument for one restricted Number/F64 branch profile; five other measured cases remain pre-authored fixture profiles. This is not general Core IR lowering. |
| Same production Runtime helpers and host ABI | Partial | The OGM-30 child-process probe loads compiler-produced OGMB into production `Engine -> Runtime -> Context`, invokes each backend through a registered host Function, creates a Number with `ogma_context_create_number`, and forces collection with `ogma_context_collect_unrooted`. Both return 11.0 and pass 104,001 callbacks/collections per backend. It remains one exact-profile JS-wrapper/host-callback route, not direct Runtime-native dispatch, general lowering or native frame/stack-map integration. |
| Representative consumer source coverage and fallback | Partial | The pinned Brick Breaker compiles to 16 Core IR documents and 16 loadable OGMB artifacts. All 16 now have per-function fallback records, explicitly native_eligibility=not_assessed and portable_ogmb_interpreter. The EngineApi lifecycle is not executed and a general eligibility classifier does not exist. |
| Calls, closures, dynamic objects, effects, exceptions and host boundary | Partial | Eight OGM-31 observation cases cover selected branch/loop/Throw/call/host-call profiles with matching traces; Brick Breaker inventory exposes dynamic object/call/closure operations but is not native-executed. General language lowering is not present. |
| SIMD/vectorization comparison | Partial | Throughput C microkernel: LLVM width-4 auto p50 0.32059 ns/element; Cranelift explicit F64X2 p50 0.42191; scalar 0.46145 / 0.67398. All variants pass exact f64-bit checks for 11 lengths and machine code shows packed instructions/tails. It is not production Core IR/JS/TypedArray semantics; widths differ, disjoint buffers are a caller precondition, no alias guards or ARM64. |
| Fair throughput- and size-oriented Release profiles | Verified (bounded corpus) | Both goals are measured with 101 samples per backend: CRL speed / LLVM Default, then CRL speed_and_size / LLVM Less. Sizes did not change for these exact-profile adapters. Settings are comparable goal mappings, not identical backend flags or whole-program evidence. |
| Repeated samples and complete cost model | Partial | 101-sample compile/link arrays are AB/BA interleaved with paired 95% intervals; fixture runtime arrays remain serial in independent proof runtimes. Compiler process peak RSS is 78,464–78,504 KiB and production Runtime probe RSS is 4,860–4,968 KiB. Full consumer heap/GC/runtime and deployed package costs remain absent. |
| Explicit target matrix with real object/link/execute proof | Not met | Native objects were emitted/linked/executed only for x86-64 Linux. Other targets and linkers are not validated. |
| Physical low-/mid-range ARM64 evidence | Not met / conditional | No physical ARM64 device measurement exists. Do not claim verified low-end ARM support. |
| ABI, exception, GC-root/safepoint and debug metadata feasibility | Partial | OGM-31/32 validates mock ABI callbacks, explicit completions, modeled roots/safepoints, cancellation and fallback; production ABI integration, machine-register stack maps, collector transitions, general exception lowering and native debug information remain unverified. These remain connected to OGM-63/64/65/69/70/71/81 ownership boundaries. |
| Interpreter-only dependency isolation | Verified | Fast CI checks normal/build dependency edges for ogma-interpreter and ogma-embedding under default, no-default-features and all-features. All profiles exclude compiler/Core IR/native backend crates. |
| Production backend crate/interface | Intentionally not added | The outcome is an explicit NO-GO. No production backend dependency, codegen crate or backend-specific Core IR contract is introduced. |



**Target evidence boundary:** run 48740999115 emitted, linked and executed native objects only for `x86_64-unknown-linux-gnu` on the CI host. This is proof-host evidence, not a production support commitment. AArch64 Linux, Windows MSVC and macOS targets were not object/link/execute verified; no low-/mid-range physical ARM64 device was measured, and no production target is claimed.

## Why this is a hard NO-GO

The missing items are not cosmetic benchmark improvements. They determine whether native output preserves Ogma's observable semantics, whether calls and exceptions cross the real Runtime safely, whether allocated objects remain rooted at native safepoints, whether generated objects can actually be linked for supported products, and whether the selected backend works across the target matrix.

A codegen crate created now would freeze a production dependency before the only production Core IR/native execution path has been compared. It would also risk pulling backend implementation details into the portable runtime dependency graph. The smaller and safer outcome is to keep AOT unselected until the proof has the required inputs.

## Re-evaluation triggers

Reopen this decision when a pinned, reproducible evidence run provides:

1. General semantics-preserving lowering of representative production-produced Core IR into both candidate backends, with interpreter/Runtime observable values, Throw completions, host effects and fallback as the oracle.
2. Direct production Runtime native dispatch and a production-managed native frame/root lifecycle; compiler-inserted roots/stack maps/safepoints and exception/debug transitions are validated by their owning tasks.
3. The pinned Brick Breaker lifecycle executed through a host-backed EngineApi, with per-function eligibility assessed by a real lowerer and unsupported operations kept on portable fallback.
4. SIMD evidence over identical scalar Core IR/JS semantics, including widths, numerical behavior, machine code, guards, tails, alias/type facts and fallback.
5. Whole-consumer runtime latency, memory/heap/GC/helper costs and deployed package footprint, beyond current bounded fixtures and isolated RSS process measurements.
6. Real object emission, relocation, linking and execution for every additional target claimed as supported; low-/mid-range ARM64 support remains conditional until physical device evidence exists.
7. Toolchain/licensing/MSRV, production exception transitions, debug metadata and maintenance risks are reconciled with the owning M3 tasks.

The current two-goal benchmark and paired compile/link evidence are complete for the bounded corpus; they are no longer open gates. Only after the remaining production hard gates pass should Ogma choose exactly one production backend and add the minimal build-time codegen crate. The rejected backend should remain a reference adapter, not a second production implementation.

## Scope boundary

This decision does not implement production Core IR lowering, native object emission/link orchestration, GC stack maps, debugger integration or broad interpreter/AOT equivalence. Those remain in their owning Linear tasks. It does not change the canonical Core IR, OGMB, Runtime or embedding ABI.
