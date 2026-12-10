# OGM-30 — Cranelift ObjectModule vs LLVM

This benchmark crate retains the M0 exact-fixture comparison and now also hosts the OGM-62 bounded source/compiler/interpreter evidence extension. The five canonical fixture adapters remain the M0 corpus; the additional source-derived/consumer audit is explicitly reported separately and must not be interpreted as general Core IR lowering. It consumes the project's canonical
`ogma.core-ir/1.0.0` positive fixtures rather than inventing a second IR schema.
The backend recommendation and its re-evaluation criteria are recorded in
[decision-record.md](decision-record.md). The workload manifest points to exact fixtures under `tests/core-ir/fixtures`.
Before lowering, the harness validates each fixture's exact block order, instruction
order and operands, result identifiers, branch/loop edges, exception edge and host
capability symbol. The lowerers are fixture-profile adapters, not a general-purpose
Core IR compiler; a fixture drift fails validation rather than silently benchmarking
a stale handwritten lowering.

## Canonical Core IR workloads

| Workload | Canonical fixture | Measured behavior |
|---|---|---|
| SSA branch | `positive-ssa-branch.json` | `js.strict_equal`, branch and return |
| Loop-carried values | `positive-loop-carried-values.json` | loop CFG, `js.strict_equal`, `js.add`, `js.to_number` |
| Dynamic exception | `positive-dynamic-exception.json` | `js.add`, explicit exception edge and `js.throw` completion |
| Call boundary | `positive-call-boundary.json` | string/number `js.add` and indirect `js.call`; the fixture's unused pure equality result may be eliminated by either optimizer |
| Host capability | `positive-host-call.json` | `host.call` with stable symbol `benchmark.host.echo` |

The host-call fixture is also added to the canonical Core IR fixture manifest and is
validated by the project's existing Core IR Fast checks.

## Backend prototypes

- **Cranelift:** `cranelift-object::ObjectModule`, native host ISA, speed optimization.
  `cranelift_native::builder()` detects the host ISA and native feature flags.
- **LLVM:** LLVM 18.1 through Inkwell, native target machine, default optimization.
  It receives the same host CPU name and host feature set reported by LLVM, so the
  comparison does not pit Cranelift host-specific code against LLVM's generic target.
- Both emit PIC object files with matching exported C ABI signatures and link the
  same C helper shim. Generated functions are loaded and exercised through their native
  symbols; semantic checks run before timing.
- The loop fixture lowers numeric `js.add` to a boxed helper result followed by
  `js.to_number`. The call-boundary fixture exercises string-plus-number concatenation
  (the C helper checks the exact expected string) and an indirect function-reference
  call. Its `js.strict_equal` result is unused and can be dead-code-eliminated, so its
  runtime cost is not attributed to that workload; observable strict equality is
  measured in the branch/loop workloads. The dynamic-exception fixture lowers the
  explicit exception edge to a tagged completion and exercises `js.throw` propagation.
- The original OGM-31 helper fixtures remain deterministic stubs, not the production
  Ogma Runtime. Their string/number `js.add` path is a narrow specialization.
- OGM-32 adds a separate, versioned C-compatible AOT host-function table over the
  existing OGM-21 `HostFunctionRegistry`. Generated Cranelift and LLVM functions call
  native C dispatch helpers; those helpers validate ABI/table/descriptor versions and
  choose the registered typed thunk or generic fallback. Native code receives only
  fixed-layout metadata, opaque OGM handles, C function pointers and host-owned
  `user_data`; it does not depend on Rust's default ABI or expose internal Runtime
  layouts.
- The OGM-32 proof compares typed, generic, opaque-handle and Throw results with the
  interpreter-side OGM-21 dispatch path. It also exercises re-entrant callbacks,
  root preservation during OGM-27 safepoints, capability denial, signature mismatch,
  cancellation and incompatible ABI versions. The generic callback forces an
  OGM-19 unrooted collection while callback argument handles are borrowed.
- This remains an M0 integration proof, not a production JavaScript/TypeScript Runtime:
  the C helper adapts its fixed numeric benchmark result to an `int64_t` return with a
  separate completion/status snapshot; it is not a general ECMAScript Value ABI,
  production stack-map encoder or collector. OGM-27's modeled shadow-frame contract
  is still distinct from production machine-code stack maps and GC.

## OGM-32 AOT host-call ABI

The focused OGM-31/32 CI job builds the OGM-32 table and its C layout assertions
alongside the OGM-19 ABI, OGM-20 execution scopes, OGM-21 typed dispatch and
OGM-27 runtime-boundary crates. It then executes the same host-call cases through
both native backends and validates the emitted JSON evidence. The AOT table is an
adapter over OGM-21's registered slots, not a second host-function registry.

