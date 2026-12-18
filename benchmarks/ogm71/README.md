# OGM-71 — interpreter/AOT equivalence and target-scoped CI

This directory defines the focused M3 verification gate. It composes the existing OGM-31 shared-Core-IR execution proof with the OGM-63 source-generated Core IR lowering proof; it does not create another compiler, Runtime, AOT backend or source of target-support truth.

## Backend and target status

OGM-62 is the accepted backend decision record and its current outcome is **NO-GO**. No production backend is selected and the product's initial supported-target matrix remains empty. Cranelift and LLVM are therefore tested only as experimental candidate adapters. The CI host `x86_64-unknown-linux-gnu` is a proof target, not a product-support declaration. Every target triple absent from `manifest.json`'s `product_supported_targets` is unsupported or unverified.

The gate uses Ubuntu 24.04, Rust 1.100.0, Cranelift 0.137.2 and LLVM 18. The throughput profiles are recorded in the manifest and checked against the native build report. Native object output is target-specific; portable OGMB remains an independent interpreter artifact.

## Evidence included

- OGM-31: the same five canonical Core IR fixtures execute through portable stack/register interpreters and both native candidates. The proof compares values, thrown completions, host traces and side effects; it checks unsupported-operation fallback, bytecode tampering, ABI callbacks and runtime-helper counts. The paired JavaScript files are traceability references, not parser inputs.
- OGM-63: a real JavaScript source file is parsed by the production frontend and compiled by the production compiler. The resulting shared Core IR function is executed through the production interpreter and both native candidate lowerers. The source-derived profile is intentionally narrow (one Number/F64 branch); unsupported code remains on portable fallback.
- Backend negative coverage: verifier/codegen tests, native-object manifest/target/ABI validation, unsupported ABI and entry-point rejection, and a real linker rejection of an object with an unresolved runtime symbol.
- Reproduction inputs: the gate snapshots the canonical source/Core IR files and their SHA-256 hashes before execution so a failing CI run retains the exact bounded inputs. The aggregate verifier requires the OGM-30, OGM-31 and OGM-63 reports to come from the same checked-out revision and checks that the OGM-63 host triple equals the declared proof target. The current fixed fixtures are deterministic; this task does not add an automatic delta-debugging reducer, so newly discovered divergences must be minimized explicitly and committed as new fixtures.

## Reproduction on the proof host

Install the toolchain described in the repository workflow (Ubuntu 24.04, Rust 1.100.0, Python 3.12, LLVM 18, Clang and the system linker), then run:

```sh
export GITHUB_SHA="$(git rev-parse HEAD)"
export OGM31_SOURCE_SHA="$GITHUB_SHA"
export OGM63_SOURCE_SHA="$GITHUB_SHA"

python -m unittest discover -s benchmarks/ogm71 -p "test_*.py" -v
python -m unittest discover -s benchmarks/dual-backend -p "test_*.py" -v
cargo fmt --manifest-path benchmarks/backend-codegen/Cargo.toml --all -- --check
cargo clippy --manifest-path benchmarks/backend-codegen/Cargo.toml --all-targets --all-features --locked -- -D warnings
cargo test --manifest-path benchmarks/backend-codegen/Cargo.toml --all-features --locked
cargo build --manifest-path benchmarks/backend-codegen/Cargo.toml --bin ogma-production-runtime-probe --locked --release

python benchmarks/ogm71/verify.py --snapshot-only --reproduction-dir /tmp/ogm71-reproduction
python benchmarks/dual-backend/run.py --iterations 1000 \
  --output /tmp/ogm31-dual-backend-report.json \
  --artifact-dir /tmp/ogm31-artifacts
cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --locked --release \
  --bin ogma-ogm63-core-ir-lowering -- /tmp/ogm63-native-lowering-report.json
python benchmarks/ogm71/verify.py \
  --dual-backend-report /tmp/ogm31-dual-backend-report.json \
  --native-backend-report /tmp/ogm31-dual-backend-report-native-backends.json \
  --source-lowering-report /tmp/ogm63-native-lowering-report.json \
  --target-triple x86_64-unknown-linux-gnu \
  --artifact-dir /tmp/ogm31-artifacts \
  --reproduction-dir /tmp/ogm71-reproduction \
  --output /tmp/ogm71-equivalence-report.json
```

## Limits

This gate does not select Cranelift or LLVM for production, does not add either to the production Cargo dependency graph, and does not assert support for Windows, macOS, ARM64, WebAssembly or any other unverified target. It does not claim general JavaScript-to-AOT compilation, production native Runtime dispatch/stack maps, full ECMAScript conformance, full Test262 or browser/runtime acceptance. Full conformance and broad differential hardening remain promotion/M4 work; full Test262 is not run on topic PRs.
