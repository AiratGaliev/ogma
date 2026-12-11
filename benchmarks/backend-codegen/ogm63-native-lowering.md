# OGM-63 — semantics-preserving Core IR native lowering

This implementation is an isolated engineering/evidence path in the existing `benchmarks/backend-codegen` crate. It does not select a production AOT backend, add Cranelift or LLVM to the production workspace, or change the canonical Core IR, OGMB, Runtime or Rust embedding contracts. OGM-62 remains authoritative for a later production-backend selection.

## Lowering pipeline

1. Load canonical `ogma.core-ir/1.0.0` `FunctionDocument` values or generate them through the production frontend and compiler.
2. Run the production Core IR verifier before native analysis.
3. Derive backend-neutral scalar SSA facts only for representations proven by the Core IR or by a semantics-preserving producer operation. The original Core IR document is never mutated.
4. Build one backend-neutral native SSA plan containing typed values, CFG edges, block arguments, instruction identities, source provenance, optimization proofs and effect-elision records.
5. Run the native-plan verifier, then give the same plan to the Cranelift and LLVM object-emission adapters.
6. Link each candidate object into a test shared library, execute the function and compare exact IEEE-754 result bits against the production portable compiler/interpreter.
7. Keep unsupported functions on the verified portable OGMB/interpreter path with a structured reason.

## Initial native profile

The first executable profile is intentionally narrow:

- Number/F64 function parameters and return values;
- Number/F64 constants, subtraction and multiplication, numeric strict equality and numeric relational comparisons;
- `ToNumber(Number)` identity;
- explicit CFG branches, block parameters, loop-carried SSA values and returns;
- constant folding and constant-Boolean branch simplification after a proof;
- preservation of original instruction and terminator source metadata.

Generic `js.add` deliberately remains outside this profile: Core IR v1 declares its result as `dynamic/boxed`. The backend must not silently reinterpret that result as Number/F64. Adding a numeric fast path for generic addition requires an explicit runtime type guard and a semantics-preserving generic fallback. This implementation keeps the whole function on portable OGMB/interpreter when that proof/guard boundary is unavailable.

Native entry points are specialized internal functions, not public JavaScript entry points. A dynamic caller must prove or guard every Number/F64 argument before invoking the specialized symbol. When that proof is unavailable, the canonical function stays on portable OGMB/interpreter.

## Fail-closed fallback boundary

This profile does not approximate generic ECMAScript behaviour. Dynamic addition/coercion, property and element access, calls and construction, host capabilities, closures/environments, local exception handlers, Promise operations, suspension and unsupported representations yield an explicit `PortableFallback` decision with the operation identity and source provenance where available.

Conservative Core IR effects are removed only where the representation proof makes the dynamic path impossible. For example, Number/F64 operands prove that subtraction and multiplication do not invoke user-defined `ToPrimitive`, allocate a string, re-enter the host or throw. Each transformation records its proof and retains the original source metadata. Other effectful operations are not silently converted into native instructions.

## Verification and measurement

The evidence binary exercises:

- the canonical numeric branch and loop-carried Number subtraction fixtures;
- a source-generated Number/F64 branch through the production frontend/compiler;
- interpreter/native exact-result comparison for both candidate backends;
- positive dynamic-add, call, host, closure, environment, exception, Promise and async fixtures that must remain on the portable path;
- compile time, object/shared-library size, native/interpreter call time and the absence of helper calls for the proven scalar-only path.

Allocation counts are not yet instrumented by this proof harness. The current native subset has no managed allocations after proof; that does not establish interpreter allocation cost or general AOT allocation behaviour.

This task's first lowering slice does not implement production Runtime helper dispatch, native GC root maps/stack maps, safepoint and frame lifecycle, mixed native/interpreter transitions, target linker orchestration or application packaging. Those remain separate M3 ownership boundaries. Neither candidate is selected for production by this evidence.

## Reproduction

From the repository root, using the pinned Rust toolchain and the existing standalone benchmark lockfile:

```sh
cargo fmt --manifest-path benchmarks/backend-codegen/Cargo.toml --all -- --check
cargo clippy --manifest-path benchmarks/backend-codegen/Cargo.toml --all-targets --all-features --locked -- -D warnings
cargo test --manifest-path benchmarks/backend-codegen/Cargo.toml --all-features --locked
cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --locked --release --bin ogma-ogm63-core-ir-lowering -- artifacts/ogm63-native-lowering-report.json
```

The OGM-63 topic PR adds a focused evidence step to the existing OGM-31 native proof job and uploads a machine-readable report. It does not run full Test262, full differential, browser or application E2E acceptance on a feature PR.