The public C contract is defined in `include/ogma_aot_host_calls.h`; Rust's
`repr(C)` mirror and dispatch adapters are in `src/aot_host_abi.rs`. The ABI is
major/minor versioned, carries structure sizes and descriptor versions, bounds table
and argument counts, rejects unsupported suspension and unknown effects, and keeps
internal registry slots behind opaque host-owned bindings. The C helper is linked
only into the M0 proof harness.

## OGM-62 source-derived and consumer audit

The benchmark-only dependency on ogma-embedding is confined to this standalone evidence crate; it is not added to ogma-interpreter or the production runtime dependency graph. Fast CI's interpreter-only dependency-tree check remains the guard for that separation.

The OGM-62 extension adds two deliberately separate checks:

- `sources/ogm62-source-branch.js` is parsed by the production `ogma-frontend::parse` and compiled by `ogma-compiler::compile`. The resulting verified `FunctionDocument` must match a strict profile (no parameters, Number/F64 return, numeric constants, strict equality, one branch and two numeric return blocks). Each native adapter emits that bounded profile and is checked against the result of compiling the same compilation unit to OGMB and executing it with the production `ogma-interpreter`. The expected and observed value is `11.0`. This is profile recognition and a shape-specific lowering, not general Core IR lowering.
- The exact pinned OGM-100 TypeScript source is vendored at `sources/cge-experiments-brick-breaker-game.ts`. The audit records its upstream revision and SHA-256, parses TypeScript, runs production Core IR compilation, compiles all emitted function documents to portable OGMB and verifies that the production interpreter can load the complete module. On the measured revision: 16 function documents, 16 OGMB artifacts, 16 interpreter-loadable functions. The game lifecycle is not executed because its EngineApi host implementation is outside this benchmark. Native eligibility is `not_assessed`; all functions are retained on portable fallback.

The consumer's operation histogram and function inventory are embedded in the OGM-30 machine-readable report. The benchmark now validates the audit result before writing its report: failure at TypeScript parsing, Core IR compilation, OGMB emission, or interpreter loading fails the OGM-30 run. The test also rejects any accidental native promotion or a changed/incomplete 16-function inventory.

The SIMD experiment is an explicit `--simd-probe` opt-in. The OGM-30 benchmark CI job supplies that flag and uploads the generated object/shared-library/assembly files under its artifact directory. The OGM-31 differential proof intentionally omits the flag: a vector-kernel microbenchmark is not part of that semantic proof and must not make the OGM-31 path execute SIMD-specific Cranelift operations. Without the flag, the report records `simd_vectorization_probe.status = "not_requested"`.

The OGM-62 report is separate from the OGM-30 M0 fixture metrics. It records the production source pipeline boundary, source hash and production interpreter oracle. It does not change the OGM-31 semantic observation map; that map remains byte-for-byte compatible with the portable interpreter baseline.

The source workload also includes a thin JavaScript wrapper that calls the generated native branch through a real ogma-embedding host Function. A separate ogma-production-runtime-probe binary links the production ogma-embedding crate but not the M0 OGM-19 mock proof crate; it receives the same backend shared library and compiler-produced OGMB artifacts as the main benchmark. It runs as a child process because both libraries export canonical C ABI v1 symbol names. It loads them into a production Engine / Runtime / Context; the direct branch is executed by the production interpreter and the wrapper dispatches to the backend function through Context::register_c_host_function; the registered host Function is passed to the compiler-produced wrapper as an explicit argument, not resolved through an ambient global. The callback creates its return Number through ogma_context_create_number and forces a collection with ogma_context_collect_unrooted before returning the callback-scoped handle. The benchmark records 101 paired/interleaved timing samples for the whole Context::execute routes. The OGM-30 workflow builds the probe binary before the benchmark and stores its JSON under the per-backend production_runtime_integration report field; any failed module load, callback call, result equality, forced collection, or callback count makes the OGM-30 run fail.

This is intentionally a feasibility probe, not a production AOT execution pipeline: only one exact-profile no-argument Number/F64 branch is emitted, native code is entered through a JavaScript wrapper/host callback, and compiler-inserted native frame roots/stack maps, direct Runtime dispatch, general Core IR lowering and object/link orchestration remain outside this scope. The native and interpreter timing scopes are not equivalent at the call boundary (the native route includes the wrapper and C host dispatch), so they are reported independently and are not used as a backend winner threshold. The machine-readable per-backend report stores this independently as `production_runtime_integration`; the benchmark fails closed if source-module loading, callback dispatch, result equivalence, forced collection or callback accounting fails.

