# OGM-30 â€” Cranelift ObjectModule vs LLVM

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

The OGM-62 extension adds three deliberately separate checks:

- `sources/ogm62-source-branch.js` is parsed by the production `ogma-frontend::parse` and compiled by `ogma-compiler::compile`. The resulting verified `FunctionDocument` must match a strict profile (no parameters or captures, Number/F64 return, numeric constants, strict equality, one branch and two numeric return blocks). Each native adapter emits that bounded profile and is checked against the result of compiling the same compilation unit to OGMB and executing it with the production `ogma-interpreter`. The expected and observed value is `11.0`. This is profile recognition and a shape-specific lowering, not general Core IR lowering.
- sources/ogm62-independent-loop.ts is parsed by the production TypeScript frontend/compiler. Its current FunctionDocument remains portable because lexical-environment loads/stores, dynamic relational/arithmetic guards and boxed representations do not yet have a complete native Runtime lowering; the report preserves those exact fallback diagnostics and also runs the shared application-candidate admission API. Separately, a canonical typed Core IR loop is emitted by both experimental object candidates and compared against the portable interpreter. The same application candidate rejects that loop because it does not yet emit in-loop safepoint polls. Generic loop backend measurements are therefore not represented as application native eligibility.
- The exact pinned OGM-100 TypeScript source is vendored at sources/cge-experiments-brick-breaker-game.ts. The audit records its upstream revision and SHA-256, parses TypeScript, runs production Core IR compilation, compiles all emitted function documents to portable OGMB and verifies that the production interpreter can load the complete module. Its per-function native eligibility is assessed by ogma-cranelift-candidate::assess_function, the same admission gate used by the hybrid application build. This gate accepts only bounded, pure F64 functions with no captures, managed roots, effects or CFG back-edges. The current pinned revision emits 16 FunctionDocuments and all 16 remain portable; the game lifecycle is not executed because its EngineApi host implementation is outside this benchmark.


A separate source-derived application slice is now tracked at `sources/ogm62-brick-breaker-paddle-raw-velocity.ts`. It extracts only the pure `direction * 8.0` calculation from the pinned `BrickBreakerGame.updatePaddle` implementation (`rust-brick-breaker/scripts/game.ts`, line 290). The TypeScript frontend and `ogma-cranelift-candidate::assess_function` must accept this leaf as a bounded F64 function and Cranelift must emit its object. The Linux OGM-94 hybrid packaging smoke embeds the leaf alongside the original branch fixture, requires a `brickBreakerPaddleRawVelocity` `native_aot` manifest entry, calls it with six representative signed/fractional/zero inputs, relocates the bundle, and checks actual native-entry invocation by the Rust host. The gamepad/input resolution, boundary checks, entity lookup and `EngineApi.physics.setLinearVelocity` remain portable. This is one extracted numeric leaf, not whole-game native execution; the pinned 16-function inventory above remains 0/16 native-eligible and the production backend/target decision remains NO-GO.

The consumer's operation histogram and function inventory are embedded in the OGM-30 machine-readable report. The benchmark now validates the audit result before writing its report: failure at TypeScript parsing, Core IR compilation, OGMB emission, or interpreter loading fails the OGM-30 run. The test also rejects any accidental native promotion or a changed/incomplete 16-function inventory.

The SIMD experiment is an explicit `--simd-probe` opt-in. The OGM-30 benchmark CI job supplies that flag and uploads the generated object/shared-library/assembly files under its artifact directory. The OGM-31 differential proof intentionally omits the flag: a vector-kernel microbenchmark is not part of that semantic proof and must not make the OGM-31 path execute SIMD-specific Cranelift operations. Without the flag, the report records `simd_vectorization_probe.status = "not_requested"`.

The OGM-62 report is separate from the OGM-30 M0 fixture metrics. It records the production source pipeline boundary, source hash and production interpreter oracle. The loop-shaped source profile separately reports generic backend-lowerer feasibility and the shared application-candidate admission result: a loop may be measurable as experimental backend code while remaining ineligible for the current application compiler because that compiler does not emit in-loop safepoint polls. Brick Breaker eligibility uses that same application admission API, not the broader lowerer alone. It does not change the OGM-31 semantic observation map; that map remains byte-for-byte compatible with the portable interpreter baseline.

