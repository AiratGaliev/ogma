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

- `sources/ogm62-source-branch.js` is parsed by the production `ogma-frontend::parse` and compiled by `ogma-compiler::compile`. The resulting verified `FunctionDocument` must match a strict profile (no parameters or captures, Number/F64 return, numeric constants, strict equality, one branch and two numeric return blocks). Each native adapter emits that bounded profile and is checked against the result of compiling the same compilation unit to OGMB and executing it with the production `ogma-interpreter`. The expected and observed value is `11.0`. This is profile recognition and a shape-specific lowering, not general Core IR lowering.
- The exact pinned OGM-100 TypeScript source is vendored at `sources/cge-experiments-brick-breaker-game.ts`. The audit records its upstream revision and SHA-256, parses TypeScript, runs production Core IR compilation, compiles all emitted function documents to portable OGMB and verifies that the production interpreter can load the complete module. On the measured revision: 16 function documents, 16 OGMB artifacts, 16 interpreter-loadable functions. The game lifecycle is not executed because its EngineApi host implementation is outside this benchmark. Native eligibility is `not_assessed`; all functions are retained on portable fallback.

The consumer's operation histogram and function inventory are embedded in the OGM-30 machine-readable report. The benchmark now validates the audit result before writing its report: failure at TypeScript parsing, Core IR compilation, OGMB emission, or interpreter loading fails the OGM-30 run. The test also rejects any accidental native promotion or a changed/incomplete 16-function inventory.

The SIMD experiment is an explicit `--simd-probe` opt-in. The OGM-30 benchmark CI job supplies that flag and uploads the generated object/shared-library/assembly files under its artifact directory. The OGM-31 differential proof intentionally omits the flag: a vector-kernel microbenchmark is not part of that semantic proof and must not make the OGM-31 path execute SIMD-specific Cranelift operations. Without the flag, the report records `simd_vectorization_probe.status = "not_requested"`.

The OGM-62 report is separate from the OGM-30 M0 fixture metrics. It records the production source pipeline boundary, source hash and production interpreter oracle. It does not change the OGM-31 semantic observation map; that map remains byte-for-byte compatible with the portable interpreter baseline.

The source workload also includes a thin JavaScript wrapper that calls the generated native branch through a real ogma-embedding host Function. A separate ogma-production-runtime-probe binary links the production ogma-embedding crate but not the M0 OGM-19 mock proof crate; it receives the same backend shared library and compiler-produced OGMB artifacts as the main benchmark. It runs as a child process because both libraries export canonical C ABI v1 symbol names. It loads them into a production Engine / Runtime / Context; the direct branch is executed by the production interpreter and the wrapper dispatches to the backend function through Context::register_c_host_function; the registered host Function is passed to the compiler-produced wrapper as an explicit argument, not resolved through an ambient global. The callback creates its return Number through ogma_context_create_number and forces a collection with ogma_context_collect_unrooted before returning the callback-scoped handle. The benchmark records 101 paired/interleaved timing samples for the whole Context::execute routes. The OGM-30 workflow builds the probe binary before the benchmark and stores its JSON under the per-backend production_runtime_integration report field; any failed module load, callback call, result equality, forced collection, or callback count makes the OGM-30 run fail.

This is intentionally a feasibility probe, not a production AOT execution pipeline: only one exact-profile no-argument Number/F64 branch is emitted, native code is entered through a JavaScript wrapper/host callback, and compiler-inserted native frame roots/stack maps, direct Runtime dispatch, general Core IR lowering and object/link orchestration remain outside this scope. The native and interpreter timing scopes are not equivalent at the call boundary (the native route includes the wrapper and C host dispatch), so they are reported independently and are not used as a backend winner threshold. The machine-readable per-backend report stores this independently as `production_runtime_integration`; the benchmark fails closed if source-module loading, callback dispatch, result equivalence, forced collection or callback accounting fails.

### Latest production Runtime/ABI feasibility probe

The OGM-30 job builds ogma-production-runtime-probe as a separate executable because the M0 mock proof crate and production ogma-embedding export identical canonical ABI C symbols. The child process loads the backend library and compiler-produced OGMB into production Engine -> Runtime -> Context. A JavaScript wrapper receives the registered host Function explicitly; the callback invokes the native function pointer, creates the Number with ogma_context_create_number, forces ogma_context_collect_unrooted, and returns the callback-scoped handle.

Both candidates return 11.0, matching the production interpreter, and record 104,001 callbacks / forced collections per backend. The latest run is workflow 48740999115; OGM-30 artifact 16498688962 contains both optimizer reports and process RSS data.

