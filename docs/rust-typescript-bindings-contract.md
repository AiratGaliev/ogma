# Rust exports to TypeScript declarations and host modules

**Status:** OGM-56 production embedding contract
**Implementation:** `ogma-bindgen` export descriptors and `ogma-embedding::Context`

## Source of truth

The `OgmaExport` derive and `ogma_export` attribute remain the compile-time source of Rust export metadata. A consumer groups generated function descriptors and exported type descriptors into one static `ExportModuleDescriptor`. That same table is passed to `Context::register_export_module` and is the source for `Context::generate_typescript_declarations`.

The module table owns the module specifier, version, module-level capability mask, function descriptor set and exported type set. Every function descriptor must have exactly one callback binding. Missing, duplicate or unrelated bindings fail before registration. Module capabilities are ORed with each function's capability mask and continue to be enforced by the existing `HostFunctionRegistry`.

Registration is transactional: if one host function cannot be registered, all slots created by that registration attempt are unregistered before the error is returned. Descriptor validation, ABI checks, duplicate checks and callback-to-descriptor matching happen before publishing the module to the Context catalogue. The catalogue tracks unregistered slots so generated declarations do not continue advertising functions that were removed from the runtime registry.

## TypeScript declaration mappings

The generator emits ambient declarations from validated descriptors. It does not infer types from Rust source strings and never widens unsupported values to `any`.

| Rust export metadata | TypeScript declaration |
| --- | --- |
| `bool` | `boolean` |
| `i8..i32`, `u8..u32` | `number` |
| `i64`, `u64` | rejected until the Runtime implements BigInt and checked conversion |
| `f32`, `f64` | `number` |
| `String`, elided `&str` input | `string` |
| unit result | `void` |
| `Option<T>` | `T | undefined` |
| `Result<T, E>` | `OgmaResult<T, E>`, a discriminated `ok/value` or `ok/error` union; `Result<(), E>` maps success payload to `void` |
| exported struct | `interface` with descriptor fields and receiver methods |
| exported enum | discriminated union using the reserved `__ogma_variant` property; an empty enum maps to `never` |

Nested `Option` and `Result` descriptors retain their argument trees. Only canonical `Option`/`Result` paths and supported primitive/String leaf types are accepted. Aliases, collections, borrowed returns, unsupported references and unknown Rust types fail during macro expansion or descriptor validation. The declaration generator returns a typed error for names and Rust types that cannot safely be represented in the active TypeScript/Runtime profile. In particular, `i64`/`u64` remain available in Rust export metadata but fail module registration with `UnsupportedTypeMapping` until the Runtime BigInt feature and checked conversion contract are implemented; silently emitting `bigint` would advertise a value category the current Runtime cannot represent.

Function/type namespace paths use dot-separated export names. Output ordering is deterministic by module specifier, type/function name, field name and enum variant name. Unchanged registered metadata produces byte-identical output; consumers can use module version and descriptor metadata as a cache input for incremental declaration generation.

## Registration API example

A Rust consumer declares the module table once and supplies explicit callbacks:

```rust
static GAME_FUNCTIONS: &[&ExportFunctionDescriptor] = &[
    &__OGMA_EXPORT_add,
    &__OGMA_EXPORT_parse,
];
static GAME_TYPES: &[&ExportTypeDescriptor] = &[
    &__OGMA_EXPORT_TYPE_Player,
];
static GAME_MODULE: ExportModuleDescriptor = ExportModuleDescriptor {
    metadata_abi_major: EXPORT_METADATA_ABI_MAJOR,
    metadata_abi_minor: EXPORT_METADATA_ABI_MINOR,
    runtime_abi_major: ABI_VERSION,
    runtime_abi_minor: ABI_MINOR,
    specifier: "ogma:game",
    version: "1.0.0",
    required_capabilities: 0,
    functions: GAME_FUNCTIONS,
    types: GAME_TYPES,
};

let slots = context.register_export_module(
    &GAME_MODULE,
    vec![
        ExportFunctionBinding::new(&__OGMA_EXPORT_add, add_callback),
        ExportFunctionBinding::new(&__OGMA_EXPORT_parse, parse_callback),
    ],
)?;
let declarations = context.generate_typescript_declarations()?;
```

A small consumer fixture is provided at `crates/ogma-embedding/tests/fixtures/ogma-game-consumer.ts`; the exact declaration output is snapshotted in `ogma-game.d.ts`. Receiver methods are emitted on their exported interface (or as an intersection on enum unions), not as unrelated namespace functions. Module registration pre-renders the complete declaration surface before publishing host functions, so a missing receiver type or other declaration diagnostic cannot leave a partially usable module. The Rust integration test creates the module using the actual generated descriptors, registers every callback, checks lookup/capabilities and compares the generated declaration byte-for-byte with the snapshot.

The callback ABI intentionally remains `HostCallContext` plus `Value`. This issue does **not** generate typed conversion wrappers or scoped object handles. A host callback that returns Rust `Result<T, E>` must currently encode the declared `OgmaResult` representation itself. OGM-57 owns safe runtime conversion traits, null/undefined conversion, ownership and handle semantics. Keeping that boundary explicit avoids claiming that a declaration generator provides a conversion path not yet implemented in Runtime.

## Metadata compatibility

The nested type-argument descriptor shape advances the export metadata schema to **1.1**; the Runtime ABI remains **1.0**. Consumers must compile the matching `ogma-bindgen` and `ogma-embedding` versions together so generated metadata contains the required argument slices. Unsupported/newer metadata schema versions and incompatible Runtime ABIs fail closed.

## Verification

The focused integration test is `cargo test -p ogma-embedding --test export_metadata --locked`. The repository Fast CI additionally runs formatting, workspace clippy/tests and the repository's pinned verifier/conformance checks on the topic PR. Full browser/runtime acceptance belongs to the integrated `dev → test` promotion candidate, not this feature PR.
