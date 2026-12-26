# OGM-62 — production native backend selection gate

This directory records the production backend decision for M3. It is separate from the historical M0 prototype decision in ../backend-codegen/decision-record.md.

## Current decision — 2026-12-26

**NO-GO remains; no production backend is selected.** The exact PR #83 head is `380d6c2b468ac64731dba52c19e876dbb5d56944`. Exact-head Fast CI [#2073](https://github.com/AiratGaliev/ogma/actions/runs/51834198176) and Rustfmt snapshot [#8](https://github.com/AiratGaliev/ogma/actions/runs/51834198230) both passed. OGM-64 emitted, linked and executed both candidate objects in the Rust host on the approved Windows x64 MSVC, Linux x64 GNU and Intel macOS x64 targets. This validates bounded feasibility on the approved x86-64/SSE2 scope; it does not select a production backend or claim production target support.

The OGM-62 artifact [17869857324](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17869857324) closes the source-loop admission/comparison mismatch. The production frontend generated `sumFiveMapped` with a real CFG backedge, and both lowerers now share one verified guarded native plan. Cranelift and LLVM source-loop A/B each passed four bitwise interpreter-equivalence cases. On this runner LLVM O2 p50 was 2.2349 ns/call versus Cranelift 8.0930 ns/call, but LLVM compile time was 707 ms versus 0.262 ms for Cranelift. LLVM emitted packed 128-bit operations for this fixed loop; the independent-value microkernel still shows no meaningful Cranelift F64X2 speedup. The source-loop timings directly invoke unpolled F64 entries and exclude Runtime guard, dispatch, polling and fallback costs.

The Cranelift application-candidate proof separately linked/executed four polling-ABI cases (14 work units per poll against a 64-unit limit). Runtime Number guard misses still fall back to the original OGMB body. The packaged Brick Breaker host-slice test [17869602795](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17869602795) passed with `host_calls=9`, `native_functions=2`, `native_dispatches=10`, and a portable wrapper; the original game's 16 functions remain 0/16 AOT-eligible and its full lifecycle was not executed.

Whole-consumer compile/runtime/memory/GC/helper/package costs, complete application lifecycle, Runtime guard/poll overhead, production memory/TypedArray SIMD, and deeper source-debug/unwind coverage remain open. Cranelift is only a provisional candidate; LLVM remains the reference. The production-supported target matrix stays empty until one backend is selected. See the [current reassessment](reassessment-2026-12-25.md) and [machine-readable gate matrix](gate-matrix.json).

## Historical M0 benchmark snapshot

## Latest PIC-corrected evidence

