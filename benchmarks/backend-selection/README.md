# OGM-62 — production native backend selection gate

This directory records the production decision gate for M3. It is deliberately separate from the M0 prototype decision in ../backend-codegen/decision-record.md.

## Outcome

**NO-GO for selecting a production backend at the current evidence revision.** No production AOT backend dependency or codegen crate is introduced. Cranelift remains the leading M0 candidate for a later re-evaluation; LLVM remains the comparative reference. Neither is declared the production backend.

This is not a claim that the candidates are equivalent or unusable. It means the mandatory correctness, Runtime/ABI and target gates have not yet been demonstrated by the existing evidence.

## Evidence sources

- OGM-30: five canonical Core IR fixture-profile adapters, fixed helper shims and a Linux x86-64 run. Raw samples are in ../backend-codegen/results/ogm30-report.json.gz; the M0 interpretation and caveats are in ../backend-codegen/decision-record.md.
- OGM-31/32: portable/native fixture execution and a versioned mock AOT host-call table. The implementation is documented in ../../benchmarks/dual-backend/README.md. It is not the production Ogma Runtime or a general Core IR lowerer.
- Production source pipeline: ogma-frontend parses source; ogma-compiler::compile emits verified FunctionDocument Core IR; ogma-compiler::bytecode::compile_functions emits portable artifacts.
- Production execution boundary: Engine -> Runtime -> Context::load_module -> Context::execute runs verified OGMB through the register interpreter and shared Runtime.
- OGM-100: cge-experiments Brick Breaker is pinned at commit 91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c. Its OGM-100 acceptance explicitly scoped the consumer to interpreter-only execution and excluded Native AOT.

The gate-by-gate audit, including the distinction between existing evidence and missing evidence, is in decision-record.md and gate-matrix.json.

## Reproduction of existing prototype evidence

From the repository root, on the pinned Rust toolchain and an Ubuntu 24.04 x86-64 runner with LLVM 18 and Clang 18 installed:

    cargo fmt --manifest-path benchmarks/backend-codegen/Cargo.toml --all -- --check
    cargo clippy --manifest-path benchmarks/backend-codegen/Cargo.toml --all-targets --all-features --locked -- -D warnings
    cargo test --manifest-path benchmarks/backend-codegen/Cargo.toml --all-features --locked
    cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --locked --release -- --iterations 50000 --warmups 3 --samples 101 --revision "$(git rev-parse HEAD)" --output /tmp/ogm30-report.json

The OGM-31 portable/native fixture proof is reproduced using the commands in ../dual-backend/README.md. These commands reproduce the bounded M0 prototypes only; they do not close the OGM-62 production decision gates.

## Reopening the decision

Re-evaluate the decision only when one benchmark run can feed byte-identical production-produced Core IR into both candidate adapters and compare them against the production interpreter/Runtime and host ABI; include a bounded real-consumer AOT-eligibility/fallback report; run matched throughput- and size-oriented configurations; inspect scalar-loop vectorization; and perform real object emission, relocation, linking and execution for every claimed target. ARM64 low-end support remains conditional until physical-device measurements exist.

Until those gates pass, keep the frontend, canonical Core IR, Runtime and portable interpreter independent of either native backend.
