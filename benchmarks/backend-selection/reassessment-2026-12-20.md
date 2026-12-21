# OGM-62 — current production backend reassessment

**Decision date:** 2026-12-20
**Decision:** **NO-GO — no production native backend selected.**
**Preferred candidate for the next comparative round:** Cranelift (provisional front-runner only; not an approved production backend).
**Approved production native target matrix:** empty.
**Repository baseline reviewed:** 40f161f797f1b371058029b6b03f36b5d4f63f0c (dev).

## Executive decision

The 2026-12-14 NO-GO was re-evaluated against the work merged from 15 through 19 December. The evidence base is materially stronger: native/interpreter transitions (OGM-66), execution-budget polling (OGM-67), hybrid artifact manifests (OGM-68), native debug metadata (OGM-69), Debugger/DAP integration (OGM-70), interpreter/AOT evidence aggregation (OGM-71), and Provider resolution (OGM-107) are now integrated into dev.

That progress does **not** justify selecting a production backend or declaring a production target. The newly completed work remains bounded to fixtures and a single experimental Linux x86-64 proof host. Most importantly:

- The OGM-71 proof still explicitly leaves the production target matrix empty. x86_64-unknown-linux-gnu is an experimental CI proof target, not a product support commitment.
- OGM-71 checks five canonical Core IR fixtures and a bounded production-frontend source branch; it is not broad representative application coverage.
- The task-scoped Brick Breaker pass has **0 of 16 functions accepted by the current OGM-63 lowerer**; all 16 remain on portable OGMB fallback. This is the current lowerer's coverage limit, not proof that those functions are inherently unsuitable for future AOT. The full native EngineApi/Runtime lifecycle has not been executed.
- OGM-66 and OGM-67 prove bounded generated transition/poll fixtures. General Core IR js.call / host.call lowering remains fail-closed to portable OGMB; the budget proof is a canonical Number/F64 loop, not arbitrary generated programs.
- The SIMD evidence does not meet OGM-62's JavaScript/Core-IR acceptance criterion. The C memory kernel is not JS/TypedArray semantics; the Core IR probes are register-only/unrolled or loop-carried recurrence, not an independent-lane TypedArray loop with proven alias/type guards. Cranelift auto-vectorization is not measured.
- Whole-consumer native runtime, heap/GC, helper/boxing, cold-start and packaged-size costs remain absent.

Therefore the valid current decision remains NO-GO. No production codegen crate or production Cranelift/LLVM dependency is introduced. Portable OGMB plus the interpreter remains the production execution path.

## What changed since the previous decision

All six PRs below are merged to dev; their exact-head Fast CI runs completed successfully.

