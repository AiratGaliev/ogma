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
- Number/F64 constants, numeric strict equality and numeric relational comparisons;
- `js.to_boolean` for proven Number/F64 and Boolean/I1 values, including IEEE-754 `NaN` and signed-zero truthiness;
- `js.to_number` for proven Boolean/I1 inputs, lowered to exact 0.0/1.0 conversion, plus Number/F64 identity;
- mixed Number/F64-versus-Boolean/I1 `js.strict_equal` proven false by ECMAScript type semantics;
- Number/F64 `js.add`, `js.subtract` and `js.multiply` when both operands have proven numeric representations;
- `ToNumber(Number)` identity;
- explicit CFG branches, loop-carried Number/F64 block parameters and back-edges, and returns;
- constant folding and constant-Boolean branch simplification after a proof;
- preservation of original instruction and terminator source metadata.

Core IR v1 declares generic `js.add` results as `dynamic/boxed`; this implementation preserves that declaration and the original Core IR document. When both operands have independently proven Number/F64 representations, ECMAScript addition is guaranteed to produce a Number, so the backend-neutral SSA plan carries the result internally as F64 without rewriting the source IR. The canonical `js.to_number` consumer then lowers to an identity copy, preserving the declared Number/F64 ABI boundary. Dynamic/boxed operands do not acquire this proof and retain the portable OGMB/interpreter path, including string concatenation and `ToPrimitive`. This profile does not invent a Runtime helper ABI or emit an unguarded generic addition call. The backend-neutral native plan and fallback diagnostics retain original Core IR operation attributes, effect summaries, effect-token identities, CFG edge tokens and exception continuation. The report includes a native `js.constant` carrying the Core IR v1 `literal` and `value` attributes, verifying operation-attribute preservation on the native path. The verifier checks effect-token definition uniqueness and dominance, exact preservation of effect flags, edge arity and dominance, and only accepts operation-specific proofs for primitive `ToBoolean`, Boolean/I1 `ToNumber`, Number/F64 `ToNumber` identity and relational comparison. The machine-code emitters consume the value-only executable view only after that source-level effect contract has been verified.

Native entry points are specialized internal functions, not public JavaScript entry points. A dynamic caller must prove or guard every Number/F64 argument before invoking the specialized symbol. When that proof is unavailable, the canonical function stays on portable OGMB/interpreter.

## Fail-closed fallback boundary

This profile does not approximate generic ECMAScript behaviour. Dynamic addition/coercion, subtraction/multiplication whose inputs or result do not prove Number/F64, property and element access, calls and construction, host capabilities, closures/environments, local exception handlers, Promise operations, suspension and unsupported representations yield an explicit `PortableFallback` decision with the operation identity, contract-valid attributes and source provenance where available. Even when an unsupported function signature causes an early fallback, property/element operations receive operation-scoped shape-guard diagnostics. Property/element reads remain portable until a verified object-shape/prototype guard and generic Runtime miss path can preserve getters, proxies, mutation and re-entrancy semantics.

**M1 exception-handler boundary:** native lowering reports local exception-handler CFGs as `PortableFallback` and retains their source/effect/exception diagnostics. The current OGMB v1 compiler does not yet encode local catch/finally edges and returns `bytecode.exception_edge_unsupported` for those documents, so this diagnostic is not a claim that local-handler functions already execute through portable OGMB. `Propagate` exceptional continuations remain in the supported OGMB execution subset. The fallback execution regressions normalize only their test copies to `Propagate`; the original source documents remain unchanged for the lowering and diagnostic checks.

Conservative Core IR effects are removed only where the representation proof makes the dynamic path impossible. Representation proofs are used only for operations whose Core IR semantics are currently declared and whose observable effects are proven unreachable. The current native profile includes constants, same- and mixed-primitive strict equality, Number/F64 and Boolean/I1 truthiness, Boolean/I1 ToNumber, Number/F64 addition, subtraction and multiplication, numeric relational comparisons, CFG and returns. For relational comparisons and Number/F64 addition/subtraction/multiplication, the verifier retains the conservative Core IR effect chain; only after the operands are proven Number/F64 does native lowering elide the unreachable coercion/allocation/GC/throw/host/re-entrancy/shape effects, with an operation-specific verifier-tested proof record and unchanged source metadata. Each transformation records its proof and retains original source metadata.

## Verification and measurement

The evidence binary exercises:

- the canonical numeric branch fixture, the unmodified canonical loop-carried fixture (three Number/F64 inputs) whose generic boxed `js.add` is proven Number/F64 internally and flows through the explicit `js.to_number` identity, a synthetic Core IR v1 Number/F64 relational comparison, and a synthetic arithmetic chain that retains a boxed generic Add result and its ToNumber consumer with conservative effect-token inputs/outputs and propagated exception metadata;
- a source-generated Number/F64 branch through the production frontend/compiler;
- numeric `js.to_boolean` across +0, -0, NaN, finite positives/negatives and both infinities, plus Boolean/I1 identity, executed through both native candidates and checked against the production interpreter;
- `js.to_number` from a Boolean/I1 produced by `js.to_boolean`, including falsy/truthy Number edge cases, plus a mixed Number-versus-Boolean strict-equality fold to false, both checked through Cranelift, LLVM and the production interpreter;
- interpreter/native exact-result comparison for both candidate backends, including repeated loop back-edges and the effect-token phi at the loop header;
- dynamic/boxed Add cases with unproven operands, plus call, host, closure, environment, exception, Promise and async fixtures that must remain on the portable path;
- synthetic `js.get_property` and `js.get_element` operations with dynamic results and conservative effect/exception chains; both remain on portable OGMB until a proven object-shape guard and generic Runtime miss path exist. The named-property case preserves its contract-valid `key` attribute, while the computed-element case preserves its contract-valid empty attribute set;
- dynamic/boxed `js.add`, `js.subtract` and `js.multiply` cases that fail the Number/F64 proof, verifying that native numeric fast paths are not selected by opcode name alone and that all three operations retain their original effects and exceptional continuation;
- compile time, object/shared-library size, native/interpreter call time, helper-call boundaries and the absence of managed allocations in the proven scalar-only path;
- five timed samples per candidate, each using 20,000 round-robin calls over the verified case set, with median and p95 latency;
- a per-sample checksum that incorporates each result and iteration index, compared between native and interpreter to verify that both benchmark the same input schedule;
- a generic Runtime-helper baseline for `Heap::js_add`, `Heap::get_property` and `Heap::get_element`, with verified primitive/property/element cases, helper-call counts, median/p95 latency and managed-allocation/collection deltas.

Each interpreter timing sample records deltas from the production `ogma_runtime::Heap::stats()` counters after warm-up: managed cell allocations, reclaimed objects, completed collections and charged heap bytes. The report aggregates allocation counts across five samples. These are Runtime-managed heap counters; they do not include Rust allocator metadata, unrelated host allocations, process RSS or native executable memory. The scalar native entries issue no Runtime helper calls and no managed allocations.

A separate generic Runtime-helper baseline exercises direct calls to `Heap::js_add`, `Heap::get_property` and `Heap::get_element` over a round-robin set of numeric addition, string concatenation, own/missing property reads and own/missing Array element reads. It records median/p95 latency, exact-result checksums, logical helper-call counts and Runtime heap allocation/collection deltas. This is a direct Rust API baseline, not a generated native-to-Runtime ABI trampoline measurement. Object-to-primitive conversion remains unsupported by the current M1 object model. No native shape guard, inline cache or native property/element miss stub is claimed; those operations still route through the portable OGMB/interpreter path. Division/remainder and other dynamic coercion paths are not part of this initial native profile.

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
