# OGM-62 — current production backend reassessment (2026-12-26)

**Decision: NO-GO — neither Cranelift nor LLVM is selected as the production backend.** The target-scope ambiguity and bounded target-link feasibility gates are now resolved for the initial x64 scope. The representative whole-consumer and full cost-model gates are not. No production codegen crate or native backend dependency is added.

## Snapshot and provenance

- Repository: `AiratGaliev/ogma`
- Audited code/evidence revision: `380d6c2b468ac64731dba52c19e876dbb5d56944`
- PR: [#83](https://github.com/AiratGaliev/ogma/pull/83), branch `feat/ogm-52-m3-production-aot-hybrid`, base `dev`; Draft/Open at this snapshot.
- Exact-head Fast CI: [run #2073](https://github.com/AiratGaliev/ogma/actions/runs/51834198176), conclusion **success**.
- Exact-head Rustfmt snapshot: [run #8](https://github.com/AiratGaliev/ogma/actions/runs/51834198230), conclusion **success**.
- OGM-62 selection/SIMD/DWARF evidence artifact: [17869857324](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17869857324).
- Brick Breaker native-host slice artifact: [17869602795](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17869602795).
- OGM-64 target artifacts: [Linux x64 17867774917](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17867774917), [Windows x64 17868519524](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17868519524), [macOS Intel x64 17869850151](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17869850151).
- Additional exact-head evidence: [OGM-31 17868441742](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17868441742), [OGM-65/66/67/68 17868366561](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17868366561), [OGM-69 17868452222](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17868452222), [OGM-71 17867579600](https://github.com/AiratGaliev/ogma/actions/runs/51834198176/artifacts/17867579600).

The exact-head #2073 run passed **all required jobs**: OGM-62 same-Core-IR SIMD/DWARF5, OGM-31 shared Core IR portable/native execution, OGM-64 Windows/Linux/Intel macOS object/link/execute, OGM-65/66/67/68 hybrid/Runtime evidence, OGM-69 debug evidence, and general Fast CI. The production backend decision remains **NO-GO**; these are bounded feasibility proofs, not production backend selection.

## 2026-12-26 exact-head follow-up — guarded source-loop A/B and return inference

The final follow-up closes the previously documented gap between the application Cranelift admission path and the backend-neutral Cranelift/LLVM comparison. It remains an evidence/benchmark path and does not widen the production OGM-63 lowerer or add a production backend.

- `NativeEntryGuard::EveryArgumentIsNumber` is a typed field in both the shared and Cranelift-candidate native plans. Verification no longer trusts the descriptive `entry_contract` string and rejects guarded plans with any non-F64 native parameter.
- Dynamic/Boxed mutable `Let` bindings are specialized only when they have a dominating F64 initializer, a real read, and F64-proven values at every load/store. The ordinary unguarded `lower_function()` remains fail-closed.
- A Dynamic/Boxed public return signature does not determine its physical ABI. Both lowerers infer F64 or GcRef only when every actual Core IR return value has that same proven representation; bare, unknown or mixed returns remain portable. This preserves Runtime-backed object creation while allowing the guarded numeric source loop to return F64.
- The source-generated `sumFiveMapped` plan is identical across the backend-neutral and Cranelift-candidate lowerers for executable fields and source-mapped optimization sites. The store-only Dynamic/Boxed regression fixture remains portable in both.
- Runtime dispatch verifies the descriptor argument count, the declared work bound against `interrupt_poll_interval`, and `Value::as_number` for every argument. A guard miss returns no native completion and the VM continues with the original verified OGMB body; the existing `native_f64_argument_guard_falls_back_to_the_original_ogmb_body` test covers this path.
- The source-derived Cranelift application candidate linked and executed four interpreter-equivalent cases through the polling ABI. It emitted a 1,256-byte object, recorded 14 work units per poll against a 64-unit limit, and observed 14 poll callbacks plus the terminal poll per case.
- The paired source-loop Cranelift/LLVM timings call already-specialized **unpolled** native entries with F64 arguments. They exclude Runtime registry lookup, argument-count/work-budget/Number guards, per-CFG Runtime poll callbacks and portable fallback dispatch. The separate Cranelift proof exercises polling; equivalent LLVM application/Runtime integration and full dispatch costs are not established by these timings.

Windows x64 verification on the same final code passed both Cargo manifests' formatting and Clippy checks, the complete standalone `ogma-cranelift-candidate` test suite (14/14), and the complete `backend-codegen` suite (101 library + 20 main + 57 OGM-62 evidence + 62 OGM-63 lowering; doc-tests passed). Exact-head Linux OGM-62 and Fast CI #2073 then passed on `380d6c2`. The decision remains NO-GO; no production codegen crate or native backend dependency is added.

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

The OGM-62 exact-head job used one verified scalar Core IR fixture with twelve Number/F64 inputs. It compared Cranelift scalar lowering, a backend-private explicit F64X2 lowering, and LLVM O2. All 15 candidate/case observations matched the production interpreter bit-for-bit (five argument tuples per candidate). The kernel has four complete two-lane vector elements and one scalar tail; vector-specific operations remain backend-private and do not enter canonical Core IR.

| Candidate | p50 ns/call | p95 | p99 | Compile ns | Link ns | Object bytes | Packed FP emitted |
|---|---:|---:|---:|---:|---:|---:|---|
| Cranelift scalar | 3.0648 | 3.1529 | 3.8365 | 283,507 | 7,649,013 | 728 | No |
| Cranelift explicit F64X2 | 3.0645 | 3.8267 | 5.4797 | 147,604 | 7,650,252 | 768 | Yes, 128-bit `mulpd/subpd` |
| LLVM O2 | 2.7862 | 2.9495 | 3.3937 | 8,204,253 | 6,986,134 | 640 | No |

There were 101 interleaved samples per candidate, 10,000 iterations per sample and five warmups on an Intel Xeon Platinum 8573C runner, with a generic x86-64/SSE2 code-generation baseline and host AVX/AVX2 disabled. Explicit Cranelift F64X2 is effectively tied with Cranelift scalar at p50 (about 0.01% difference), not a meaningful speedup. LLVM O2 is about 10% faster at p50 but emitted no packed FP instructions for this independent-value kernel. It therefore does not establish general loop vectorization or memory/TypedArray SIMD.

A separate synthetic typed loop-carried Core IR CFG passed eight bitwise interpreter-parity cases. Its measured p50 was 4.4566 ns/call for Cranelift and 5.8464 ns/call for LLVM O2; neither emitted packed FP. This synthetic recurrence is distinct from the frontend-produced TypeScript source loop below.

## 3. Production-source loop profile

The production frontend/compiler parsed `benchmarks/backend-codegen/sources/ogm62-independent-loop.ts` into a two-document program containing `sumFiveMapped`, with a real CFG backedge, four basic blocks and 24 Core IR operations. Four source-loop executions matched the equivalent unrolled scalar Core IR interpreter bit-for-bit. The final report proves that the shared backend-neutral and Cranelift-candidate lowerers produce the same verified executable plan for this guarded function.

The paired A/B source loop executed both native candidates on the Linux x86-64 runner:

| Candidate | p50 ns/call | p95 | p99 | Compile ns | Link ns | Object bytes | Shared library bytes | Packed FP |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| Cranelift scalar loop | 8.0930 | 9.4190 | 10.5138 | 262,014 | 8,314,986 | 784 | 14,912 | No |
| LLVM O2 source loop | 2.2349 | 2.3018 | 3.1020 | 707,097,699 | 7,026,794 | 840 | 14,992 | Yes, 128-bit `mulpd/subpd` |

There were 101 interleaved samples per candidate, 10,000 iterations per sample and five warmups. Both emitted functions passed all four source-loop interpreter-equivalence cases. LLVM's optimized IR unrolls this fixed five-iteration loop, packs independent per-iteration multiply/subtract operations into two lanes, then extracts and applies the accumulator subtractions in the original sequence. This bounded result does not authorize arbitrary reduction reassociation or general loop vectorization. On this fixture LLVM's p50 is about 3.62x lower, but its compile time is about 707 ms versus 0.262 ms for Cranelift (roughly 2,699x higher); neither number is a whole-application cost.

The separate Cranelift application-candidate profile emits a 1,256-byte polling-ABI object and links/executes four cases against the interpreter. It observes 14 work units per poll, within the declared 64-unit limit, with 14 callback polls and one terminal poll per case. The source-loop A/B table above deliberately invokes the already-specialized **unpolled** native entries directly: it excludes registry lookup, argument-count/work-budget/Number guards, per-CFG poll callbacks and portable fallback dispatch. The Runtime guard contract still checks every argument with `Value::as_number`; on a guard miss, the VM executes the original OGMB body. LLVM's corresponding production application/Runtime polling integration remains unproven.

The register-only independent-value microkernel and this loop-shaped source profile answer different questions: explicit Cranelift F64X2 is effectively tied with scalar on the former, while LLVM emits packed operations in this fixed, frontend-produced loop. Neither is evidence of a production-relevant memory/TypedArray SIMD fast path.

## 4. Pinned Brick Breaker consumer

The pinned `cge-experiments` Brick Breaker source remains byte-identical to commit `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c`, source blob `404916d5416077528920d9dbbf5a4769f5c8a502`. The full module still contains 16 FunctionDocuments: the current general OGM-63 eligibility inventory admits **0/16** for AOT and keeps **16/16** on portable fallback.

A separate source-derived pure numeric leaf, `brickBreakerPaddleRawVelocity`, is executed by the packaged Rust-host test on the exact #2073 head. The test `hybrid_candidate_bundle_runs_native_f64_and_portable_ogmb_in_one_runtime` passed and the artifact records `host_calls=9`, `native_functions=2`, `native_dispatches=10`, `portable_wrapper=true`, and `boundary_guards=true`. This is a real narrow hybrid bundle/host-slice execution proof, not the complete Brick Breaker application lifecycle. The original 16-function source inventory still admits **0/16** to the general AOT candidate and keeps **16/16** on portable fallback.

The eligibility inventory and the leaf host-slice result are complementary, not contradictory: one reports the current generic lowerer's coverage of the original game module; the other isolates a pure numeric source-derived leaf while retaining the rest of the game/host boundary as portable.

## 5. Debug feasibility and cost-model limits

The OGM-62 artifact contains linked DWARF5 companion objects for Cranelift scalar, Cranelift F64X2 and LLVM O2. Each has a function DIE, a single entry source-line row and seven relocations; `llvm-dwarfdump-18` recognizes the linked debug information. This is a bounded feasibility probe, not variable locations, inline call sites, CFI/unwind, frame reconstruction or end-to-end debugger stepping. Production debugger ownership remains with OGM-69/70.

The current comparison does not provide a paired whole-consumer cost model. The SIMD figures are a register-only microkernel. The loop-carried fixture is synthetic. The game leaf is not a complete application run. Whole-consumer compile/link cost, cold-start, runtime latency, RSS/heap, allocation/GC, helper/boxing/boundary costs and shipped-package footprint remain unmeasured on the approved targets. The old M0 101-sample adapter corpus remains useful screening evidence, but it cannot substitute for this consumer cost view.

## 6. Decision and remaining hard gates

**NO-GO remains the only supportable backend decision.** Cranelift remains a provisional candidate for the next round, not a selected production backend. LLVM remains the comparison/reference candidate. No production codegen crate or backend dependency is introduced; portable OGMB/interpreter remains an independent required path.

The following work remains before a production GO can be considered:

1. The bounded guarded `sumFiveMapped` source loop now has one verified backend-neutral plan and an exact-head Cranelift/LLVM link/execute A/B result. Extend this beyond the fixed five-iteration Numeric profile and measure the Runtime guard/poll/dispatch cost in the actual EngineApi consumer; do not treat the direct unpolled A/B numbers as production call-path performance.
2. Execute a representative consumer's complete EngineApi/Runtime/host lifecycle and collect whole-consumer compile/link, cold-start, p50/p95/p99, RSS/heap/GC/helper/boxing and shipped-package costs. The extracted Brick Breaker paddle host slice is not the full game lifecycle.
3. Extend SIMD evidence to a production-relevant independent-lane loop and memory/TypedArray path only where the compatibility profile supports it; include type/bounds/alias guards, scalar tails, fallback, generated code and broad exact interpreter parity. The independent-value Cranelift F64X2 kernel is not faster than scalar; LLVM's packed source-loop result is bounded to this fixed profile.
4. Preserve the approved x64 target scope and its exact target proofs; keep ARM64 portable-only until physical low-/mid-range device validation justifies a scope change.
5. Complete any remaining production-quality debug/unwind and dependency license/MSRV/toolchain maintenance evidence required by the owning M3 tasks.

The NO-GO is not an arbitrary postponement: it follows from missing whole-consumer cost and representative AOT coverage, plus the source-loop admission/comparison mismatch. Re-evaluate only when the remaining evidence is available in one reviewable exact-head run.
