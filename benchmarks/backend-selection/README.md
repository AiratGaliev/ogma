# OGM-62 — production native backend selection gate

This directory records the production backend decision for M3. It is separate from the historical M0 prototype decision in ../backend-codegen/decision-record.md.

## Outcome

**NO-GO for production backend selection.** Neither Cranelift nor LLVM is selected as Ogma's production AOT backend. No production backend dependency or codegen crate is introduced. Cranelift remains a promising bounded compile-time candidate; LLVM remains a comparative reference. The available evidence does not pass the production Core IR, Runtime/GC, consumer and target hard gates.

This is a deliberate NO-GO, not a claim that the candidates are unusable or equivalent. OGM-62 explicitly permits NO-GO when neither candidate has sufficient correctness and platform evidence.

## Latest evidence

The measured implementation revision is 4458bd6c62901420bc1481b111d468860516a4d4. Fast CI, OGM-30 and OGM-31 passed in [workflow 48740999115](https://github.com/AiratGaliev/ogma/actions/runs/48740999115).

- OGM-30 throughput and size reports, raw arrays, compiler peak RSS, production Runtime peak RSS, SIMD machine-code artifacts and resolved Cargo.lock: [artifact 16498688962](https://github.com/AiratGaliev/ogma/actions/runs/48740999115/artifacts/16498688962).
- OGM-31 same-Core-IR portable/native proof and native objects: [artifact 16498364386](https://github.com/AiratGaliev/ogma/actions/runs/48740999115/artifacts/16498364386).
- Both workflow artifacts have 90-day retention. The committed gzip raw-sample archive remains historical; the workflow artifacts hold the current measurement arrays.

Environment: Linux 7.0.0-1020-azure, Intel Xeon Platinum 8573C, LLVM target CPU sapphirerapids, x86_64-unknown-linux-gnu; Rust 1.100.0, LLVM/Clang 18.1.3; 3 warmups, 101 samples and 50,000 iterations/sample.

## Comparative profiles

Two Release optimization goals were run against the same bounded corpus:

| Goal | Cranelift | LLVM |
|---|---|---|
| Throughput | opt_level=speed | OptimizationLevel::Default |
| Size | opt_level=speed_and_size | OptimizationLevel::Less |

These are representative mappings of equivalent goals, not identical backend flags. Compile/link warmups and 101 steady-state samples use alternating AB/BA order.

| Goal / metric | Cranelift | LLVM |
|---|---:|---:|
| Throughput compile p50 | 755,561 ns | 6,193,388 ns |
| Throughput link p50 | 59,590,354 ns | 59,826,775 ns |
| Size compile p50 | 738,548 ns | 6,188,714 ns |
| Size link p50 | 58,631,497 ns | 58,656,971 ns |
| Object size (both goals) | 3,104 B | 3,368 B |
| Shared library size (both goals) | 30,632 B | 26,624 B |

Paired compile/link raw arrays and 95% confidence intervals are in the machine-readable evidence summary. Compile intervals strongly favour Cranelift on these profile adapters; link intervals include zero. The size goal does not reduce the emitted object or shared-library size for this exact-profile corpus. Runtime fixture p50 values are mixed; fixture runtime timings are serial inside each candidate's independently initialized OGM-19 proof Runtime and are not paired cross-backend statistics.

## Cost and Runtime evidence

Isolated peak RSS per process:

| Process | Throughput CRL | Throughput LLVM | Size CRL | Size LLVM |
|---|---:|---:|---:|---:|
| Compiler benchmark | 78,500 KiB | 78,464 KiB | 78,464 KiB | 78,504 KiB |
| Production Runtime probe | 4,968 KiB | 4,860 KiB | 4,860 KiB | 4,860 KiB |

Production Runtime feasibility: both backends return 11.0, matching the production interpreter, and each performs 104,001 production host-callback invocations and forced collections. The probe enters native code through a JavaScript wrapper and registered C host callback; it is not direct native Runtime dispatch or an AOT speed comparison. It covers one no-argument Number/F64 branch only.

The installed LLVM/Clang build-toolchain packages total 446,670 KiB on the measured runner. This is build-machine footprint, not an end-user deployment package measurement.

## Remaining production gates

- General semantics-preserving lowering for representative production-produced Core IR and direct Runtime-native dispatch (OGM-63/64).
- Production native frame/root lifecycle, collector-integrated stack maps and safepoints (OGM-65).
- Whole Brick Breaker EngineApi lifecycle and meaningful per-function AOT eligibility. All 16 functions currently have explicit records and remain on portable OGMB/interpreter fallback; eligibility is not assessed, not asserted ineligible.
- Production SIMD over canonical Core IR/JavaScript or TypedArray semantics, matching widths, numerical constraints and alias/type guards. The current C microkernel is separately labelled feasibility evidence only.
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

/usr/bin/time -v -o /tmp/ogm30-rss-cranelift.txt \
  target-ogm30/release/ogma-backend-codegen-benchmark \
  --compile-only-backend cranelift --optimization-goal throughput \
  --revision "$(git rev-parse HEAD)" --output /tmp/cranelift-throughput.o
~~~

The CI workflow runs the four isolated compiler RSS combinations (both backends × both goals), validates all resource/report JSON and uploads raw arrays, time-v logs, objects and libraries. The production Runtime probe measures its own child-process peak RSS. Runtime fixture distributions remain isolated in each backend's initialized proof Runtime; the production interpreter/native probe interleaves the two routes within each candidate process.

## Committed evidence archive

- results/ogm62-evidence-summary.json — current bounded profile statistics, process RSS, consumer and gate summary.
- results/ogm62-evidence-manifest.json — source revision, workflow/artifact IDs, lockfile and verification metadata.
- results/ogm62-raw-samples.json.gz — historical raw samples; latest full arrays are in the workflow artifact.
- results/ogm30-Cargo.lock.gz — historical lock archive; the exact latest run lock SHA-256 is recorded in the manifest and the raw Cargo.lock is in artifact 16498688962.

## Reopening the decision

Choose a production backend only after the remaining production Core IR, Runtime/GC, consumer and target hard gates are met in one reproducible evidence run. If one candidate then satisfies the constraints, add only that candidate's minimal build-time codegen crate. Keep the rejected backend as a reference adapter. Until then, retain the canonical backend-neutral Core IR, OGMB and portable interpreter as the production path.
