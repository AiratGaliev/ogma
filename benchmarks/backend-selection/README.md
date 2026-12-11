# OGM-62 — production native backend selection gate

This directory records the production backend decision for M3. It is separate from the historical M0 prototype decision in ../backend-codegen/decision-record.md.

## Outcome

**NO-GO for production backend selection.** Neither Cranelift nor LLVM is selected as Ogma's production AOT backend. No production backend dependency or codegen crate is introduced. Cranelift shows a substantially shorter compile time on the bounded adapter corpus, but that alone is not sufficient to choose it: link intervals overlap, runtime fixture results are mixed, and production Core IR, Runtime/GC, consumer and target hard gates remain open.

This is a deliberate NO-GO, not a claim that the candidates are unusable or equivalent. The bounded production Runtime callback/collection probe passes for one exact source-derived Number/F64 profile, while a general AOT execution pipeline remains absent.

## Latest PIC-corrected evidence

The measured source revision is 4c4c80e570bf557c372aeb4dbf115c78c3fb6a02. Fast CI, OGM-30 and OGM-31 passed in [workflow 48753605130](https://github.com/AiratGaliev/ogma/actions/runs/48753605130).

- OGM-30 throughput and size reports, raw arrays, compiler/Runtime peak RSS, SIMD artifacts and exact Cargo.lock: [artifact 16505975377](https://github.com/AiratGaliev/ogma/actions/runs/48753605130/artifacts/16505975377).
- OGM-31 same-Core-IR portable/native proof and PIC native objects: [artifact 16503679478](https://github.com/AiratGaliev/ogma/actions/runs/48753605130/artifacts/16503679478).
- Both artifacts have 90-day retention. The committed gzip raw-sample archive is historical; the latest PIC-corrected arrays are in the workflow artifacts.

Environment: Linux 7.0.0-1020-azure, AMD EPYC 9V45 96-Core Processor, x86_64-unknown-linux-gnu; Rust 1.100.0, LLVM/Clang 18.1.3; 3 warmups, 101 samples and 50,000 iterations/sample. Both object backends explicitly emit position-independent code: Cranelift is_pic=true, LLVM RelocMode::PIC.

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
| Throughput compile p50 | 463,373 ns | 3,990,839 ns |
| Throughput link p50 | 43,746,549 ns | 43,711,776 ns |
| Size compile p50 | 489,131 ns | 4,183,950 ns |
| Size link p50 | 43,793,755 ns | 44,033,108 ns |
| Object size (both goals) | 3,032 B | 3,368 B |
| Shared library size (both goals) | 26,536 B | 26,624 B |

Paired compile/link distributions and 95% intervals are in results/ogm62-evidence-summary.json. Both compile intervals strongly favour Cranelift on these profile adapters; both link intervals include zero. The size goal does not change emitted object/shared-library sizes on this exact-profile corpus. Runtime fixture p50s are mixed and are not paired across backends because each candidate's fixtures run in their own initialized OGM-19 proof Runtime.

## Cost and production Runtime evidence

Isolated peak RSS per process:

| Process | Throughput CRL | Throughput LLVM | Size CRL | Size LLVM |
|---|---:|---:|---:|---:|
| Compiler benchmark process | 78,496 KiB | 78,432 KiB | 78,364 KiB | 78,312 KiB |
| Production Runtime probe child | 4,972 KiB | 4,984 KiB | 4,840 KiB | 4,984 KiB |

Production Runtime feasibility: both backends return 11.0, matching the production interpreter, and each performs 104,001 production host-callback invocations and forced collections. The probe enters native code through a JavaScript wrapper and registered C host callback; it is not direct native Runtime dispatch or an AOT speed comparison. It covers one no-argument Number/F64 branch only.

The installed LLVM/Clang build-toolchain packages total 446,670 KiB on the measured runner. This is build-machine footprint, not an end-user deployment package measurement.

## SIMD/vectorization feasibility

The throughput job runs an isolated C scale/add microkernel, dst[i] = a[i] * scale + b[i]. It is not canonical Core IR, JavaScript or TypedArray semantics. LLVM's auto-vectorizer emits eight f64 lanes (512 bit, interleave count 4); Cranelift uses explicit F64X2 (two lanes, 128 bit). Cranelift automatic vectorization is not assessed in this microkernel.

| Variant | Vector width | p50 ns/element | Bandwidth |
|---|---:|---:|---:|
| LLVM auto | 8 × f64 / 512 bit | 0.19380 | 123.84 GB/s |
| LLVM scalar | Scalar | 0.29734 | 80.72 GB/s |
| Cranelift explicit F64X2 | 2 × f64 / 128 bit | 0.23759 | 101.01 GB/s |
| Cranelift scalar CLIF | Scalar | 0.46960 | 51.11 GB/s |

All four variants pass exact f64-bit checks for 11 lengths. Widths differ, the Cranelift automatic vectorizer is not evaluated, disjoint buffers are a caller precondition without runtime alias guards, and only x86-64 ran. The production Core IR/JavaScript/TypedArray SIMD gate remains partial.

## Remaining production gates

- General semantics-preserving lowering for representative production-produced Core IR and direct Runtime-native dispatch (OGM-63/64).
- Production native frame/root lifecycle, collector-integrated stack maps and safepoints (OGM-65).
- Full Brick Breaker EngineApi lifecycle and meaningful per-function AOT eligibility. All 16 functions have explicit records and remain on portable OGMB/interpreter fallback; eligibility is not_assessed, not asserted ineligible.
- Production SIMD over canonical Core IR/JavaScript or TypedArray semantics, matching widths, numerical constraints and alias/type guards.
- Whole-consumer heap/GC/runtime costs and shipped deployment footprint.
- Real object emission, relocation, linking and execution beyond x86-64 Linux. AArch64 Linux, Windows MSVC x86-64 and Apple Silicon are target-lookup-only; no physical low-/mid-range ARM64 evidence exists.
- Production exception transitions and debug metadata (OGM-64/69/70/71).

The gate-by-gate state and reopening criteria are in decision-record.md and gate-matrix.json. Interpreter-only dependency isolation is verified by Fast CI for default, no-default-features and all-features profiles of ogma-interpreter and ogma-embedding.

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
- results/ogm30-Cargo.lock.gz — historical lock archive; the exact latest run lock SHA-256 is recorded in the manifest and raw Cargo.lock is in artifact 16505975377.

## Reopening the decision

Choose a production backend only after the remaining production Core IR, Runtime/GC, consumer and target hard gates are met in one reproducible evidence run. If one candidate then satisfies the constraints, add only that candidate's minimal build-time codegen crate. Keep the rejected backend as a reference adapter. Until then, retain the canonical backend-neutral Core IR, OGMB and portable interpreter as the production path.