| Goal / route, ns per call | Cranelift p50 / p95 / p99 | LLVM p50 / p95 / p99 |
|---|---:|---:|
| Throughput interpreter | 2,242.184 / 2,372.154 / 2,452.334 | 2,129.271 / 2,252.596 / 2,306.151 |
| Throughput native via wrapper / ABI | 13,601.501 / 13,997.685 / 14,045.938 | 13,520.135 / 13,857.304 / 14,522.018 |
| Size interpreter | 2,216.754 / 2,314.687 / 2,358.129 | 2,139.513 / 2,256.863 / 2,484.195 |
| Size native via wrapper / ABI | 13,571.338 / 14,042.594 / 14,190.332 | 13,393.374 / 13,867.643 / 14,054.730 |

These measurements use whole Context::execute. The interpreter route is a direct call; the native route includes the JavaScript wrapper and production C host dispatch. They are not equivalent call boundaries or an AOT speed comparison. The probe covers one no-argument Number/F64 profile and forces one production collection in each callback. It does not prove direct native Runtime dispatch, general Core IR lowering, compiler-generated native roots/stack maps or native frame lifecycle.

## OGM-62 throughput and size optimization profiles

CI runs the same bounded corpus under two representative Release optimization goals:

| Goal | Cranelift | LLVM |
|---|---|---|
| Throughput | opt_level=speed | OptimizationLevel::Default |
| Size | opt_level=speed_and_size | OptimizationLevel::Less |

These are goal-equivalent mappings rather than identical backend flags. Compile/link samples use alternating AB/BA order, with 3 warmups and 101 measured samples per backend. The full raw arrays, compile/link reports and source revision are stored in the OGM-30 artifact.

| Goal / metric | Cranelift | LLVM 18 |
|---|---:|---:|
| Throughput compile p50 | 755,561 ns | 6,193,388 ns |
| Throughput link p50 | 59,590,354 ns | 59,826,775 ns |
| Size compile p50 | 738,548 ns | 6,188,714 ns |
| Size link p50 | 58,631,497 ns | 58,656,971 ns |
| Object size, both goals | 3,104 B | 3,368 B |
| Linked library size, both goals | 30,632 B | 26,624 B |

Paired compile/link means, sample standard deviations and 95% confidence intervals are in the machine-readable OGM-62 evidence summary. The compile intervals favour Cranelift for these exact-profile adapters; link intervals include zero. The size goal did not change emitted object/shared-library sizes on this corpus.

### Isolated compiler and Runtime peak RSS

The CI job wraps each compile-only backend process with GNU time -v, separately for Cranelift/LLVM × throughput/size. These values include the benchmark process image, startup and Core IR corpus loading; they are not incremental backend-only memory consumption.

| Process peak RSS | Throughput CRL | Throughput LLVM | Size CRL | Size LLVM |
|---|---:|---:|---:|---:|
| Compiler benchmark process | 78,500 KiB | 78,464 KiB | 78,464 KiB | 78,504 KiB |
| Production Runtime probe child | 4,968 KiB | 4,860 KiB | 4,860 KiB | 4,860 KiB |

The installed LLVM/Clang packages total 446,670 KiB (~436.2 MiB) on this runner. This is build-machine toolchain footprint, not an end-user deployment package.

## OGM-62 SIMD/vectorization feasibility probe

The throughput job runs a separate C microkernel, dst[i] = a[i] * scale + b[i], under a disjoint-buffer caller contract. It is not canonical Core IR, JavaScript or TypedArray semantics. LLVM uses auto-vectorization; Cranelift uses an explicit F64X2 vector lowering.

| Variant | Vector width | p50 ns/element | p95 | p99 | Bandwidth |
|---|---:|---:|---:|---:|---:|
| LLVM auto | 4 × f64 / 256 bit | 0.32059 | 0.33080 | 0.33421 | 74.86 GB/s |
| LLVM scalar | Scalar | 0.46145 | 0.47669 | 0.54593 | 52.01 GB/s |
| Cranelift explicit F64X2 | 2 × f64 / 128 bit | 0.42191 | 0.43840 | 0.44160 | 56.88 GB/s |
| Cranelift scalar CLIF | Scalar | 0.67398 | 0.95724 | 0.97063 | 35.61 GB/s |

