# OGM-62 — production native backend selection gate

This directory records the production decision gate for M3. It is deliberately separate from the M0 prototype decision in ../backend-codegen/decision-record.md.

## Outcome

**NO-GO for selecting a production backend at the current evidence revision.** No production AOT backend dependency or codegen crate is introduced. Cranelift remains the leading M0 candidate for a later re-evaluation; LLVM remains the comparative reference. Neither is declared the production backend.

This is not a claim that the candidates are equivalent or unusable. A bounded production embedding Runtime/ABI/GC feasibility path now passes for one exact Number/F64 source profile, but general AOT correctness, native frame/root integration and target gates remain unproven.

## Evidence sources

- OGM-30 M0: historical five-fixture screening run; its original raw report and caveats remain in ../backend-codegen/results/ogm30-report.json.gz and ../backend-codegen/decision-record.md.
- OGM-30/31 decision evidence: revision `0d38adc5a3a36b5007f6651e502472678fb6d52d`, workflow [48621884089](https://github.com/AiratGaliev/ogma/actions/runs/48621884089); Fast CI, OGM-30 and OGM-31 passed. Runner: Linux 7.0.0-1020-azure / INTEL(R) XEON(R) PLATINUM 8573C; LLVM target CPU `sapphirerapids`; Rust 1.100.0, LLVM/Clang 18.1.3; 101 samples and 3 warmups. OGM-30 report/raw arrays: [16444300987](https://github.com/AiratGaliev/ogma/actions/runs/48621884089/artifacts/16444300987); OGM-31 proof: [16445340257](https://github.com/AiratGaliev/ogma/actions/runs/48621884089/artifacts/16445340257); both retained 90 days until 2027-03-10. Committed gzip raw archive remains historical (run 48498285503 / revision `3f9c58e`).
- OGM-30 SIMD microkernel: LLVM auto-vectorizes four f64 lanes / 256 bit (p50 0.31737 ns/element), LLVM scalar 0.47151, Cranelift explicit F64X2 0.35892 and Cranelift scalar 0.66828. Exact f64-bit checks pass over 11 lengths. Widths differ (4 vs 2), this is not production Core IR/JS TypedArray semantics and the production SIMD gate remains unmet.
- OGM-31/32: portable/native fixture execution and a versioned mock AOT host-call table. `all_equal=true` for eight observable cases across portable register, portable stack, Cranelift and LLVM; all ten OGM-31 acceptance flags are true. This remains a bounded M0 mock-ABI proof, not the production Ogma embedding Runtime or a general Core IR lowerer.
- Production source pipeline: `ogma-frontend::parse` and `ogma-compiler::compile` now feed one narrow source-derived Number/F64 branch into both profile adapters. The same Core IR is also compiled to OGMB and executed by the production `ogma-interpreter`; the native result and portable result both equal `11.0`. This is explicitly one shape-checked profile, not general native lowering.
- Pinned OGM-100 consumer audit: `cge-experiments/rust-brick-breaker/scripts/game.ts` at `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c` passes the TypeScript frontend and Core IR compiler; 16 Core IR function documents compile into and load as 16 OGMB artifacts. The consumer was not run through its EngineApi host lifecycle and no per-function native eligibility is claimed; all 16 functions remain on portable fallback in this decision.
- Production execution boundary: Engine -> Runtime -> Context::load_module -> Context::execute runs verified OGMB through the register interpreter and shared Runtime.
- Bounded production-native feasibility probe: both candidates return 11.0 through production embedding ABI/GC with 104,001 callbacks/forced collections each. Latest wrapper/host path p50: 13.508 µs Cranelift, 13.414 µs LLVM; direct interpreter p50: 2.242 / 2.155 µs. Different call boundaries; not an AOT comparison or direct Runtime native dispatch.
- OGM-100: cge-experiments Brick Breaker is pinned at commit 91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c. Its OGM-100 acceptance explicitly scoped the consumer to interpreter-only execution and excluded Native AOT.

The gate-by-gate audit, including the distinction between bounded evidence and missing production gates, is in decision-record.md and gate-matrix.json. The decision remains **NO-GO**: the current evidence is not sufficient to choose a production backend.

## Reproduction of existing prototype evidence

From the repository root, on the pinned Rust toolchain and an Ubuntu 24.04 x86-64 runner with LLVM 18 and Clang 18 installed:

    # Recreate the isolated benchmark lock from the workspace-pinned graph (same as CI):
    cp Cargo.lock benchmarks/backend-codegen/Cargo.lock
    cargo metadata --manifest-path benchmarks/backend-codegen/Cargo.toml --format-version 1 > /dev/null
    cargo fmt --manifest-path benchmarks/backend-codegen/Cargo.toml -- --check
    cargo clippy --manifest-path benchmarks/backend-codegen/Cargo.toml --all-targets --all-features --locked -- -D warnings
    cargo test --manifest-path benchmarks/backend-codegen/Cargo.toml --all-features --locked
    cargo build --manifest-path benchmarks/backend-codegen/Cargo.toml --bin ogma-production-runtime-probe --locked --release
    cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --bin ogma-backend-codegen-benchmark --locked --release -- --iterations 50000 --warmups 3 --samples 101 --simd-probe --revision "$(git rev-parse HEAD)" --output /tmp/ogm30-report.json

The OGM-31 portable/native fixture proof is reproduced using the commands in ../dual-backend/README.md. The exact generated Cargo lock and complete raw measurement arrays are included in the OGM-30/31 Actions artifacts for the measured revision. The repository commits the compact evidence summary and a historical raw archive from the previous verified run; the latest complete raw arrays remain available for 90 days in the OGM-30 artifact linked above. The source-derived profile and pinned Brick Breaker audit run as part of `ogma-backend-codegen-benchmark`; both are bounded evidence only and do not close the production Runtime, SIMD, target-matrix or matched-optimization gates.

## Committed evidence archive

| File | Content | SHA-256 |
|---|---|---|
| `results/ogm62-evidence-summary.json` | Compact medians, target/environment, consumer and gate summary | JSON |
| `results/ogm62-raw-samples.json.gz` | Historical 101-sample arrays from run 48498285503 / revision `3f9c58e490b4858642439232e5624cd5c5de9a4a` | `746379dd06b07014cf780b5bd3cf28f9128aa26200e55217faada7306779fb2c` |
| `results/ogm30-Cargo.lock.gz` | Exact standalone benchmark dependency lock from the measured OGM-30/31 run | `82398dbc42b7dbfe8dd2dec026dccad36be031492d4fc7cad4753bdb09a9a700` |

The uncompressed lockfile SHA-256 is `a03b4ab1a33f5991182a5337f0d26552d19fdb45e736177dfeac9c1e2340669c`. Verify the archive with:

```sh
gzip -t benchmarks/backend-selection/results/ogm62-raw-samples.json.gz
gzip -t benchmarks/backend-selection/results/ogm30-Cargo.lock.gz
gzip -dc benchmarks/backend-selection/results/ogm62-raw-samples.json.gz | python -m json.tool > /dev/null
gzip -dc benchmarks/backend-selection/results/ogm30-Cargo.lock.gz | sha256sum
```

The current full report and raw arrays are in OGM-30 artifact [16444300987](https://github.com/AiratGaliev/ogma/actions/runs/48621884089/artifacts/16444300987); OGM-31 proof artifacts are in [16445340257](https://github.com/AiratGaliev/ogma/actions/runs/48621884089/artifacts/16445340257). The committed gzip remains historical.

## Reopening the decision

Re-evaluate the decision only when one benchmark run can feed byte-identical production-produced Core IR into both candidate adapters and compare them against the production interpreter/Runtime and host ABI; include a bounded real-consumer AOT-eligibility/fallback report; run matched throughput- and size-oriented configurations; inspect scalar-loop vectorization; and perform real object emission, relocation, linking and execution for every claimed target. ARM64 low-end support remains conditional until physical-device measurements exist.

Until those gates pass, keep the frontend, canonical Core IR, Runtime and portable interpreter independent of either native backend.