### Latest production Runtime/ABI feasibility probe

The OGM-30 job builds `ogma-production-runtime-probe` as a separate Cargo binary because the M0 mock proof crate and production `ogma-embedding` export identical stable C ABI symbols. The child process loads the exact backend shared library and compiler-produced OGMB module into a production `Engine -> Runtime -> Context`. A JavaScript wrapper receives the registered host Function as an explicit argument; the callback enters the native function pointer, converts the result with `ogma_context_create_number`, forces `ogma_context_collect_unrooted`, and returns the callback-scoped handle.

Both candidates pass with exact result `11.0` matching the production interpreter and record 104,001 callback invocations / 104,001 forced collections (one validation call plus 104,000 measured calls) per backend.

| Route | p50 ns/call | p95 | p99 |
|---|---:|---:|---:|
| Production interpreter, Cranelift run | 2,084.837 | 2,368.959 | 2,490.119 |
| Native function via production host ABI, Cranelift | 11,408.159 | 11,749.456 | 11,834.101 |
| Production interpreter, LLVM run | 2,083.849 | 2,312.406 | 2,437.562 |
| Native function via production host ABI, LLVM | 11,820.633 | 12,895.748 | 13,589.512 |

The two routes do different call-boundary work: the native path includes a JavaScript wrapper and production C host callback, while the reference is a direct interpreter call. These values demonstrate a real ABI/callback/GC feasibility path; they are not an AOT speedup comparison. Only one no-argument Number/F64 profile is covered. General Core IR lowering, direct Runtime native dispatch, native frame roots/stack maps, broad exception semantics and Brick Breaker execution remain out of scope.

## OGM-62 SIMD/vectorization probe

The OGM-30 job opts into a separate C codegen microkernel comparison using \`--simd-probe\`. It is not canonical Core IR, JavaScript or TypedArray semantics. The operation is \`dst[i] = a[i] * scale + b[i]\`, with an explicit disjoint-buffer contract and no alignment assumptions.

Latest run: source revision `d0043e2a5cb75ededc045faf97c20b94aa6614c7`, workflow [48590455762](https://github.com/AiratGaliev/ogma/actions/runs/48590455762), Linux x86-64 AMD EPYC 9V74 80-Core Processor, 3 warmups and 101 samples over 65,536 elements × 64 iterations/sample.

| Variant | Vector width | p50 ns/element | p95 | p99 | Effective bandwidth |
|---|---:|---:|---:|---:|---:|
| LLVM auto-vectorized (`-O3 -march=native`) | 8 × f64 / 512 bit | 0.2594 | 0.2632 | 0.2692 | 92.51 GB/s |
| LLVM scalar (`-fno-vectorize`) | Scalar | 0.3449 | 0.3485 | 0.3523 | 69.59 GB/s |
| Cranelift explicit F64X2 | 2 × f64 / 128 bit | 0.4130 | 0.4166 | 0.4250 | 58.11 GB/s |
| Cranelift scalar CLIF | Scalar | 0.8223 | 0.8277 | 0.8351 | 29.19 GB/s |

LLVM loop-vectorizer diagnostics report width 8 and emit packed AVX-512 `vmulpd`/`vaddpd` operations on this host. The disassembly scan found packed FP operations in LLVM auto and explicit Cranelift F64X2 output; neither scalar output had packed FP instructions. Output correctness is checked by exact f64-bit comparison over lengths `0, 1, 2, 3, 4, 5, 7, 15, 16, 17, 257`, covering short vectors and scalar tails.

Cranelift 0.137.2 x64 accepted explicit F64X2; the initial F64X4 (256-bit) attempt was rejected. LLVM auto is ~1.33x faster than its scalar path; Cranelift explicit F64X2 is ~1.99x faster than Cranelift scalar. LLVM auto throughput is ~1.59x the Cranelift explicit path on this host, but widths differ (8 lanes vs 2), so this is not a width-matched comparison.

Inputs are contractually disjoint; there are no runtime alias guards. A production JS implementation must prove non-aliasing or add guards and portable fallback. The probe does not modify canonical Core IR, does not execute the production Runtime, and does not promote any JS function to native. It ran only on x86-64; peak RSS and ARM64 were not measured. The production SIMD gate therefore remains partial, not satisfied.

The SIMD probe is opt-in: OGM-30 CI supplies \`--simd-probe\`; OGM-31 semantic-equivalence proof does not invoke this separate kernel.

## Reproduction

The focused CI job pins Rust 1.100.0, Cranelift 0.137.2, Inkwell 0.11.0 and LLVM 18.1.
On Ubuntu 24.04 with `llvm-18-dev`, `clang-18` and `build-essential`:

```sh
cargo fmt --manifest-path benchmarks/backend-codegen/Cargo.toml -- --check
cargo clippy --manifest-path benchmarks/backend-codegen/Cargo.toml --all-targets --all-features --locked -- -D warnings
cargo test --manifest-path benchmarks/backend-codegen/Cargo.toml --all-features --locked
cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --bin ogma-backend-codegen-benchmark --locked --release -- \
  --iterations 50000 --warmups 3 --samples 101 --simd-probe \
  --revision "$(git rev-parse HEAD)" --output /tmp/ogm30-report.json