The measured source revision is 866bfb74fb2f112830a0b10b45ef00cc40402253. Fast CI, OGM-30 and OGM-31 passed in [workflow 48757105392](https://github.com/AiratGaliev/ogma/actions/runs/48757105392).

- OGM-30 throughput and size reports, raw arrays, compiler/Runtime peak RSS, SIMD artifacts and exact Cargo.lock: [artifact 16507504360](https://github.com/AiratGaliev/ogma/actions/runs/48757105392/artifacts/16507504360).
- OGM-31 same-Core-IR portable/native proof and PIC native objects: [artifact 16506158599](https://github.com/AiratGaliev/ogma/actions/runs/48757105392/artifacts/16506158599).
- Both artifacts have 90-day retention. The committed gzip raw-sample archive is historical; the latest PIC-corrected arrays are in the workflow artifacts.

Environment: Linux 7.0.0-1020-azure, Intel(R) Xeon(R) 6975P-C, x86_64-unknown-linux-gnu; Rust 1.100.0, LLVM/Clang 18.1.3; 3 warmups, 101 samples and 50,000 iterations/sample. Both object backends explicitly emit position-independent code: Cranelift is_pic=true, LLVM RelocMode::PIC.

CPU tuning caveat: Cranelift uses cranelift_native host feature autodetection. LLVM get_host_cpu_name() returned generic on this runner while get_host_cpu_features() returned the detected host feature set (including AVX-512). The candidates use the same runner and target triple, but exact microarchitecture-specific scheduler tuning parity is not claimed.

## Comparative profiles

Two Release optimization goals were run against the same bounded corpus:

| Goal | Cranelift | LLVM |
|---|---|---|
| Throughput | opt_level=speed | OptimizationLevel::Default |
| Size | opt_level=speed_and_size | OptimizationLevel::Less |

These are representative mappings of equivalent goals, not identical backend flags. Compile/link warmups and 101 steady-state samples use alternating AB/BA order, paired by sample index.

| Goal / metric | Cranelift | LLVM |
|---|---:|---:|
| Throughput compile p50 | 570,731 ns | 5,008,998 ns |
| Throughput link p50 | 44,103,643 ns | 44,179,233 ns |
| Size compile p50 | 575,175 ns | 5,009,720 ns |
| Size link p50 | 42,745,247 ns | 42,694,392 ns |
| Object size (both goals) | 3,032 B | 3,368 B |
| Shared library size (both goals) | 26,536 B | 26,624 B |

Paired compile/link distributions and 95% intervals are in results/ogm62-evidence-summary.json. Both compile intervals strongly favour Cranelift on these profile adapters; both link intervals include zero. The size goal does not change emitted object/shared-library sizes on this exact-profile corpus. Runtime fixture p50s are mixed and are not paired across backends because each candidate's fixtures run in their own initialized OGM-19 proof Runtime.

## Cost and production Runtime evidence

Isolated peak RSS per process:

| Process | Throughput CRL | Throughput LLVM | Size CRL | Size LLVM |
|---|---:|---:|---:|---:|
| Compiler benchmark process | 78,304 KiB | 78,368 KiB | 78,324 KiB | 78,368 KiB |
| Production Runtime probe child | 4,916 KiB | 4,856 KiB | 4,848 KiB | 4,856 KiB |

Production Runtime feasibility: both backends return 11.0, matching the production interpreter, and each performs 104,001 production host-callback invocations and forced collections. The probe enters native code through a JavaScript wrapper and registered C host callback; it is not direct native Runtime dispatch or an AOT speed comparison. It covers one no-argument Number/F64 branch only.

The installed LLVM/Clang build-toolchain packages total 446,670 KiB on the measured runner. This is build-machine footprint, not an end-user deployment package measurement.

## SIMD/vectorization feasibility

The throughput job runs an isolated C scale/add microkernel, dst[i] = a[i] * scale + b[i]. It is not canonical Core IR, JavaScript or TypedArray semantics. LLVM's auto-vectorizer emits four f64 lanes (256 bit) in the measured C microkernel; Cranelift uses explicit F64X2 (two lanes, 128 bit). Cranelift automatic vectorization is not assessed in this microkernel.

| Variant | Vector width | p50 ns/element | Bandwidth |
|---|---:|---:|---:|
| LLVM auto | 4 × f64 / 256 bit | 0.25486 | 94.17 GB/s |
| LLVM scalar | Scalar | 0.38665 | 62.07 GB/s |
| Cranelift explicit F64X2 | 2 × f64 / 128 bit | 0.29160 | 82.31 GB/s |
| Cranelift scalar CLIF | Scalar | 0.52930 | 45.34 GB/s |

All four variants pass exact f64-bit checks for 11 lengths. Widths differ, the Cranelift automatic vectorizer is not evaluated, disjoint buffers are a caller precondition without runtime alias guards, and only x86-64 ran. The production Core IR/JavaScript/TypedArray SIMD gate remains partial.

## Historical gate snapshot (2026-12-14; superseded by the current reassessment)

- General native/interpreter execution transitions, reentrant callbacks and exception/completion propagation remain open (OGM-66). OGM-65 callback cleanup and native roots cover bounded synchronous proof profiles only.
- The initial native target matrix is not ratified. OGM-64/65 have real object/link/execute evidence only for `x86_64-unknown-linux-gnu`; AArch64, Windows and macOS target triples remain unverified.
- The historical OGM-100 report left Brick Breaker native eligibility unassessed; the OGM-62 task runner now recompiles its pinned TypeScript source and classifies each function through the OGM-63 lowerer. The native EngineApi/Runtime consumer lifecycle remains unexecuted.
- Production SIMD evidence still needs identical scalar Core IR/JS semantics, matching candidate/target comparisons, alias/type guards and tails.
- Whole-consumer native latency, memory/heap/GC/helper costs and shipped package footprint remain unmeasured.
- Native debug metadata and debugger support remain with OGM-69/70; full interpreter/AOT equivalence and target CI remain with OGM-71/81.

The gate-by-gate state is in [decision-record.md](decision-record.md) and [gate-matrix.json](gate-matrix.json). New proof links: [OGM-63 PR #68](https://github.com/AiratGaliev/ogma/pull/68), [OGM-64 PR #69](https://github.com/AiratGaliev/ogma/pull/69), [OGM-65 PR #70](https://github.com/AiratGaliev/ogma/pull/70). Interpreter-only dependency isolation remains verified by Fast CI.

## Reproduction

From a clean repository checkout on the pinned Rust toolchain and an Ubuntu 24.04 x86-64 runner with LLVM 18, Clang 18, build-essential and GNU time installed:

~~~sh
cp Cargo.lock benchmarks/backend-codegen/Cargo.lock
cargo metadata --manifest-path benchmarks/backend-codegen/Cargo.toml --format-version 1 > /dev/null
cargo fmt --manifest-path benchmarks/backend-codegen/Cargo.toml -- --check
cargo clippy --manifest-path benchmarks/backend-codegen/Cargo.toml --all-targets --all-features --locked -- -D warnings
cargo test --manifest-path benchmarks/backend-codegen/Cargo.toml --all-features --locked

cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --bin ogma-backend-codegen-benchmark --locked --release -- \
  --iterations 50000 --warmups 3 --samples 101 --optimization-goal throughput --simd-probe \
  --revision "$(git rev-parse HEAD)" --output /tmp/ogm30-throughput.json

cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --bin ogma-backend-codegen-benchmark --locked --release -- \
  --iterations 50000 --warmups 3 --samples 101 --optimization-goal size \
  --revision "$(git rev-parse HEAD)" --output /tmp/ogm30-size.json

/usr/bin/time -v -o /tmp/ogm30-rss-cranelift-throughput.txt \
  target-ogm30/release/ogma-backend-codegen-benchmark \
  --compile-only-backend cranelift --optimization-goal throughput \
  --revision "$(git rev-parse HEAD)" --output /tmp/cranelift-throughput.o
~~~

The CI workflow runs all four isolated compiler RSS combinations (both backends × both goals), validates report/resource JSON, and uploads raw arrays, time-v logs, objects, libraries and SIMD assembly. The production Runtime probe measures its own child-process peak RSS. Runtime fixture distributions remain isolated in each backend's initialized proof Runtime; the production interpreter/native probe interleaves those two routes within each candidate process.

## Committed evidence archive

- results/ogm62-evidence-summary.json — current bounded profile statistics, process RSS, consumer and gate summary.
- results/ogm62-evidence-manifest.json — source revision, workflow/artifact IDs, lockfile and verification metadata.
- results/ogm62-raw-samples.json.gz — historical raw samples; latest full arrays are in the workflow artifact.
- results/ogm30-Cargo.lock.gz — historical lock archive; the exact latest run lock SHA-256 is recorded in the manifest and raw Cargo.lock is in artifact 16507504360.

## Reopening the decision

Choose a production backend only after the remaining production Core IR, Runtime/GC, consumer and target hard gates are met in one reproducible evidence run. If one candidate then satisfies the constraints, add only that candidate's minimal build-time codegen crate. Keep the rejected backend as a reference adapter. Until then, retain the canonical backend-neutral Core IR, OGMB and portable interpreter as the production path.

## OGM-62 task-scoped probes (2026-12-15)

The separate task-scoped benchmark binary `ogma-ogm62-selection-evidence` adds two bounded evidence probes without changing production codegen or canonical Core IR:

**SIMD/vectorization.** The explicit-vector fixture is an unrolled scalar Core IR form used to isolate backend-private F64X2 lowering; canonical Core IR still has no SIMD type or opcode. The production-frontend TypeScript loop is compiled and interpreted, and four scale/bias/initial-accumulator cases are checked bit-for-bit against the unrolled scalar Core IR interpreter result. The lowerer correctly retains that source-generated function on portable OGMB because the current frontend Core IR still has Dynamic/Boxed entry facts and lexical-environment operations; TypeScript annotations are not treated as runtime Number guards. Separately, the existing verified `positive-loop-carried-values.json` fixture is measured as a synthetic typed Core IR loop with a real CFG backedge through Cranelift scalar and LLVM O2. The latter is not presented as native compilation of the TypeScript source.

**Debug metadata.** A Gimli DWARF5 companion object is generated for the Cranelift and LLVM candidate functions. It has a compilation unit, subprogram DIE and one relocated entry line row. The companion is linked with the candidate shared object and inspected by `llvm-dwarfdump-18`. This is only a minimal source/function metadata feasibility probe: it does not prove backend-native debug emission, variable locations, inlining, CFI/unwind, debugger-frame reconstruction, or source stepping. OGM-69/70 still own production debug support.

**Initial target support.** The NO-GO support matrix is explicit and empty: no production native target is claimed. `x86_64-unknown-linux-gnu` is the sole bounded OGM-64/65 object/link/execute evidence target. AArch64 Linux, x86-64 Windows, x86-64 macOS and Apple Silicon remain unverified; minimum OS/ABI/CPU baselines are not ratified. Physical low-/mid-range ARM64 has not been tested, so low-end ARM64 stays conditional/unsupported.

**Consumer-cost boundary.** The OGM-100 artifact historically leaves all 16 Brick Breaker functions with `native_eligibility=not_assessed`. The OGM-62 task runner now recompiles the byte-identical pinned TypeScript source and applies the OGM-63 lowerer to each function, reporting native candidate profiles and portable fallback diagnostics. This inventory is not a native consumer run: any candidate function still needs the real EngineApi/Runtime host lifecycle before whole-consumer native p50/p95/p99, RSS/heap, helper/boxing, GC, cold-start and package-size costs can be claimed. No such cost is fabricated; the whole-consumer gate remains NO-GO.

**Build-time supply chain.** The compared versions remain build-time only: Cranelift 0.137.2, LLVM 18.1.3/Inkwell 0.11.0, object 0.40.0 and the Gimli 0.33.0 selection-probe dependency. Upstream metadata identifies Inkwell as Apache-2.0, Gimli as MIT OR Apache-2.0 (Rust 1.88 minimum), LLVM as Apache-2.0 with LLVM exceptions, and the Cranelift codegen family as Apache-2.0 with LLVM exceptions. CI uses Rust 1.100.0. This is a bounded candidate inventory, not a legal review of all transitive crates or a ratified MSRV; no production dependency or runtime package change is introduced.

### Reproduction

On the task-scoped x86-64 Linux CI runner with LLVM/Clang 18 and Rust 1.100.0:

```sh
cargo fmt --manifest-path benchmarks/backend-codegen/Cargo.toml -- --check
cargo clippy --manifest-path benchmarks/backend-codegen/Cargo.toml --all-targets --all-features --locked -- -D warnings
cargo test --manifest-path benchmarks/backend-codegen/Cargo.toml --all-features --locked
OGMA_SOURCE_REVISION="$GITHUB_SHA" cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --bin ogma-ogm62-selection-evidence --locked --release -- "$RUNNER_TEMP/ogm62-selection-evidence.json" "$RUNNER_TEMP/ogm62-selection-artifacts"
```

The task-scoped CI job validates exact interpreter parity, vector instructions, all raw samples, linked DWARF5 sections/relocations and the empty production target set, then uploads the JSON report and native objects/shared libraries.



### Production-frontend loop and consumer eligibility probes

The source-level loop profile is intentionally portable: the real TypeScript frontend emits a named function plus a top-level wrapper, lexical environment operations and Dynamic/Boxed entry facts. The task runner records every fail-closed fallback reason and retains four bitwise interpreter comparisons to the equivalent unrolled scalar Core IR. A separate, verified typed loop-carried Core IR fixture (`benchmarks/backend-codegen/fixtures/ogm62-loop-carried-number.coreir`) supplies the actual Cranelift scalar versus LLVM O2 loop-CFG comparison. It has a real backedge and a Number/F64 `js.subtract` update; conservative effect metadata is retained and may be elided only after the lowerer proves the operation safe. There is no boxed intermediate or GC root in this fixture. The report compares both native candidates bitwise with the production interpreter, retains 101 interleaved samples and captures LLVM pre/post optimization IR. This is a synthetic typed workload, not evidence that the production TypeScript loop is AOT-eligible.

The pinned Brick Breaker source was revalidated byte-for-byte against cge-experiments baseline commit `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c` (source blob `404916d5416077528920d9dbbf5a4769f5c8a502`). The task-specific evidence runner recompiles this exact TypeScript source through the production frontend/compiler, enumerates its Core IR functions and runs each through the native-lowering eligibility decision. The report records every AOT-eligible profile and every portable fallback with its diagnostics. This is an eligibility inventory, not a native consumer run: any eligible functions still require the real EngineApi/Runtime/host execution lifecycle before whole-consumer native cost can be claimed.


The linked size comparison includes the same minimal DWARF5 companion payload for all three direct-kernel candidate libraries (Cranelift scalar, Cranelift explicit F64X2, LLVM O2). Each companion is linked into its candidate shared object and independently inspected with `llvm-dwarfdump-18`. Per-sample timing also includes sample mean, standard deviation, coefficient of variation, standard error and a two-sided 95% Student-t interval for the mean (101 samples, 100 degrees of freedom), in addition to raw samples and p50/p95/p99. The confidence interval is for the arithmetic mean on that runner; it is not a median interval or a cross-machine guarantee.

## OGM-62 exact-head evidence snapshot — d90c34c (2026-12-15)

The reference selection evidence was generated from exact PR head `d90c34c107b5453af5da44860d72e31a6c28186c` in [successful CI Fast run 49569083140](https://github.com/AiratGaliev/ogma/actions/runs/49569083140). All four relevant jobs passed: `fast-checks`, OGM-30, OGM-31 and OGM-62. Artifacts (90-day retention): [OGM-30](https://github.com/AiratGaliev/ogma/actions/runs/49569083140/artifacts/16893933179), [OGM-31](https://github.com/AiratGaliev/ogma/actions/runs/49569083140/artifacts/16893602985) and [OGM-62](https://github.com/AiratGaliev/ogma/actions/runs/49569083140/artifacts/16895731996).

The OGM-62 selection probe ran on AMD EPYC 7763 64-Core Processor, `x86_64-unknown-linux-gnu`, Rust 1.100.0 and LLVM/Clang 18.1.3. Sampling: 5 warmups, 101 interleaved samples, 10,000 calls per sample.

**Independent-value scalar Core IR kernel.** The verified, unrolled five-value plan passed 15 bitwise interpreter checks across Cranelift scalar, explicit Cranelift F64X2 and LLVM O2. p50/p95/p99 are ns/call:

| Candidate | p50 | p95 | p99 | Packed FP | Object / shared library |
|---|---:|---:|---:|---|---:|
| Cranelift scalar | 3.9974 | 4.0476 | 4.0996 | none | 720 B / 15,720 B |
| Cranelift explicit F64X2 | 4.6888 | 5.3760 | 6.4310 | 128-bit | 768 B / 15,728 B |
| LLVM O2 | 3.9003 | 4.5975 | 5.7167 | none observed | 624 B / 15,720 B |

The explicit Cranelift vector path emitted packed instructions but was slower at p50 than Cranelift scalar on this register-only microkernel. LLVM O2 emitted no packed FP instructions. This is not a TypedArray, memory-throughput, alias-guard or production SIMD result.

**Synthetic typed loop-carried Core IR.** Both candidates consumed the same verified CFG plan with a real backedge and passed 8 bitwise interpreter parity checks. p50/p95/p99: Cranelift scalar 6.4821/7.3206/10.9554 ns/call; LLVM O2 6.1735/6.6384/8.3426 ns/call. Neither emitted packed FP instructions. This is a recurrence, not an independent-lane SIMD workload.

**Production TypeScript loop.** `sumFiveMapped` was parsed and compiled by the production frontend/compiler but remained on portable OGMB due Dynamic/Boxed entry, lexical-environment operations and dynamic arithmetic/comparison. Four interpreter cases matched the equivalent unrolled scalar Core IR interpreter bit-for-bit; no native comparison was run for this source function.

**Pinned Brick Breaker.** The exact cge-experiments source at commit `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c` (blob `404916d5416077528920d9dbbf5a4769f5c8a502`) was recompiled. The task-specific OGM-63 lowering pass accepted 0/16 FunctionDocuments for native AOT and assigned all 16 to portable fallback. This is the current lowerer's result, not a claim that the source functions are inherently ineligible for a future AOT compiler. The native EngineApi/Runtime game lifecycle was not executed.

**Supplemental OGM-30 C memory-loop SIMD probe.** The separate C kernel `dst[i] = a[i] * scale + b[i]` vectorized under Clang/LLVM to 8 f64 lanes (512-bit) and used explicit Cranelift F64X2 (2 lanes, 128-bit). p50 was 0.2612 ns/element for LLVM auto, 0.3461 for LLVM scalar, 0.4124 for Cranelift explicit F64X2 and 0.8233 for Cranelift scalar. All variants passed 11 bit-exact length checks. The kernel is C, not canonical Core IR or JavaScript/TypedArray semantics; disjoint buffers are a caller precondition and no runtime alias guard is measured. This does not close the production SIMD gate.

**Debug and target matrix.** Three Gimli DWARF5 companions were linked and inspected; each had 7 relocations and `.debug_info`, `.debug_abbrev`, `.debug_line`. This is a minimal function/entry-line feasibility probe, not variable locations, CFI/unwind or debugger stepping. The production target matrix remains empty; only x86-64 Linux has bounded evidence. Windows, macOS, AArch64 and physical low-/mid-range ARM64 remain unverified.

The decision remains **NO-GO**: independent-lane loop-shaped canonical Core IR, JS memory/type/alias/bounds guards, native consumer execution, general cross-tier transitions, whole-consumer costs, production debug integration and a ratified target matrix remain open. No production backend or production codegen dependency is introduced.

### Latest PR validation after the evidence snapshot

The 2026-12-20 text above is retained as historical evidence. The current code/evidence head and exact-head validation are recorded in [reassessment-2026-12-25.md](reassessment-2026-12-25.md); later code increments changed the native-call boundary and target-proof coverage.
