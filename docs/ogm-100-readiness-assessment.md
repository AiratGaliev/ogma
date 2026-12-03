# OGM-100 readiness assessment

**Assessment date:** 2026-12-03
**Repository:** `AiratGaliev/ogma`
**Base:** `dev` at `ce9473f598ff4dbe24f4be69c41ce0ddb661a652`
**Assessment branch:** `feat/ogm-100-brick-breaker-pilot-readiness`
**Purpose:** verify whether the current M2 implementation can start and complete the pinned Brick Breaker pilot. This document is a preflight record, not the OGM-100 implementation or a consumer acceptance report.

## Decision

- **Ready to start OGM-100:** yes. Its declared prerequisites (OGM-93, OGM-54, OGM-56 and OGM-57) are marked Done and their implementation paths are present in the Rust workspace.
- **Ready to pass OGM-100 acceptance now:** no. The frozen Brick Breaker TypeScript and generated JavaScript both fail in the real `ogma compile` pipeline before an OGMB artifact can be produced.
- **Interpretation:** this is an expected M2 implementation gap, not evidence that the completed M1/TypeScript/binding tasks should be reopened. OGM-100 explicitly owns the workload inventory and the reusable, bounded ECMAScript/Core IR/Runtime extensions needed by this game.

## Frozen consumer baseline

The following files were retrieved from the exact commit already recorded in `docs/compatibility-profile.md`:

| Item | Frozen value |
|---|---|
| Consumer repository | `AiratGaliev/cge-experiments` |
| Commit | `91dfa48300f6ba3f0bc4f2a9db9b7ac298dc508c` |
| TypeScript | `rust-brick-breaker/scripts/game.ts` |
| TypeScript blob | `404916d5416077528920d9dbbf5a4769f5c8a502` |
| Generated JavaScript | `rust-brick-breaker/assets/game.js` |
| JavaScript blob | `4fddc001d9ff946280309d72e38c0c72a0f57f31` |
| Reference backend | `rquickjs 0.14.0`, QuickJS-NG commit `0fdea21ff1090084e91dad812b343d92e79ba9d9` |

The TypeScript and generated JavaScript sources were staged only under the ignored local `target/` directory for verification; no consumer source was copied into the tracked Ogma tree.

## Direct compiler reproduction

Using the locally built production CLI:

```powershell
.\target\debug\ogma.exe compile target\ogm100-game.ts -o target\ogm100-game.ogmb
.\target\debug\ogma.exe compile target\ogm100-game.js -o target\ogm100-game-js.ogmb
```

Both commands fail with exit code 4:

- TypeScript: `game.ts:143:7 error[semantic.unsupported_binding]` — binding `BrickBreakerGame` is not representable in the M1 Core IR environment contract.
- Generated JavaScript: `game.js:15:7 error[semantic.unsupported_binding]` — the same class binding is rejected after the TypeScript transform.

This demonstrates that Oxc parsing/type erasure is reached, but the semantic/Core IR pipeline cannot represent the game class. The failure is not a missing TypeScript annotation transform.

## Feature probes

Small isolated TypeScript programs were compiled with the same CLI to distinguish the first blocker from the rest of the missing language/runtime surface.

| Required construct | Observed result |
|---|---|
| Class declaration / instance | `semantic.unsupported_binding` for the class name |
| `new` expression / `new Set()` | `lowering.unsupported_expression` |
| Object literal and object spread | `lowering.unsupported_expression` |
| Array literal | `lowering.unsupported_expression` |
| Optional chaining | `lowering.unsupported_expression` |
| Nullish coalescing | `lowering.unsupported_expression` |
| Template literal interpolation | `lowering.unsupported_expression` |
| `for...of` | `lowering.unsupported_statement` |
| Compound assignment (`+=`) | `lowering.unsupported_expression` |
| Logical OR (`||`) | `lowering.unsupported_expression` |
| `this` expression | `lowering.unsupported_expression` |
| `Math`, `Number`, `globalThis` globals | `lowering.unresolved_global` |
| `undefined` in a comparison | Compiles in the isolated probe |