The source workload also includes a thin JavaScript wrapper that calls the generated native branch through a real ogma-embedding host Function. A separate ogma-production-runtime-probe binary links the production ogma-embedding crate but not the M0 OGM-19 mock proof crate; it receives the same backend shared library and compiler-produced OGMB artifacts as the main benchmark. It runs as a child process because both libraries export canonical C ABI v1 symbol names. It loads them into a production Engine / Runtime / Context; the direct branch is executed by the production interpreter and the wrapper dispatches to the backend function through Context::register_c_host_function; the registered host Function is passed to the compiler-produced wrapper as an explicit argument, not resolved through an ambient global. The callback creates its return Number through ogma_context_create_number and forces a collection with ogma_context_collect_unrooted before returning the callback-scoped handle. The benchmark records 101 paired/interleaved timing samples for the whole Context::execute routes. The OGM-30 workflow builds the probe binary before the benchmark and stores its JSON under the per-backend production_runtime_integration report field; any failed module load, callback call, result equality, forced collection, or callback count makes the OGM-30 run fail.

This is intentionally a feasibility probe, not a production AOT execution pipeline: only one exact-profile no-argument Number/F64 branch is emitted, native code is entered through a JavaScript wrapper/host callback, and compiler-inserted native frame roots/stack maps, direct Runtime dispatch, general Core IR lowering and object/link orchestration remain outside this scope. The native and interpreter timing scopes are not equivalent at the call boundary (the native route includes the wrapper and C host dispatch), so they are reported independently and are not used as a backend winner threshold. The machine-readable per-backend report stores this independently as `production_runtime_integration`; the benchmark fails closed if source-module loading, callback dispatch, result equivalence, forced collection or callback accounting fails.

### Latest PIC-corrected production Runtime/ABI feasibility probe

The OGM-30 job builds ogma-production-runtime-probe as a separate executable because the M0 mock proof crate and production ogma-embedding export identical canonical ABI C symbols. The child process loads the backend library and the compiler-produced OGMB module into production Engine -> Runtime -> Context. A JavaScript wrapper receives the registered host Function explicitly; the callback invokes the native function pointer, creates the Number with ogma_context_create_number, forces ogma_context_collect_unrooted and returns the callback-scoped handle.

Both candidates return 11.0, matching the production interpreter, and record 104,001 callbacks / forced collections per backend. The PIC-corrected run is workflow 48757105392; OGM-30 artifact 16507504360 contains both optimizer reports and process RSS data.

| Goal / route, ns per call | Cranelift p50 / p95 / p99 | LLVM p50 / p95 / p99 |
|---|---:|---:|
| Throughput interpreter | 1,747.764 / 1,813.762 / 1,865.819 | 1,715.618 / 1,787.527 / 1,828.243 |
| Throughput native via wrapper / ABI | 8,720.954 / 8,954.306 / 8,978.821 | 8,701.934 / 8,907.686 / 8,951.922 |
| Size interpreter | 1,741.580 / 1,847.733 / 1,879.408 | 1,724.979 / 1,800.323 / 1,906.996 |
| Size native via wrapper / ABI | 8,777.164 / 8,995.439 / 9,016.140 | 8,660.317 / 8,921.147 / 8,945.790 |

These measurements cover whole Context::execute. The interpreter route is a direct call; the native route includes the JavaScript wrapper and production C host dispatch. They are not equivalent call boundaries or an AOT speed comparison. The probe covers one no-argument Number/F64 profile and forces a production collection in each callback. It does not prove direct native Runtime dispatch, general Core IR lowering, compiler-generated native roots/stack maps or native frame lifecycle.

## OGM-62 throughput and size optimization profiles

CI runs the same bounded corpus under two representative Release optimization goals:

| Goal | Cranelift | LLVM |
|---|---|---|
| Throughput | opt_level=speed | OptimizationLevel::Default |
| Size | opt_level=speed_and_size | OptimizationLevel::Less |

Both candidates now emit position-independent objects: Cranelift uses is_pic=true and LLVM uses RelocMode::PIC. These are goal-equivalent mappings rather than identical backend flags. Compile/link samples use alternating AB/BA order, with 3 warmups and 101 measured samples per backend. The full raw arrays, paired statistics, report metadata and source revision are stored in the OGM-30 artifact.

| Goal / metric | Cranelift | LLVM 18 |
|---|---:|---:|
| Throughput compile p50 | 570,731 ns | 5,008,998 ns |
| Throughput link p50 | 44,103,643 ns | 44,179,233 ns |
| Size compile p50 | 575,175 ns | 5,009,720 ns |
| Size link p50 | 42,745,247 ns | 42,694,392 ns |
| Object size, both goals | 3,032 B | 3,368 B |
| Linked library size, both goals | 26,536 B | 26,624 B |

Paired compile/link means, sample standard deviations and 95% confidence intervals are in the machine-readable OGM-62 evidence summary. Both compile intervals favour Cranelift for these exact-profile adapters; both link intervals include zero. The size goal did not change emitted object/shared-library sizes for either candidate on this corpus.

### Isolated compiler and Runtime peak RSS

