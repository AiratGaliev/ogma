# OGM-62 — current production backend reassessment (2026-12-25)

**Decision: NO-GO — neither Cranelift nor LLVM is selected as the production backend.** The target-scope ambiguity and bounded target-link feasibility gates are now resolved for the initial x64 scope. The representative whole-consumer and full cost-model gates are not. No production codegen crate or native backend dependency is added.

## Snapshot and provenance

- Repository: `AiratGaliev/ogma`
- Audited code/evidence revision: `c6731af562d4abaac20dba1804733612b0bebf96`
- PR: [#83](https://github.com/AiratGaliev/ogma/pull/83), branch `feat/ogm-52-m3-production-aot-hybrid`, base `dev`; Draft/Open at this snapshot.
- Exact-head Fast CI: [run #2059](<https://github.com/AiratGaliev/ogma/actions/runs/51774666349>), conclusion **success**.
- OGM-62 selection/SIMD/DWARF evidence artifact: [17846516419](https://github.com/AiratGaliev/ogma/actions/runs/51774666349/artifacts/17846516419).
- Brick Breaker native-host slice artifact: [17845462827](https://github.com/AiratGaliev/ogma/actions/runs/51774666349/artifacts/17845462827).
- OGM-64 target artifacts: [Linux x64 17844832796](https://github.com/AiratGaliev/ogma/actions/runs/51774666349/artifacts/17844832796), [Windows x64 17844878348](https://github.com/AiratGaliev/ogma/actions/runs/51774666349/artifacts/17844878348), [macOS Intel x64 17844869291](https://github.com/AiratGaliev/ogma/actions/runs/51774666349/artifacts/17844869291).

The exact-head run passed the OGM-62 same-Core-IR SIMD/DWARF5 job, all three OGM-64 object/link/execute target jobs, the OGM-65/66/67/68 hybrid/Runtime evidence, OGM-69 debug evidence, and general Fast CI. The artifacts are bounded feasibility proofs and do not constitute a production backend selection.

## 2026-12-25 follow-up — guarded source-loop A/B implementation

The follow-up implementation closes the previously documented mismatch between the application Cranelift admission path and the backend-neutral comparative lowerer, without turning the benchmark path into a production backend or widening the production OGM-63 lowerer.

- NativeEntryGuard::EveryArgumentIsNumber is now a typed part of both the shared and Cranelift-candidate native plans. The verifier no longer infers the guard from the human-readable entry_contract string and rejects any guarded plan with a non-F64 native parameter.
- Guarded specialization is limited to Dynamic/Boxed entry parameters whose Runtime call boundary validates every argument as Number. Mutable Dynamic/Boxed Let bindings are admitted only from a dominating F64 initializer, with a real read and F64-proven values at every load/store. The ordinary unguarded lower_function() remains fail-closed.
- The source-generated sumFiveMapped plan must be identical across the backend-neutral and Cranelift-candidate lowerers for executable fields and source-mapped optimization sites. Optimizer proof wording is compared separately. The store-only Dynamic/Boxed regression fixture remains portable in both lowerers.
- Runtime dispatch checks descriptor argument count, the declared work bound against interrupt_poll_interval, and Value::as_number for every argument. A guard miss returns no native completion, after which the VM executes the original verified OGMB function. This is covered by the existing native_f64_argument_guard_falls_back_to_the_original_ogmb_body regression test.
- The source-loop Cranelift/LLVM A/B timings call an already-specialized, unpolled native entry with F64 arguments. They do not include registry lookup, argument-count/work-budget/Number guards, per-CFG Runtime poll callback overhead or portable fallback dispatch. A separate Cranelift application-candidate proof exercises the polling ABI; LLVM application integration and complete dispatch/poll costs remain outside this bounded comparison and in the whole-consumer gate.

Windows local verification passed after these changes: cargo fmt --check, Clippy with -D warnings, and the complete benchmarks/backend-codegen test suite (101 library, 20 main binary, 57 OGM-62 evidence, 62 OGM-63 lowering; doc-tests passed). Exact-head Linux native A/B measurements and CI evidence for this follow-up are intentionally pending until the updated PR head completes its task-scoped workflow. The production backend decision remains NO-GO; no production codegen crate or native backend dependency is added.

## 1. Initial product target scope and target validation

The product scope was explicitly approved on **2026-12-24**:

| Target triple | Initial native scope | Exact-head bounded validation |
|---|---|---|
| `x86_64-pc-windows-msvc` | Windows x86-64 / MSVC | Both Cranelift and LLVM emitted objects, linked a Rust host and executed successfully |
| `x86_64-unknown-linux-gnu` | Linux x86-64 / GNU | Both Cranelift and LLVM emitted objects, linked a Rust host and executed successfully |
| `x86_64-apple-darwin` | macOS x86-64 / Intel | Both Cranelift and LLVM emitted objects, linked a Rust host and executed successfully |
| `aarch64-*` | Not in initial native scope; portable interpreter only | Native AOT deferred; no physical ARM64 validation |

Each OGM-64 report is pinned to the same source revision and reports Runtime ABI **1.6.0**, `extern "C" fn(f64, f64) -> f64`, deterministic re-emission, an actual `ogma-embedding Engine -> Runtime -> Context` Rust host, and results `7,5`. All use an x86-64 generic/SSE2 baseline with host AVX disabled. Windows LLVM's `_fltused` import is represented in the object/manifest and resolved by the actual host link.

**Interpretation:** the initial x64 product scope is now approved and both candidates have bounded host-native object/link/run feasibility on every target in that scope. This is not a production support claim. The production-supported target matrix remains empty until one backend is selected and the complete production integration is accepted. ARM64 is explicitly deferred rather than silently treated as a missing initial target.

## 2. Same-Core-IR SIMD and loop evidence

The OGM-62 exact-head job used one verified scalar Core IR fixture with twelve Number/F64 inputs. It compared Cranelift scalar lowering, a backend-private explicit F64X2 lowering, and LLVM O2 auto-vectorization. All 15 candidate/case observations matched the production interpreter bit-for-bit (five argument tuples per candidate). The kernel has four complete two-lane vector elements and one scalar tail; vector-specific operations remain backend-private and do not enter canonical Core IR.

| Candidate | p50 ns/call | p95 | p99 | Compile ns | Link ns | Object bytes | Packed FP emitted |
|---|---:|---:|---:|---:|---:|---:|---|
| Cranelift scalar | 3.9634 | 5.2748 | 6.1044 | 263,611 | 10,946,530 | 728 | No |
| Cranelift explicit F64X2 | 4.6196 | 4.7147 | 6.2777 | 183,732 | 10,260,905 | 768 | Yes, 128-bit `mulpd/subpd` |
| LLVM O2 auto-vectorizer | 3.8401 | 3.8532 | 6.0773 | 21,089,775 | 10,178,310 | 640 | No |

There were 101 interleaved samples per candidate, 10,000 iterations per sample and five warmups. For this register-only microkernel, explicit F64X2 was slower at p50 than Cranelift scalar; LLVM O2 was approximately 3.2% faster at p50 than Cranelift scalar but did not emit packed FP instructions. The result demonstrates the explicit Cranelift vector path and LLVM's current non-vectorized output for this shape; it does not demonstrate profitable automatic loop vectorization.

A separate synthetic typed loop-carried Core IR CFG passed eight bitwise interpreter-parity cases. Neither backend emitted packed FP instructions for that recurrence. The frontend-produced TypeScript loop below is a separate source-profile result; it was not used to infer a vectorization win.

## 3. Production-source loop profile

The real frontend/compiler parsed and compiled `benchmarks/backend-codegen/sources/ogm62-independent-loop.ts` into a two-document program containing `sumFiveMapped`, with a real CFG backedge. Four interpreter executions matched the equivalent unrolled scalar Core IR interpreter bit-for-bit.

Two different gates must not be conflated:

- The application Cranelift candidate gate classifies the numeric leaf as `native_aot_candidate`, emits a 1,176-byte object and records a 14-work-unit maximum poll cost against a 64-unit budget.
- The generic backend-neutral comparative lowerer still classifies `sumFiveMapped` as `portable_ogmb_interpreter` because its canonical Dynamic/Boxed entry, lexical environment and dynamic operations have not been admitted into the same guarded Cranelift/LLVM plan. The report records `native_comparison=not_run` and `linked_and_executed_here=false`.

Therefore this is a source-derived application-candidate admission/object-emission result, **not** an A/B runtime result for the source loop. Closing that gap requires a verified guarded native-entry contract and equivalent backend-neutral plan in the OGM-63 ownership boundary; this selection task does not silently widen the production lowerer.

## 4. Pinned Brick Breaker consumer

The pinned `cge-experiments` Brick Breaker source remains byte-identical to commit `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c`, source blob `404916d5416077528920d9dbbf5a4769f5c8a502`. The full module still contains 16 FunctionDocuments: the current general OGM-63 eligibility inventory admits **0/16** for AOT and keeps **16/16** on portable fallback.

A separate source-derived pure numeric leaf, `brickBreakerPaddleRawVelocity`, is now executed by the packaged Rust-host test. The exact-head artifact records `host_calls=9`, `native_functions=2`, `native_dispatches=10`, `portable_wrapper=true`, and `boundary_guards=true`. This closes a narrow source-leaf-plus-portable-host-wrapper execution proof. It does **not** mean the original 16 game functions were admitted, nor that the full Brick Breaker gameplay lifecycle ran natively.

The eligibility inventory and the leaf host-slice result are complementary, not contradictory: one reports the current generic lowerer's coverage of the original game module; the other isolates a pure numeric source-derived leaf while retaining the rest of the game/host boundary as portable.

## 5. Debug feasibility and cost-model limits

The OGM-62 artifact contains linked DWARF5 companion objects for Cranelift scalar, Cranelift F64X2 and LLVM O2. Each has a function DIE, a single entry source-line row and seven relocations; `llvm-dwarfdump-18` recognizes the linked debug information. This is a bounded feasibility probe, not variable locations, inline call sites, CFI/unwind, frame reconstruction or end-to-end debugger stepping. Production debugger ownership remains with OGM-69/70.

The current comparison does not provide a paired whole-consumer cost model. The SIMD figures are a register-only microkernel. The loop-carried fixture is synthetic. The game leaf is not a complete application run. Whole-consumer compile/link cost, cold-start, runtime latency, RSS/heap, allocation/GC, helper/boxing/boundary costs and shipped-package footprint remain unmeasured on the approved targets. The old M0 101-sample adapter corpus remains useful screening evidence, but it cannot substitute for this consumer cost view.

## 6. Decision and remaining hard gates

**NO-GO remains the only supportable backend decision.** Cranelift remains a provisional candidate for the next round, not a selected production backend. LLVM remains the comparison/reference candidate. No production codegen crate or backend dependency is introduced; portable OGMB/interpreter remains an independent required path.

The following work remains before a production GO can be considered:

1. Bring guarded source-derived numeric loops through one backend-neutral plan consumed by both candidates, or retain portable fallback with an explicit documented coverage boundary; do not report candidate admission as a dual-backend runtime win.
2. Execute a genuinely native-eligible function through the representative consumer's complete EngineApi/Runtime/host lifecycle and collect whole-consumer performance, memory, GC/helper/boxing and package-cost measurements.
3. Extend SIMD evidence to a production-relevant independent-lane loop and memory/TypedArray path only where the compatibility profile supports it; include type/bounds/alias guards, scalar tails, fallback, generated code and exact interpreter parity. Current explicit F64X2 is not a speedup for this register-only kernel.
4. Preserve the approved x64 target scope and its exact target proofs; keep ARM64 portable-only until physical low-/mid-range device validation justifies a scope change.
5. Complete any remaining production-quality debug/unwind and dependency license/MSRV/toolchain maintenance evidence required by the owning M3 tasks.

The NO-GO is not an arbitrary postponement: it follows from missing whole-consumer cost and representative AOT coverage, plus the source-loop admission/comparison mismatch. Re-evaluate only when the remaining evidence is available in one reviewable exact-head run.
