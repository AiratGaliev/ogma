# OGM-62 — production native backend selection gate

This directory records the production decision gate for M3. It is deliberately separate from the M0 prototype decision in ../backend-codegen/decision-record.md.

## Outcome

**NO-GO for selecting a production backend at the current evidence revision.** No production AOT backend dependency or codegen crate is introduced. Cranelift remains the leading M0 candidate for a later re-evaluation; LLVM remains the comparative reference. Neither is declared the production backend.

This is not a claim that the candidates are equivalent or unusable. A bounded production embedding Runtime/ABI/GC feasibility path now passes for one exact Number/F64 source profile, but general AOT correctness, native frame/root integration and target gates remain unproven.

## Evidence sources

- OGM-30 M0: historical five-fixture screening run; its original raw report and caveats remain in ../backend-codegen/results/ogm30-report.json.gz and ../backend-codegen/decision-record.md.
- OGM-30/31 latest OGM-62 run: tested revision `d0043e2a5cb75ededc045faf97c20b94aa6614c7`, workflow [48590455762](https://github.com/AiratGaliev/ogma/actions/runs/48590455762); Fast CI, OGM-30 and OGM-31 all passed. It ran on Linux 7.0.0-1020-azure / AMD EPYC 9V74, Rust 1.100.0, LLVM/Clang 18.1.3, 101 samples and three warmups. The full OGM-30 report/raw arrays and native/SIMD artifacts are in [16426921822](https://github.com/AiratGaliev/ogma/actions/runs/48590455762/artifacts/16426921822); OGM-31 proof and compiled evidence are in [16427520074](https://github.com/AiratGaliev/ogma/actions/runs/48590455762/artifacts/16427520074), both retained for 90 days. The committed raw gzip file remains historical (run 48498285503 / revision `3f9c58e`) and is not the current sample set.
- OGM-30 SIMD microkernel: the separate C probe reports LLVM auto-vectorization at width 8 f64 (p50 0.2594 ns/element), LLVM scalar 0.3449, Cranelift explicit F64X2 0.4130 and Cranelift scalar 0.8223. All four variants pass exact f64-bit checks over 11 lengths. LLVM uses eight lanes while Cranelift uses two; this is not width-matched, not canonical Core IR/JS/TypedArray semantics, and the production SIMD gate remains unmet.
- OGM-31/32: portable/native fixture execution and a versioned mock AOT host-call table. `all_equal=true` for eight observable cases across portable register, portable stack, Cranelift and LLVM; all ten OGM-31 acceptance flags are true. This remains a bounded M0 mock-ABI proof, not the production Ogma embedding Runtime or a general Core IR lowerer.
- Production source pipeline: `ogma-frontend::parse` and `ogma-compiler::compile` now feed one narrow source-derived Number/F64 branch into both profile adapters. The same Core IR is also compiled to OGMB and executed by the production `ogma-interpreter`; the native result and portable result both equal `11.0`. This is explicitly one shape-checked profile, not general native lowering.
- Pinned OGM-100 consumer audit: `cge-experiments/rust-brick-breaker/scripts/game.ts` at `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c` passes the TypeScript frontend and Core IR compiler; 16 Core IR function documents compile into and load as 16 OGMB artifacts. The consumer was not run through its EngineApi host lifecycle and no per-function native eligibility is claimed; all 16 functions remain on portable fallback in this decision.
- Production execution boundary: Engine -> Runtime -> Context::load_module -> Context::execute runs verified OGMB through the register interpreter and shared Runtime.
- Bounded production-native feasibility probe: the same production-compiler OGMB module is loaded into a real `ogma-embedding` Engine/Runtime/Context. A JavaScript wrapper receives the registered native host Function as an explicit argument; its callback invokes the Cranelift/LLVM shared-library function, returns a Number via `ogma_context_create_number`, and forces collection with `ogma_context_collect_unrooted`. Both candidates return the interpreter result `11.0`; each records 104,001 callback invocations and 104,001 forced collections (one validation call plus 104,000 measured calls). This proves a bounded production ABI/callback/GC path, not direct AOT Runtime dispatch, native frame lifecycle or stack-map safety. The wrapper/host-call route p50 is 11.408 µs for Cranelift and 11.821 µs for LLVM versus ~2.085 µs for direct interpreter execution; these are different call boundaries, not an AOT speed comparison.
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

The latest full report and current raw arrays are in OGM-30 artifact [16426921822](https://github.com/AiratGaliev/ogma/actions/runs/48590455762/artifacts/16426921822); OGM-31 proof artifacts are in [16427520074](https://github.com/AiratGaliev/ogma/actions/runs/48590455762/artifacts/16427520074). The committed gzip archive is preserved as historical evidence from run 48498285503, not as the latest data. The lockfile remains long-lived and repository-versioned.

## Reopening the decision

Re-evaluate the decision only when one benchmark run can feed byte-identical production-produced Core IR into both candidate adapters and compare them against the production interpreter/Runtime and host ABI; include a bounded real-consumer AOT-eligibility/fallback report; run matched throughput- and size-oriented configurations; inspect scalar-loop vectorization; and perform real object emission, relocation, linking and execution for every claimed target. ARM64 low-end support remains conditional until physical-device measurements exist.

Until those gates pass, keep the frontend, canonical Core IR, Runtime and portable interpreter independent of either native backend.