The CI job wraps each compile-only backend process with GNU time -v, separately for Cranelift/LLVM Ã— throughput/size. These values include the benchmark process image, startup and Core IR corpus loading; they are not incremental backend-only memory consumption.

| Process peak RSS | Throughput CRL | Throughput LLVM | Size CRL | Size LLVM |
|---|---:|---:|---:|---:|
| Compiler benchmark process | 78,304 KiB | 78,368 KiB | 78,324 KiB | 78,368 KiB |
| Production Runtime probe child | 4,916 KiB | 4,856 KiB | 4,848 KiB | 4,856 KiB |

The installed LLVM/Clang packages total 446,670 KiB (~436.2 MiB) on this runner. This is build-machine toolchain footprint, not an end-user deployment package.

## OGM-62 SIMD/vectorization feasibility probe

The throughput job runs a separate C microkernel, dst[i] = a[i] * scale + b[i], under a disjoint-buffer caller contract. It is not canonical Core IR, JavaScript or TypedArray semantics. Clang 18 reports LLVM auto-vectorization width 8 and interleave count 4. Cranelift automatic vectorization is not evaluated in this microkernel; the explicit vector path uses F64X2 (two lanes).

| Variant | Vector width | p50 ns/element | p95 | p99 | Bandwidth |
|---|---:|---:|---:|---:|---:|
| LLVM auto | 4 Ã— f64 / 256 bit | 0.25486 | 0.25879 | 0.26118 | 94.17 GB/s |
| LLVM scalar | Scalar | 0.38665 | 0.39003 | 0.39531 | 62.07 GB/s |
| Cranelift explicit F64X2 | 2 Ã— f64 / 128 bit | 0.29160 | 0.29474 | 0.29649 | 82.31 GB/s |
| Cranelift scalar CLIF | Scalar | 0.52930 | 0.53287 | 0.53325 | 45.34 GB/s |

Exact f64-bit checks pass for all four variants over lengths 0, 1, 2, 3, 4, 5, 7, 15, 16, 17 and 257. Machine-code inspection confirms packed vmulpd/vaddpd in LLVM auto and Cranelift explicit F64X2 output; scalar variants contain no packed FP instructions. LLVM has scalar tails. Buffers are disjoint by contract and no runtime alias guards are emitted. Widths differ, Cranelift auto-vectorization is not assessed, and only x86-64 ran. This does not meet the production Core IR/JavaScript SIMD gate.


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

The OGM-30 CI workflow also builds the production Runtime probe, measures its child-process RSS per backend/profile, validates both JSON profile reports and all resource reports, and uploads raw arrays, time-v logs, objects, libraries, SIMD assembly and the resolved Cargo.lock. Compile/link samples are interleaved AB/BA. Runtime fixture distributions stay inside each backend's initialized OGM-19 proof Runtime and are measured serially; the separate production interpreter/native probe interleaves those two routes within each candidate process.

Peak compiler RSS includes benchmark process startup and Core IR corpus loading. Peak production Runtime RSS includes the isolated ogma-production-runtime-probe child. Neither metric is an incremental backend-only allocation measurement or a whole-consumer/game memory profile. Target lookup remains distinct from target object emission, relocation, linking and execution evidence.

## Committed evidence

The raw machine-readable M0 report is committed as results/ogm30-report.json.gz (gzip-compressed JSON, including its historical fixture samples). The current OGM-62 data is retained in the latest workflow artifacts:

- OGM-30 throughput/size reports and raw arrays: artifact 16507504360, run 48757105392.
- OGM-31 same-Core-IR proof: artifact 16506158599, run 48757105392.
- results/ogm62-raw-samples.json.gz remains historical (source revision 3f9c58e / run 48498285503).
- results/ogm30-Cargo.lock.gz remains a historical lock archive; the exact lock SHA-256 for the current run is recorded in the evidence manifest and the raw Cargo.lock is in artifact 16507504360.

## Decision policy

The M0 decision record records historical candidate-screening evidence. OGM-62 now executes a bounded production Engine/Runtime/Context callback and collector feasibility probe, but it does not implement a general production native compiler or direct Runtime-native dispatch. The OGM-62 decision is an explicit NO-GO; neither Cranelift nor LLVM is selected for production.

## OGM-62 latest decision snapshot

The latest PIC-corrected measured source revision is 866bfb74fb2f112830a0b10b45ef00cc40402253, verified by workflow 48757105392. Both optimizer goals, paired compile/link measurements and per-process RSS probes passed. Compile p50 is approximately 8.6Ã— lower for Cranelift on this bounded adapter corpus; link confidence intervals include zero. Runtime fixture results are mixed, and the size goal did not change object/shared-library sizes. The separate C SIMD microkernel uses different vector widths and is not production Core IR or TypedArray evidence.

