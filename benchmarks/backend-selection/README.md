# OGM-62 — production native backend selection gate

This directory records the production backend decision for M3. It is separate from the historical M0 prototype decision in ../backend-codegen/decision-record.md.

## Outcome

**NO-GO for production backend selection (reassessed 2026-12-14).** OGM-63, OGM-64 and OGM-65 now provide bounded, real evidence for both Cranelift and LLVM: common Core IR lowering, object emission/link/execute, and Runtime-managed native GC roots/safepoints. Neither backend is selected; no production dependency or codegen crate is added. The remaining hard gates are target-matrix coverage, general cross-tier calls/exceptions, consumer execution/eligibility, Core-IR SIMD, whole-consumer cost and debug metadata.

This is a deliberate NO-GO, not a claim that the candidates are unusable or equivalent. Cranelift is much faster to compile in the bounded OGM-30 profiles, but those measurements are not a representative end-to-end native consumer. A single x86-64 Linux host proof does not satisfy the architecture's Windows/Linux/macOS/ARM64 target direction.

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

## Remaining production gates after OGM-63/64/65

- General native/interpreter execution transitions, reentrant callbacks and exception/completion propagation remain open (OGM-66). OGM-65 callback cleanup and native roots cover bounded synchronous proof profiles only.
- The initial native target matrix is not ratified. OGM-64/65 have real object/link/execute evidence only for `x86_64-unknown-linux-gnu`; AArch64, Windows and macOS target triples remain unverified.
- Brick Breaker still has 16 portable interpreter functions with `native_eligibility=not_assessed`; its host-backed EngineApi lifecycle has not run.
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