The game additionally needs a real generic `Set` builtin: construction, mutation, membership, deletion, clearing, size and iteration must have ordinary Runtime/GC semantics. A generic property-call expression compiling against an arbitrary parameter is not evidence that the `Set` builtin exists.

Other constructs visible in the pinned game include method calls with receiver preservation, C-style loops, computed array indexing, object property reads/writes, arithmetic/coercion and input boolean combinations. They must be covered by the game integration tests rather than inferred from parser acceptance.

## Dependency and issue state

| Issue | Linear status | Relevance |
|---|---|---|
| OGM-93 | Done | Production compile/inspect/run CLI |
| OGM-54 | Done | Pinned TypeScript frontend and type-erasure path |
| OGM-55 | Done | Rust export metadata and derive macros |
| OGM-56 | Done | TypeScript declarations and host registration |
| OGM-57 | Done | Checked type mappings, scoped/persistent handles |
| OGM-58 | Done | Async Rust task bridge; not required by this synchronous game |
| OGM-59 | Done | Initial Node resolver/CJS layer; not required by this single-script game |
| OGM-60 | Done | TypeScript source identity and span propagation |
| OGM-61 | Done | DAP adapter; beyond OGM-100's minimum prerequisites |
| OGM-51 | In Progress | M2 parent issue |
| OGM-100 | Todo | The game integration, parity and performance pilot has not been delivered |

The compatibility profile already records the frozen consumer baseline and explicitly says that no Ogma execution, parity result or side-by-side performance result exists yet.

## Work that belongs in OGM-100

The pilot should add only the general-purpose subset required by the pinned game, with positive, negative and boundary tests:

1. Class declarations, instance construction, class fields/methods, method receivers and `this`, using the existing Runtime object/function model rather than game-specific VM shortcuts.
2. Object and array literals, object spread, computed access and compound assignments.
3. Optional chaining, nullish coalescing, logical short-circuit operators and template literals.
4. A bounded standard `Set` implementation and `for...of` iteration, including GC/lifecycle correctness.
5. Explicit `Math`, `Number` and `globalThis` intrinsic/global contracts required by the game.
6. End-to-end direct `.ts` compilation and execution of the byte-identical pinned `assets/game.js` bytes through the public Rust Runtime/Context API.
7. Deterministic gameplay parity coverage for initialization, keyboard/gamepad input, paddle movement, collisions, scoring, lives, victory/game-over, restart and shutdown.
8. The OGM-100 benchmark contract: separate startup/load/initialization, lifecycle/update, host boundary, CPU-only game tick and memory; same host and inputs; at least three independent rounds; raw samples and p50/p95/p99/variability; QuickJS-NG retained as selectable reference.
9. At least one interactive desktop smoke run. Headless tests do not replace this acceptance item.

Native AOT, hybrid execution, npm lockfile ingestion and broader Node compatibility are outside this pilot and must remain outside the change.

## Local verification record

The final local verification pass completed successfully on this branch:

- `cargo fmt --all -- --check` — passed.
- `cargo clippy --locked --workspace --all-targets -- -D warnings` — passed.
- `cargo clippy --locked -p ogma-dap --all-targets --features dap -- -D warnings` — passed.
- `cargo test --locked --workspace` — passed, including unit, integration, pnpm resolver and doctest targets.
- `cargo test --locked -p ogma-dap --features dap` — 14 passed, 0 failed.
- `git diff --check` — passed.

The local compile probes are intentionally recorded as **failures of the current language/runtime profile**, not as passing checks: both frozen game sources fail at the class binding, and isolated probes fail for the additional constructs listed above. The first local test attempts also exposed Windows portability problems in line-ending comparison, Python launcher selection, Unix-only test imports and POSIX-only DAP fixture paths. These were corrected in this assessment branch and the affected checks were rerun successfully. A green workspace test result is engineering verification only; it does not imply that the Brick Breaker pilot itself has passed.

