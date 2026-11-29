# Rust exports to TypeScript declarations and host modules

**Status:** OGM-56 production embedding contract
**Implementation:** `ogma-bindgen` export descriptors and `ogma-embedding::Context`

## Source of truth

The `OgmaExport` derive and `ogma_export` attribute emit versioned metadata. For supported free functions and receiver-less associated functions, `ogma_export` also emits a hidden `__OGMA_BINDING_<function>()` factory. The factory binds the actual Rust function pointer to a checked adapter; consumers do not write a parallel callback closure or repeat the function signature.

A consumer groups descriptors into one static `ExportModuleDescriptor`. The same descriptor table is passed to `Context::register_export_module` and drives `Context::generate_typescript_declarations`. Every function descriptor must have exactly one generated binding. Missing, duplicate, unrelated or signature-incompatible bindings fail before registration.

Registration is transactional: if a host function cannot be registered, all slots created by that attempt are unregistered before the error is returned. Module capabilities are ORed with each function's capability mask and enforced by the existing `HostFunctionRegistry`. Removing a slot also removes the function from generated declarations.

## Automatic adapter profile

OGM-56 generates checked adapters for synchronous, safe, non-generic free functions and receiver-less associated functions using:

- `bool`;
- `i8..i32` and `u8..u32`;
- `f32` and `f64`;
- owned `String`;
- `Option<T>` over one supported scalar/String leaf;
- `Result<T, E>` as a function result, where `T` is unit, a supported scalar/String leaf or supported `Option<T>`, and `E` is a supported scalar/String leaf;
- unit return.

Automatic adapters accept at most 16 parameters and validate exact arity (including rejecting extra arguments to zero-parameter functions). Numeric input is checked without JavaScript coercion: booleans and strings are not converted to numbers, integers must be finite and integral, and integer ranges are validated before conversion. `f32` rejects finite values that overflow to infinity. `String` borrows the managed UTF-16 code units and copies once into a Rust `String`; unpaired surrogates are rejected rather than silently replaced.

| Rust type | TypeScript declaration | Runtime behavior |
| --- | --- | --- |
| `bool` | `boolean` | Boolean tag only |
| `i8..i32`, `u8..u32` | `number` | Checked integral Number conversion |
| `i64`, `u64` | unsupported | Rejected until BigInt exists |
| `f32`, `f64` | `number` | Number only; finite f64-to-f32 overflow rejected |
| owned `String` | `string` | UTF-16 decoded; unpaired surrogates rejected |
| `Option<T>` | `T \| undefined` | `undefined` is None; `null` is not treated as None |
| `Result<T, E>` return | `T` with JSDoc `@throws {E | string}` | Ok returns T; Err and checked adapter failures complete as JavaScript throw |
| unit return | `void` | JavaScript `undefined` |

`Result<T, E>` is deliberately **not** represented as an `OgmaResult` object. The current Runtime has no generic object builder or checked struct/enum conversion path, so advertising an object union would be a false contract. The adapter maps `Err(E)` to `HostCallCompletion::Throw`; checked argument-conversion failures and wrong argument counts also throw a JavaScript string. Declaration output records both paths in `@throws` (for example, `@throws {E | string}`). The lower-level `Context::register_export` callback API remains available for hand-written host integrations, but it does not populate the generated module catalogue or claim a typed conversion contract.

The macro rejects unsupported adapter signatures at compile time. The runtime registration path independently compares the adapter's canonical Rust signature to the generated descriptor. An arbitrary callback can no longer claim a descriptor for a different Rust signature.

## Metadata-only type descriptions and deferred mappings

`OgmaExport` can describe public struct/enum fields for declaration output, but that alone does not make those objects passable through a host call. Instance methods with `&self`/`&mut self`, struct/enum argument/result conversion, object handles, borrows and ownership transfer are not automatically registered by OGM-56. Receiver-bearing function descriptors are rejected during module registration until the object/handle contract exists.

`i64`/`u64`, borrowed `&str` adapter arguments, aliases, collections, arbitrary references, generic/async functions and unsupported Rust types are rejected for automatic adapters. Metadata-only types that have no sound TypeScript/runtime mapping fail declaration preflight with an explicit error rather than being widened to `any`.

This is the intentional OGM-56/OGM-57 boundary: OGM-56 owns generation of callable adapter factories and the currently supported primitive/String profile; OGM-57 owns the broader Rust↔JS conversions, object handles, scoped/persistent lifetime rules, reentrancy and ownership semantics.

## Registration example

The public API is built from the generated descriptor and factory:

```rust
#[ogma_export(name = "math.add")]
pub fn add(left: f64, right: f64) -> f64 {
    left + right
}

static GAME_FUNCTIONS: &[&ExportFunctionDescriptor] = &[
    &__OGMA_EXPORT_add,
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
    types: &[],
};

let slots = context.register_export_module(
    &GAME_MODULE,
    vec![__OGMA_BINDING_add()],
)?;
let declarations = context.generate_typescript_declarations()?;
```

A consumer fixture is provided at `crates/ogma-embedding/tests/fixtures/ogma-game-consumer.ts`; its deterministic declaration output is snapshotted in `ogma-game.d.ts`. The embedding integration suite exercises generated factories through the actual Interpreter, including normal results, Option/undefined, Result-to-throw, bad input type and wrong arity.

## Determinism and compatibility

Function/type paths use dot-separated export names. Output ordering is deterministic by module specifier, type/function name, field name and enum variant name. Unchanged registered metadata produces byte-identical output. Module version and descriptor metadata can be used as incremental-generation cache inputs.

The nested type-argument descriptor shape advances export metadata schema to **1.1**; the Runtime ABI remains **1.0**. Consumers must compile matching `ogma-bindgen` and `ogma-embedding` versions together. Unsupported/newer metadata schema versions and incompatible Runtime ABIs fail closed.

## Verification

The focused suites are `cargo test -p ogma-embedding --test export_metadata --locked` and `cargo test -p ogma-embedding --test consumer_smoke --locked`. Fast CI also runs workspace formatting, Clippy/tests and the Rust export macro compile fixtures. Full Test262 and broad runtime conformance are promotion-lane checks, not feature-PR checks.