| Area | Integrated result | Exact PR / CI | Remaining boundary |
|---|---|---|---|
| Native ↔ interpreter transition | Runtime embedding ABI 1.2; bounded native entry calls the public interpreter-call adapter; Return/Throw/Interrupted, callback re-entry, roots and teardown are exercised. | [PR #73](https://github.com/AiratGaliev/ogma/pull/73), [CI #1919](https://github.com/AiratGaliev/ogma/actions/runs/49628322655) | Not general Core IR js.call / host.call lowering; generic source calls still fall back. |
| Native execution budgets | ABI 1.3 polls shared fuel, cancellation and deadlines; bounded overshoot and frame cleanup checked. | [PR #74](https://github.com/AiratGaliev/ogma/pull/74), [CI #1933](https://github.com/AiratGaliev/ogma/actions/runs/49778830612) | Canonical Number/F64 loop fixture only; arbitrary host callbacks cannot be forcibly preempted. |
| Hybrid artifacts | Per-function native selection plus verified OGMB fallback, ABI/provenance checks and linked proof. | [PR #75](https://github.com/AiratGaliev/ogma/pull/75), [CI #1948](https://github.com/AiratGaliev/ogma/actions/runs/49992241497) | Candidate objects remain host-proof-only, limited to x86_64-unknown-linux-gnu; no production AOT dispatcher or application build/launch. |
| Native debug artifacts | Cranelift and LLVM source/function DWARF 5 artifacts, split symbols and address-to-source proof. | [PR #76](https://github.com/AiratGaliev/ogma/pull/76), [CI #1958](https://github.com/AiratGaliev/ogma/actions/runs/50103064144) | Bounded Linux x86-64; local-variable, inline/tail-call and unwind coverage remain limited. |
| Native Debugger/DAP | ABI 1.4 opt-in native polls, native frame metadata, root-mapped locals, mixed stack and DAP wire integration; VS Code 1.147 smoke. | [PR #77](https://github.com/AiratGaliev/ogma/pull/77), [CI #1963](https://github.com/AiratGaliev/ogma/actions/runs/50319562591) | IDE smoke uses a host-backed native-frame fixture, not a production compiler-generated AOT artifact; target proof remains Linux x86-64. |
| Interpreter/AOT evidence gate | Exact provenance, five fixture identities/hashes, portable/native/interpreter observation parity, target metadata and unresolved-symbol link negative test. | [PR #78](https://github.com/AiratGaliev/ogma/pull/78), [CI #1967](https://github.com/AiratGaliev/ogma/actions/runs/50372663907) | Explicitly declares the product target matrix empty; only five canonical Core IR fixtures plus a bounded source proof are covered. |

Earlier OGM-63/64/65 evidence remains valid and was not invalidated by these merges. OGM-107's Provider resolver is a separate build-plan capability; it does not select a machine-code backend or expand the verified native target set.

## Backend comparison: what the evidence does and does not say

The latest paired OGM-30 Release comparison remains the best quantitative screening signal:

| Metric | Cranelift | LLVM 18 | Interpretation |
|---|---:|---:|---|
| Throughput compile p50 | 570,731 ns | 5,008,998 ns | Cranelift about 8.8× faster on this bounded adapter corpus. |
| Size-profile compile p50 | 575,175 ns | 5,009,720 ns | Same direction and scale. |
| Throughput link p50 | 44,103,643 ns | 44,179,233 ns | Practically equal; paired link confidence interval includes zero. |
| Object size | 3,032 B | 3,368 B | Cranelift smaller by 336 B in this corpus. |
| Shared library size | 26,536 B | 26,624 B | Negligible difference. |
| Compiler peak RSS | ~78.3 MiB | ~78.4 MiB | No material difference in this measurement. |

These are 101-sample PIC measurements on one Linux x86-64 runner and exact-profile benchmark adapters. Runtime fixture samples are not paired across candidates because they run in separate initialized proof Runtime contexts. The production Runtime route through a JavaScript wrapper and C host callback measures a different call boundary from direct interpreter execution; it must not be interpreted as a fair AOT speed comparison.

The SIMD evidence does not reverse the decision. The isolated C memory loop shows LLVM auto-vectorization, but it does not exercise canonical Core IR or JS/TypedArray contracts. The canonical Core IR scalar kernel's Cranelift explicit F64X2 variant emitted packed instructions yet was slower at p50 than Cranelift scalar in the recorded run; LLVM emitted no packed FP instructions for that fixture. The synthetic loop-carried recurrence is not an independent-lane SIMD workload. These observations leave LLVM's optimizer as a worthwhile reference, but do not establish an LLVM production advantage for Ogma workloads.

**Assessment:** Cranelift is the stronger *next candidate to investigate* because of compilation latency and slightly smaller objects. This is not sufficient for GO: correctness, consumer usefulness and required-platform coverage are hard gates, not score inputs. LLVM remains the comparative reference, not a second production backend.

## Target matrix decision

The architecture's product direction includes Windows, Linux, macOS and ARM64. It does not follow that every target is ready for native AOT. The evidence currently supports this matrix:

| Target/evidence | Status on 2026-12-20 | Permitted claim |
|---|---|---|
| x86_64-unknown-linux-gnu | Native object/link/execute and bounded Runtime/GC/transition/debug proofs exist in CI. | Experimental proof host only; **not** a production-supported target. |
| aarch64-unknown-linux-gnu | Target lookup only; no native link/execute evidence or physical low-/mid-range device run. | Unverified; not supported. |
| x86_64-pc-windows-msvc | Target lookup only; no native link/execute proof. | Unverified; not supported. |
| aarch64-apple-darwin | Target lookup only; no native link/execute or physical Apple Silicon run. | Unverified; not supported. |
| x86_64-apple-darwin | No native object/link/execute evidence in the reviewed OGM-62 report. | Unverified; not supported. |

**Approved production native target matrix: empty.** Minimum OS versions, ABI/toolchain floors, CPU feature baselines, linker requirements and release/code-signing constraints have not been ratified. The only complete target proof is a CI host proof. Low-/mid-range ARM64 stays explicitly unsupported/conditional until physical-device evidence exists.

I am not narrowing the product architecture to Linux x86-64 merely to make the matrix non-empty. That would be a product-scope change, not a conclusion supported by the current architecture decision.

## Remaining hard gates for a future GO

1. **Real consumer workload:** prove at least one non-empty native-eligible slice in a representative consumer; the current OGM-63 lowerer accepts 0/16 Brick Breaker functions and leaves all on portable fallback, without establishing their inherent AOT ineligibility. Run its complete host-backed EngineApi/Runtime lifecycle with mixed native and OGMB fallback.
2. **Representative semantics:** broaden the exact same production-produced Core IR corpus delivered to both candidates. Cover calls/closures, dynamic objects and guards, effects, Throw paths, callbacks/re-entry and fallback with the interpreter/Runtime as the oracle.
3. **SIMD / loops:** add a loop-shaped independent-lane workload expressed through supported JS/TypedArray semantics or an explicitly scoped Core IR profile; prove alias/type guards, tails, numeric semantics and fallback. Compare LLVM auto-vectorization with Cranelift's actual supported lowering on the same scalar input.
4. **Whole-consumer cost:** measure compile/link and cold-start, p50/p95/p99 runtime, helper/boxing and tier-boundary costs, Runtime heap/GC, peak RSS, executable and shipped package size. Keep build-toolchain footprint separate from shipped artifacts.
5. **Target approval and execution:** first ratify product OS/ABI/architecture/minimum-CPU policy. Then perform real object emission, relocations, linking and execution on every target to be claimed. A lookup-only triple is not target support.
6. **Backend risk closure:** reconcile exception/unwind and debugger metadata with actual generated artifacts, plus transitive license/MSRV/toolchain maintenance review.

After these gates, rerun both candidates from the same pinned source/Core IR/runtime/host ABI and exact workload/target manifest. Select one only if it passes all mandatory correctness and platform gates. If neither does, retain NO-GO. Do not introduce a production codegen crate before that decision.

## Reproduction and evidence index

- OGM-62 comparison and selection snapshot: [PR #72](https://github.com/AiratGaliev/ogma/pull/72); [final CI run #49571801752](https://github.com/AiratGaliev/ogma/actions/runs/49571801752).
- OGM-63 lowering: [PR #68](https://github.com/AiratGaliev/ogma/pull/68).
- OGM-64 object/link: [PR #69](https://github.com/AiratGaliev/ogma/pull/69).
- OGM-65 GC roots/safepoints: [PR #70](https://github.com/AiratGaliev/ogma/pull/70).
- OGM-66–71 updates and exact-head CI runs: linked in the table above.
- OGM-62 original machine-readable benchmark evidence and historical raw samples remain under results/; new status and gate state are recorded in gate-matrix.json.

## Final status

**NO-GO confirmed on 2026-12-20.** Cranelift is the provisional front-runner for another evidence round, LLVM remains the reference candidate, and the approved production target set remains empty. The decision can be reopened when the concrete gates above are met; no backend or target is silently promoted by issue status or by successful CI on a single proof host.