## Acceptance boundary

The conclusion above is the preflight decision captured before OGM-100 implementation. It is retained as historical evidence; current delivery status and verification are recorded below.

## Post-implementation follow-up — 2026-12-03

### Implemented consumer slice

- Both frozen inputs now compile through the Ogma TypeScript/JavaScript frontend and compiler to verified OGMB: the original `scripts/game.ts` is parsed as TypeScript, and the unchanged generated `assets/game.js` is compiled as JavaScript.
- The consumer has a selectable backend: QuickJS-NG remains the default/reference (`CGE_SCRIPT_BACKEND=quickjs`), and Ogma is selected with `CGE_SCRIPT_BACKEND=ogma`. Both use the same ECS, Jolt Physics, keyboard/gamepad, time and audio host-command contract.
- Ogma executes the pinned game through a Runtime-owning Context. Its headless lifecycle tests cover initialization, repeated update and shutdown; the selected `globalThis` state remains alive across frame executions.
- Deterministic QuickJS-NG differential tests compare initialization and recorded frame commands, then run collision processing through all 36 bricks, victory and score, three lives, Game Over and Set-based restart. Both backends emit identical `RuntimeCommand` sequences for those recorded cases.
- The compatibility profile has been revised to 1.2.0. It declares only the exact OGM-100 language/builtin subset as partial; it does not widen the three-test Test262 allowlist or claim general ECMAScript conformance.

### Verification completed

- `cargo test --locked --workspace` in Ogma — passed, including compiler 55/55 and embedding 74/74.
- `cargo clippy --locked --workspace --all-targets -- -D warnings` in Ogma — passed.
- `cargo test --offline` in `rust-brick-breaker` — 58 library tests and 4 runner tests passed.
- `cargo clippy --offline --all-targets -- -D warnings` in `rust-brick-breaker` — passed.
- `cargo fmt --all -- --check` / `cargo fmt -- --check` — passed after formatting both workspaces.
- Release desktop smoke with `CGE_SCRIPT_BACKEND=ogma` — window `Codogma Native 2D Runtime` remained responsive; WGPU selected NVIDIA GeForce RTX 3060 Laptop GPU; the pinned game created 44 ECS entities, 40 rectangles, 1 circle, 3 labels and 41 Jolt bodies. Escape produced a confirmed clean process exit. This verifies native startup/initialization/shutdown; the live game's visual states were not inspected with a frame capture.
- Three independent Criterion rounds (`ogm100-round-1/2/3`) were saved under `target/criterion`. The report and interpretation are in the consumer's `BENCHMARKS.md`. Ogma's steady Brick Breaker update measured 645.291 µs mean (outer range of per-round 95% CIs: 589.126–713.670 µs) versus QuickJS-NG 0.941 µs (0.854–1.057 µs). The measured workload remains below 1 ms at p99 for the sample game, but the generic managed-Array batch host API is a material performance limitation at larger sizes (about 7.25 ms / 22.06 ms / 84.25 ms for 16 / 64 / 256 positions). These are CPU microbenchmarks, not whole-frame/GPU results.

### Decision

**Conditional Go for the pinned Brick Breaker vertical slice only.** The exact consumer sources compile and execute, the deterministic headless gameplay parity scenarios pass, the three-round benchmark record exists, and a release native desktop startup/exit smoke succeeded. This does not qualify Ogma for general JavaScript applications: per-iteration lexical environments, arbitrary iterator protocol, broader built-ins, exception-handler regions and full ECMAScript/Test262 coverage remain incomplete. The managed Array host-batch performance needs a separate representation/API optimization before it is recommended for larger data-oriented consumers.

The following remain open before calling OGM-100 fully closed: review/commit/push/PR of the uncommitted changes, visual in-window inspection of the game states, and a follow-up design/benchmark for the Array/host-batch bottleneck. No PR has been created and the Linear issue remains In Progress.