The outcome remains NO-GO. General source/Core IR lowering, direct native Runtime dispatch, native GC roots/stack maps, full consumer execution, production SIMD semantics and non-x86 target evidence remain open. No production backend crate or dependency has been added.

---

The OGM-63 general Core IR lowering implementation, both candidate adapters, interpreter-oracle verification and explicit fallback boundary are documented in [ogm63-native-lowering.md](ogm63-native-lowering.md).

## OGM-64 â€” Native object manifest and direct Rust-host linking proof

The OGM-64 proof extends the OGM-63 candidate adapters without choosing a production
backend or adding either candidate to the production Cargo workspace. Both Cranelift
0.137.2 and LLVM 18 emit a target-native relocatable object from the same verified
Core IR branch fixture.

The proof creates a separate `.o` object and `.ogma-manifest` JSON sidecar for each
candidate. Before invoking the linker, it parses the emitted object and validates
the object format, architecture, pointer width, endianness, sections, exported
entry symbol, relocation targets, undefined symbol inventory, C calling convention,
entry signature, Runtime ABI version, object size and CRC32 content fingerprint.
The CRC32 is an integrity/reproducibility fingerprint, not an authenticity signature.
A second emission must be byte-identical for the same source, target and toolchain.

The selected leaf-function fixture may have an empty relocation table because it
does not reference external functions or data. The manifest still inventories and
checks every relocation present. A separate compiler-generated C object fixture
exercises non-empty relocation parsing and records its undefined external symbol,
so the inventory implementation is tested on both empty and populated relocation
sets.

The runner invokes `cargo rustc` for a separate Cargo-managed Rust host target,
passing the emitted object as a direct linker argument. Cargo supplies the pinned
standalone dependency graph, the exact `ogma-embedding` metadata and its transitive
crate search paths to rustc. The linked executable creates a real
`Engine -> Runtime -> Context` and calls the emitted native symbol
twice through its declared `extern "C" fn(f64, f64) -> f64` signature. The narrow
numeric profile has no external native helper symbols, so its manifest records an
empty required-symbol set; the host still links and validates the actual Ogma
Runtime ABI.

Run on Ubuntu 24.04 with Rust 1.100.0 and LLVM 18:

```sh
sudo apt-get install llvm-18-dev clang-18 build-essential binutils
LLVM_SYS_181_PREFIX=/usr/lib/llvm-18 \
  cargo fmt --manifest-path benchmarks/backend-codegen/Cargo.toml -- --check
LLVM_SYS_181_PREFIX=/usr/lib/llvm-18 \
  cargo clippy --manifest-path benchmarks/backend-codegen/Cargo.toml --all-targets --all-features --locked -- -D warnings
LLVM_SYS_181_PREFIX=/usr/lib/llvm-18 \
  cargo test --manifest-path benchmarks/backend-codegen/Cargo.toml --all-features --locked
LLVM_SYS_181_PREFIX=/usr/lib/llvm-18 \
  cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --locked --release \
    --bin ogma-ogm64-native-object-link -- \
    --output-dir /tmp/ogm64-native-object-link --revision "$(git rev-parse HEAD)"
```

Current verified target scope is the CI host target `x86_64-unknown-linux-gnu`.
This is a proof target only, not a product support declaration. OGM-62 left the
initial product target matrix and production backend selection at NO-GO; no
cross-target or ARM64 support is inferred by this host-native result. The OGM-64
CI artifact retains both objects, manifests, linked Rust host executables and the
machine-readable report. The production interpreter-only dependency graph remains
unchanged; its existing Fast-CI dependency boundary checks continue to run.


## OGM-52 ? Static named-property write proof

The OGM-52 extension to the OGM-65/66/67/68 linked Runtime proof admits one
verified Core IR js.set_property profile: a static UTF-8 key, a proven
ObjectRef/ArrayRef/FunctionRef receiver and a boxed assigned value. The
generated Cranelift and LLVM candidates call the additive ABI 1.6
ogma_context_set_property helper; mutation remains owned by the shared
Runtime and no managed object layout is exposed to native code.

The five-safepoint OGMGC01 plan uses three frame slots: receiver, assigned
value and assignment result. The entry and pre-operation maps keep both input
values live; post-operation and return maps keep the assigned value live in
its distinct result slot. The linked Rust host compares portable and native
execution under forced collection and checks invalid UTF-8/oversized keys,
primitive receivers, stale assigned-value handles and frame cleanup.
Dynamic/computed writes and unsupported object semantics remain portable.
The proof remains host-only on x86_64-unknown-linux-gnu; it does not change
the OGM-62 NO-GO production-backend decision or establish product target
support.
