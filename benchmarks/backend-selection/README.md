# OGM-62 — production native backend selection gate

This directory records the production decision gate for M3. It is deliberately separate from the M0 prototype decision in ../backend-codegen/decision-record.md.

## Outcome

**NO-GO for selecting a production backend at the current evidence revision.** No production AOT backend dependency or codegen crate is introduced. Cranelift remains the leading M0 candidate for a later re-evaluation; LLVM remains the comparative reference. Neither is declared the production backend.

This is not a claim that the candidates are equivalent or unusable. It means the mandatory correctness, Runtime/ABI and target gates have not yet been demonstrated by the existing evidence.

## Evidence sources

- OGM-30 M0: historical five-fixture screening run; its original raw report and caveats remain in ../backend-codegen/results/ogm30-report.json.gz and ../backend-codegen/decision-record.md.
- OGM-30/31 final OGM-62 rerun: pinned to source revision `7525bc35d9a68b7e5d16b8d6fbe068a5bf85f334`; 101 steady-state samples, three warmups, Rust 1.100.0, LLVM/Clang 18.1.3, Linux Azure x86-64 / AMD EPYC 7763. The compact committed summary is in results/ogm62-evidence-summary.json. Full raw OGM-30 and OGM-31 JSON, generated lockfiles, and native object/OGMB artifacts are preserved in [successful GitHub Actions run 48492432141](https://github.com/AiratGaliev/ogma/actions/runs/48492432141) (artifacts `ogm30-backend-comparison-evidence` and `ogm31-dual-backend-execution-proof`). Fast CI, OGM-30 and OGM-31 all passed on this head.
- OGM-30 SIMD microkernel: LLVM auto-vectorizer emits 8-wide f64 instructions, while Cranelift 0.137.2's measured x64 path accepts explicit F64X2 only; all four scalar/vector variants pass exact output checks. This is a C codegen probe, not production Core IR/JS SIMD support. The per-target and production-semantic SIMD gate remains only partially addressed.
- OGM-31/32: portable/native fixture execution and a versioned mock AOT host-call table. `all_equal=true` for eight observable cases across portable register, portable stack, Cranelift and LLVM; all ten OGM-31 acceptance flags are true. This remains a bounded M0 mock-ABI proof, not the production Ogma embedding Runtime or a general Core IR lowerer.
- Production source pipeline: `ogma-frontend::parse` and `ogma-compiler::compile` now feed one narrow source-derived Number/F64 branch into both profile adapters. The same Core IR is also compiled to OGMB and executed by the production `ogma-interpreter`; the native result and portable result both equal `11.0`. This is explicitly one shape-checked profile, not general native lowering.
- Pinned OGM-100 consumer audit: `cge-experiments/rust-brick-breaker/scripts/game.ts` at `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c` passes the TypeScript frontend and Core IR compiler; 16 Core IR function documents compile into and load as 16 OGMB artifacts. The consumer was not run through its EngineApi host lifecycle and no per-function native eligibility is claimed; all 16 functions remain on portable fallback in this decision.
- Production execution boundary: Engine -> Runtime -> Context::load_module -> Context::execute runs verified OGMB through the register interpreter and shared Runtime.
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
    cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --locked --release -- --iterations 50000 --warmups 3 --samples 101 --revision "$(git rev-parse HEAD)" --output /tmp/ogm30-report.json

The OGM-31 portable/native fixture proof is reproduced using the commands in ../dual-backend/README.md. The exact generated Cargo lock is included in the OGM-30/31 Actions artifacts for the measured revision. The source-derived profile and pinned Brick Breaker audit run as part of `ogma-backend-codegen-benchmark`; both are bounded evidence only and do not close the production Runtime, SIMD, target-matrix or matched-optimization gates.

## Reopening the decision

Re-evaluate the decision only when one benchmark run can feed byte-identical production-produced Core IR into both candidate adapters and compare them against the production interpreter/Runtime and host ABI; include a bounded real-consumer AOT-eligibility/fallback report; run matched throughput- and size-oriented configurations; inspect scalar-loop vectorization; and perform real object emission, relocation, linking and execution for every claimed target. ARM64 low-end support remains conditional until physical-device measurements exist.

Until those gates pass, keep the frontend, canonical Core IR, Runtime and portable interpreter independent of either native backend.