Clang 18 -O3 -march=native reports LLVM width 4 and interleave count 4. Exact f64-bit checks pass for all four variants over lengths 0, 1, 2, 3, 4, 5, 7, 15, 16, 17 and 257. Machine-code inspection confirms packed vmulpd/vaddpd in LLVM auto and Cranelift explicit F64X2 output; scalar variants contain no packed FP instructions. LLVM has scalar tails. Buffers are disjoint by contract and no runtime alias guards are emitted. Widths differ; only x86-64 ran. This does not meet the production Core IR/JavaScript SIMD gate.



## Reproduction

The focused CI workflow pins Rust 1.100.0, Cranelift 0.137.2, Inkwell 0.11.0 and LLVM 18. On Ubuntu 24.04 install llvm-18-dev, clang-18, build-essential and GNU time.

~~~sh
cargo fmt --manifest-path benchmarks/backend-codegen/Cargo.toml -- --check
cargo clippy --manifest-path benchmarks/backend-codegen/Cargo.toml --all-targets --all-features --locked -- -D warnings
cargo test --manifest-path benchmarks/backend-codegen/Cargo.toml --all-features --locked

# Throughput goal; includes the separately labelled SIMD microkernel.
cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --bin ogma-backend-codegen-benchmark --locked --release -- \
  --iterations 50000 --warmups 3 --samples 101 --optimization-goal throughput --simd-probe \
  --revision "$(git rev-parse HEAD)" --output /tmp/ogm30-throughput.json

# Size goal; SIMD is not requested in this profile.
cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --bin ogma-backend-codegen-benchmark --locked --release -- \
  --iterations 50000 --warmups 3 --samples 101 --optimization-goal size \
  --revision "$(git rev-parse HEAD)" --output /tmp/ogm30-size.json

# Isolated one-backend compiler RSS example; CI repeats for each backend and goal.
 /usr/bin/time -v -o /tmp/ogm30-rss-cranelift-throughput.txt \
  target-ogm30/release/ogma-backend-codegen-benchmark \
  --compile-only-backend cranelift --optimization-goal throughput \
  --revision "$(git rev-parse HEAD)" --output /tmp/cranelift-throughput.o
~~~

The OGM-30 CI workflow also builds the production Runtime probe, measures its child-process RSS per backend/profile, validates both JSON profile reports and all resource reports, and uploads raw arrays, time-v logs, objects, libraries, SIMD assembly and the resolved Cargo.lock. Compile/link samples are interleaved AB/BA. Runtime fixture distributions stay inside their per-backend initialized OGM-19 proof Runtime and are measured serially; the separate production interpreter/native probe interleaves those two routes within each candidate process.

Peak compiler RSS includes the benchmark executable process and Core IR corpus loading. Peak production Runtime RSS includes the isolated ogma-production-runtime-probe child. Neither metric is an incremental backend-only allocation measurement or a whole-consumer/game memory profile. Target lookup remains distinct from target object emission, relocation, linking and execution evidence.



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

The SHA-256 digests and verification commands are in `../backend-selection/results/ogm62-evidence-manifest.json`. The committed gzip archive is historical from source revision `3f9c58e490b4858642439232e5624cd5c5de9a4a`; current throughput/size arrays and resource reports are in OGM-30 artifact [16498688962](https://github.com/AiratGaliev/ogma/actions/runs/48740999115/artifacts/16498688962) and the OGM-31 proof is in [16498364386](https://github.com/AiratGaliev/ogma/actions/runs/48740999115/artifacts/16498364386).

## Decision policy

The [M0 decision record](decision-record.md) records historical candidate-screening evidence. OGM-62 now executes a bounded production Engine/Runtime/Context callback and collector feasibility probe, but it does not implement a general production native compiler or direct Runtime-native dispatch. The OGM-62 decision is an explicit NO-GO; neither Cranelift nor LLVM is selected for production.


## OGM-62 latest decision snapshot

The latest measured source revision is 4458bd6c62901420bc1481b111d468860516a4d4, verified by workflow 48740999115. Both optimization goals and per-process RSS measurements passed. Cranelift compile p50 is approximately 8.2–8.4× lower on this bounded exact-profile corpus; link confidence intervals include zero. Runtime workload results are mixed, and the size goal did not change object/shared-library sizes. The measured SIMD comparison is a separate C microkernel with mismatched vector widths and is not production Core IR or TypedArray evidence.

The decision remains NO-GO. Production source/Core IR lowering, direct Runtime-native dispatch, native roots/stack maps, full consumer execution, production SIMD semantics and non-x86 target evidence remain open. No production backend crate/dependency has been added.
