# Hybrid artifact manifest contract

**Status:** OGM-68 implementation contract, schema version `1.2.0` (Native Provider plan extension). Native backend selection remains experimental; this manifest is not a production-backend decision or a packaged-application format.

## Ownership and boundaries

`ogma-hybrid-artifacts` owns the deterministic build-time contract for one hybrid candidate. It consumes already-produced OGMB artifacts, target-specific object bytes, function-level lowering decisions, the selected host/Node module graph and the public Runtime ABI feature identifiers.

It does not own source compilation, native lowering, object emission, package resolution, Provider resolution, linking, application packaging or Runtime dispatch. Those remain with their existing owners and with OGM-94 where application packaging is concerned. The crate has no Cranelift/LLVM dependency. The backend codegen benchmark is only an evidence producer/consumer for this contract.

The portable interpreter path remains independent of this crate. The crate depends on the public embedding facade only to reuse the canonical Runtime ABI feature constants; it does not add a dependency from Runtime, bytecode or Interpreter back into the toolchain.

## Manifest identity and compatibility

The serialized JSON envelope uses:

- `format = "ogma.hybrid-artifacts"`;
- `version = "1.2.0"`;
- `core_ir_contract = "1.0.0"`;
- `ogmb_format_version = "1.0"`;
- a full Git revision for the compiler and a separate full Git revision for the required Runtime;
- the selected candidate backend/toolchain, when present;
- Runtime ABI major/minimum minor/patch and required feature bits;
- target facts and explicit support status;
- native object and host-module entry inventories;
- verified portable artifacts and the module/function execution-path records.

The manifest serializer uses deterministic struct-field order, sorted maps/sets and canonical record ordering. The loader rejects non-canonical JSON rather than normalizing potentially ambiguous external bytes.

## Execution selection

Every function has exactly one primary path and exactly one retained portable OGMB artifact:

- `native_aot` requires a matching relocatable native object and an externally visible text/function symbol in its inventory, non-empty calling convention and versioned signature, and `portable_on_guard_failure`.
- `portable_interpreter` must name the same artifact as its portable fallback and use `portable_only`.

Selection is deterministic. `Auto` chooses native only when a native candidate exists, no lowerer ineligibility diagnostics exist, and non-zero profitability evidence proves that expected invocations strictly exceed the compile break-even threshold, leaving positive net savings after the one-time compilation cost. Exact cost parity is not profitable; missing or insufficient evidence stays portable. `ForceInterpreter` selects the portable path. `ForceNativeCandidate` is diagnostic-only: it can bypass the profitability threshold, but it cannot override semantic lowering ineligibility, missing objects/symbols, ABI metadata, or an interpreter-only module profile.

Reasons are stable contract values and are validated against the selected path and accompanying diagnostics/evidence. A manifest cannot claim that a native path was profitable without positive measured break-even evidence, or report a portable fallback reason inconsistent with the evidence used by the selector.

Function IDs are module-local. The manifest therefore identifies a function by `(module_id, function_id)`, and globally scopes portable artifact IDs. A fallback must belong to the same module/function pair as its selection record.

## Module graph and feature stripping

The module catalogue is supplied by the upstream resolver; this contract does not create another registry. The manifest persists explicit application roots (configured roots plus application-level runtime/native import targets), runtime imports and native references. Roots are closed transitively over declared module dependencies; every retained module must be reachable from a root, every application-level import must remain a root, and each module-level import must be backed by its source module's declared dependency edge. Unreferenced catalogue entries are recorded as stripped.

Runtime imports and native-module references are canonicalized by `(from, specifier)`; repeated edges are merged and their imported export names are unioned. The reserved `application` source sentinel identifies application-level references and cannot be used as a retained host-module specifier. Every referenced export must exist. Every retained module's feature, host-capability and `native.*` service requirements are checked independently against the enabled features, granted host permissions and available native services. Host capability IDs follow the canonical permission grammar (non-empty, no whitespace/NUL, outside `native.*`); native service IDs follow the canonical non-empty `native.*` grammar (no whitespace/NUL). The two namespaces are validated independently.