```

The report records source/tested revisions, Rust/LLVM/Clang and OS versions, CPU model
and target features, first-invocation compile/link timings (single diagnostic samples;
the backend order is sequential, so they are not used as steady-state comparisons),
three discarded compile/link warmups, and 101-sample steady-state compile/link
distributions with raw samples,
object/shared-library sizes, per-fixture p50/p95/p99 and throughput, direct helper
baselines, target lookup, installed size for the explicitly listed LLVM/Clang packages
(not the full transitive apt dependency closure or runtime deployment size), Cargo
source size and recursively scanned native build artifacts (including the explicitly
configured Cargo target directory, matched filenames, file counts and byte totals), and
integration notes. Target lookup is not a cross-link or target ABI
proof. Peak compiler RSS, cross-target linking and deployment-package measurements
are not collected by this M0 harness and must not be inferred from the reported
metrics. Results are specific to the recorded runner.

## Committed evidence

The raw machine-readable report is committed as
`results/ogm30-report.json.gz` (gzip-compressed JSON, including all measurement samples).
Inspect it with `gzip -dc benchmarks/backend-codegen/results/ogm30-report.json.gz`.
The report's `tested_revision` identifies the exact source revision measured; the later
commit that adds the evidence file and decision record does not alter that measured code.
The CI artifact also retains the resolved `Cargo.lock` used for the run.

## OGM-62 committed reproducibility files

The committed gzip raw-sample archive is historical; the latest complete OGM-62 101-sample backend/runtime/SIMD arrays and production Runtime probe results are retained in the current workflow artifact. The exact benchmark dependency lock remains committed in the backend-selection evidence directory:

- `../backend-selection/results/ogm62-raw-samples.json.gz` — all raw measurement arrays.
- `../backend-selection/results/ogm30-Cargo.lock.gz` — exact standalone lock used by OGM-30/31.

The SHA-256 digests and verification commands are in `../backend-selection/results/ogm62-evidence-manifest.json`. The detailed JSON reports and generated native objects/assembly remain available in the linked Actions artifacts. The measured code revision remains `3f9c58e490b4858642439232e5624cd5c5de9a4a`; adding the evidence archive does not change benchmarked code.

## Decision policy

The [M0 decision record](decision-record.md) records historical candidate-screening evidence. The OGM-62 decision is a separate explicit NO-GO; neither Cranelift nor LLVM is selected for production. The benchmark does not implement a general production native compiler or route generated code through the production Ogma Runtime.


## OGM-62 latest backend comparison (separate from historical M0 results)

The latest OGM-62 comparison measured source revision `d0043e2a5cb75ededc045faf97c20b94aa6614c7` in [workflow 48590455762](https://github.com/AiratGaliev/ogma/actions/runs/48590455762). Full JSON reports, complete 101-sample compile/link/runtime/SIMD arrays and per-backend production Runtime probe results are in OGM-30 artifact [16426921822](https://github.com/AiratGaliev/ogma/actions/runs/48590455762/artifacts/16426921822); the OGM-31 same-Core-IR proof is in [16427520074](https://github.com/AiratGaliev/ogma/actions/runs/48590455762/artifacts/16427520074).

| Metric | Cranelift | LLVM 18 |
|---|---:|---:|
| Native compile p50 | 476,277 ns | 5,249,119 ns |
| Native link p50 | 55,440,665 ns | 55,425,475 ns |
| Object size | 3,104 B | 3,368 B |
| Linked shared library | 30,632 B | 26,624 B |
| SIMD microkernel p50 | 0.4130 ns/element (F64X2) | 0.2594 ns/element (auto, 8 lanes) |

The committed `ogm62-raw-samples.json.gz` is the historical 101-sample set from run 48498285503 / source revision `3f9c58e490b4858642439232e5624cd5c5de9a4a`; it is not the latest dataset. Run 48590455762 retains the latest raw arrays and production integration measurements in the linked Actions artifacts for 90 days. These bounded adapter, host-callback feasibility and C microkernel measurements do not select a production backend.