Node compatibility entries are constructed from the canonical `ogma-node-compat` builtin registry. Their recorded profile version, Node reference release, selected exports, stable owner identifiers, exact supported/partial status, adapter availability, capabilities and native requirements are checked against the canonical registry before acceptance. A manifest cannot relabel a deferred or unavailable export as supported. Deferred, unavailable or unimplemented exports fail closed. The manifest does not infer that importing a `node:*` specifier grants a capability.

A native module entry additionally binds a retained module export and a declared native import edge to an exact object ID, externally visible text/function symbol, calling convention and signature. This describes the host/native entry contract; it does not itself perform linking or register a module in Runtime.

Manifest v1.2.0 may include a Native Provider build-plan snapshot composed by `ogma-hybrid-artifacts`. The plan is resolved upstream by the existing Host Integration/Provider registry, and this crate validates the exact root/transitive requirement closure, provider mappings, ABI, target and Cargo provenance. Each selected provider is paired with one native library target and its required Cargo features. The manifest validator rejects mappings/providers outside the retained root closure; it does not re-resolve providers or Cargo packages. OGM-94 remains responsible for consuming the validated plan during application linking and packaging.

## Target and ABI policy

Portable-only manifests without a Native Provider plan use the explicit `portable` target marker and contain no native objects or native module entries. When a static Native Provider plan is present but no AOT object has been emitted, the manifest records the concrete Cargo target triple with `support_status = provider-only`; architecture and object format are `not_emitted` because this inventory does not claim an AOT object. The provider plan target must match this persisted target during manifest validation.

The only native AOT object target admitted by this initial evidence contract is `x86_64-unknown-linux-gnu` with 64-bit little-endian ELF objects. Its status is `host-proof-only`, not product support. A `provider-only` target records static Cargo provider selection, not a general native AOT support claim. Under the OGM-62 NO-GO decision, `production_backend_selected` must remain false.

A native manifest must require both canonical Runtime ABI features:

- `FEATURE_NATIVE_ROOT_FRAMES`;
- `FEATURE_NATIVE_EXECUTION_POLLS`.

These constants come from the public embedding ABI, not duplicated numeric literals. Runtime ABI negotiation is still required by the consumer before execution. The presence of these bits or native object metadata is not a sandbox guarantee: native code executes in the host process.

## Artifact integrity

Every artifact path is a safe relative path under the manifest directory. Canonical path resolution rejects symlink/path traversal outside that directory. Paths must not collide. For each OGMB artifact, validation checks exact size, SHA-256 and the existing register-bytecode verifier. For each native object, validation checks exact size, SHA-256, object format, architecture, pointer width, endianness, defined symbols and unresolved symbols against the recorded inventory.

Each function must reference one portable artifact; each native object must be referenced by a selected native function or a declared native module entry. Unreferenced artifacts and native objects are rejected.

## Current proof scope and exclusions

The OGM-68 linked evidence fixture composes the manifest with the existing OGM-65 native GC object, the OGM-66 native-to-interpreter transition object, and OGM-67 native execution-poll object. The linked host validates the manifest and executes the selected portable function fallbacks in one real Engine → Runtime → Context. The dynamic addition fixture checks both string concatenation and numeric addition results; the existing OGM-66 linked proof checks callback, receiver/closure, exception, cancellation and native-root cleanup across the actual native/interpreter transition.

This is a bounded host proof on `x86_64-unknown-linux-gnu`, not a general production per-function native dispatcher, a completed application linker, an app-bundle launch test, a production-backend selection, a Windows/macOS/ARM64 support claim or full interpreter/AOT semantic equivalence. Those concerns remain with their owning tasks, including OGM-69/70/71/81/82/84/94 and OGM-62's explicit backend decision gate.
