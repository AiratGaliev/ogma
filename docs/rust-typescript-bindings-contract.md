# Rust exports to TypeScript declarations and host modules

**Status:** OGM-57 checked mapping and lifetime contract
**Implementation:** `ogma-bindgen`, `ogma-embedding::Context` and the existing Runtime host-call boundary

## Source of truth

The `OgmaExport` derive and `ogma_export` attribute emit versioned descriptors. For supported free functions and receiver-less associated functions, `ogma_export` also emits a hidden `__OGMA_BINDING_<function>()` factory. The factory binds the actual Rust function pointer to a checked adapter; consumers do not write a parallel callback closure or repeat the function signature.

A consumer groups descriptors into one static `ExportModuleDescriptor`. The same descriptor table is passed to `Context::register_export_module` and drives `Context::generate_typescript_declarations`. Every function descriptor must have exactly one generated binding. Missing, duplicate, unrelated or signature-incompatible bindings fail before registration.

Registration is transactional: if a host function cannot be registered, all slots created by that attempt are unregistered before the error is returned. Module capabilities are ORed with each function's capability mask and enforced by the existing `HostFunctionRegistry`. Removing a slot also removes the function from generated declarations.

## Automatic value-mapping profile

Generated adapters support synchronous, safe, non-generic free functions and receiver-less associated functions with:

- `bool`, `i8..i64` and `u8..u64`;
- `f32` and `f64`;
- owned `String`;
- public, non-generic structs/enums deriving `OgmaExport`;
- recursive `Option<T>` and `Result<T, E>` shapes over supported mapped values (subject to the restrictions below);
- unit return and unit values inside `Result`.

Automatic adapters accept at most 16 parameters and validate exact arity. No JavaScript coercion is performed. Booleans, strings, null and objects are not coerced into numbers. Integer inputs must be finite, integral and within the target mapping's range. `f32` rejects finite values that overflow to infinity.

| Rust type | TypeScript declaration | Runtime behavior |
| --- | --- | --- |
| `bool` | `boolean` | Boolean tag only |
| `i8..i32`, `u8..u32` | `number` | Checked integral Number conversion and Rust range validation |
| `i64`, `u64` | `number` | Checked exact JavaScript safe-integer subset: [-9007199254740991, 9007199254740991]; values outside it are rejected in both directions |
| `f32`, `f64` | `number` | Number only; finite f64-to-f32 overflow rejected |
| owned `String` | `string` | UTF-16 decoded and copied into Rust-owned UTF-8; unpaired surrogates are rejected |
| `OgmaExport` struct | exported TypeScript interface | Own data properties copied recursively to/from a fresh ordinary JS object |
| `OgmaExport` enum | discriminated TypeScript union | Own `__ogma_variant` string selects the Rust variant; fields are copied recursively |
| `Option<T>` | `T \| undefined` | Only `undefined` is None; `null` is not collapsed into None |
| `Result<T, E>` as a record field/input | discriminated `{ __ogma_result: "ok"; value: T } \| { __ogma_result: "err"; error: E }` | Both branches are copied as an ordinary object |
| `Result<T, E>` as a function result | `T` with JSDoc `@throws {E \| string}` | Ok returns T; Err and checked adapter failures complete as JavaScript throw |
| unit return | `void` | JavaScript `undefined` |

The `i64`/`u64` mapping deliberately does **not** claim the full Rust integer domain. The current Runtime exposes JavaScript Number, not BigInt. Therefore only values in the exact safe-integer range are accepted. TypeScript represents this as `number`; the Rust adapter enforces the narrower domain at runtime. This avoids silent precision loss.

A derived struct maps to an ordinary object with its public field names as own data properties. Tuple fields use their zero-based decimal indices. The conversion copies owned Rust values and JavaScript values; it never exposes Rust layout, an address, a borrowed Rust reference or a reference-counted Rust object to JavaScript. A derived enum maps to an ordinary object with a string `__ogma_variant` discriminator and its variant fields. Unit, tuple and named variants are supported; `__ogma_variant` is reserved and cannot be used as a named variant field. Unknown discriminants, missing/wrongly typed fields and incompatible values throw a JavaScript TypeError.

Record conversion reads **own data properties only**. It does not consult prototypes or invoke accessors. Extra JavaScript properties are ignored. New objects are created for Rust-to-JavaScript conversion and populated with own enumerable, writable, configurable data properties. This keeps conversion deterministic and avoids invoking user-controlled getters/setters while Rust values are being borrowed.

`Option<T>` uses `undefined` for None and preserves `null` as a distinct, invalid value unless the mapped inner type explicitly supports it. Nested Option is rejected because it would collapse Rust states. For record fields and input arguments, `Result<T, E>` is an ordinary discriminated object. For a function's outermost return type, it retains host-call semantics: Ok becomes a normal completion and Err becomes a JavaScript throw. Checked argument conversion failures and wrong argument counts also throw.

The generated macro rejects unsupported signatures at compile time. Runtime registration independently compares the adapter's canonical Rust signature to the generated descriptor. An arbitrary callback cannot claim a descriptor for a different Rust signature. Compile-time failures use syn::Error with the original Rust token spans, so rustc attributes binding diagnostics to their Rust declarations rather than to an unrelated JavaScript call site.

## Opaque handles and lifetime rules

The Runtime's existing `HostHandle` is the sole identity token for a managed JavaScript value. It carries a heap identity, slot index and generation; it exposes neither `Value` bits nor a heap pointer. The typed wrappers `PersistentObjectHandle` and `PersistentFunctionHandle` restrict the allowed value category while retaining those existing checks.

- Persistent handles are bound to the owning Runtime and thread. They are `!Send` and `!Sync`; attempting to resolve one through another Runtime fails with `WrongHeap`.
- A handle is a tracing-GC root until released. `Context::release_object` and `Context::release_function` deterministically invalidate the generation. Every copied token then fails with `StaleHostHandle`. Dropping an unused token does not silently release the root; ownership is explicit.
- A resolved `Value` is transient. Retain it again before a later allocation/collection if it must survive independently of other roots.
- Persistent roots are not tied to a JavaScript finalizer and are not released by GC. The embedding must call the matching release API.
- The typed wrappers do not change the underlying Runtime ABI or publish internal object/function pointers.

`HostCallContext::with_scoped_value` creates a temporary root and lends a `ScopedHostValue` only to a synchronous closure. The wrapper offers checked primitive reads, a UTF-16 callback and nested own-property borrows, but no Runtime/Context reference, allocation, GC, nested execution or callback invocation. Child property borrows receive their own nested root. All scoped roots are released on normal return, error or Rust unwind. The wrapper cannot be returned from the closure because its borrow lifetime is scoped to that call. This is the supported path for reading a managed value while a Rust slice/reference is live; JavaScript reentrancy is unavailable through that borrow.

No mutex is held across a JavaScript call. Runtime/Context and all persistent handles remain owner-thread-only. The separate async Rust task bridge, cross-thread scheduler payloads and transferable command queues are not introduced here; those belong to OGM-58 and its scheduler contract.

A synchronous host callback entered by a VM instruction can read HostCallContext::call_site() to obtain an immutable InstructionLocation, including original source provenance and its source-file descriptor (SourceId, normalized path, language and optional digest). A completion context or callback outside active JavaScript execution returns None. This does not expose VM frames or heap internals and does not change the Runtime ABI.

## Errors, exceptions and panics

A checked type/shape conversion failure is returned as `HostError::Throw` with the Runtime's `TypeError: ` string prefix. Numeric values outside the supported integer or `f32` range use the matching `RangeError: ` prefix. These are string throw-payloads, matching the current Runtime convention; they are not yet ECMAScript `Error` instances. A user Rust function returning `Result<T, E>` preserves the established completion mapping: `Ok(T)` is normal and `Err(E)` is Throw. Heap/Runtime faults remain Runtime host errors rather than being silently coerced.

The host callback boundary already catches Rust panics before they can unwind through the interpreter/ABI. A panic is represented by the documented `HostError::Panicked` failure path. New adapters use that same boundary; they do not install a second panic handler or allow unwind across C/host ABI boundaries. Scoped-root Drop guards release their roots during unwinding.

## Deliberate exclusions

- Exported instance methods with `&self`/`&mut self` still produce metadata but are not registered as callable JS methods. This task does not add Rust object proxies or a second host-object registry.
- Borrowed Rust return values, `&str` adapter arguments, arbitrary references, raw pointers, generics, aliases, collections and arbitrary user coercions are not supported.
- BigInt and the full 64-bit integer range are not supported until a Runtime BigInt value exists.
- Async exports, cross-thread task scheduling and Promise/host scheduler integration remain in OGM-58.
- Reentrant execution does not alter the Rust value-mapping contract or shared object model.

## Determinism and compatibility

The export-metadata schema remains **1.2** (EXPORT_METADATA_ABI_MAJOR = 1,
EXPORT_METADATA_ABI_MINOR = 2). The Runtime embedding ABI is **1.4**
(ABI_VERSION = 1, ABI_MINOR = 4). ABI 1.2 added the optional reentrant
execution-call feature and a separate fixed-layout completion record. ABI 1.3
adds the optional shared native execution polling feature and its C helper.
ABI 1.4 adds the optional FEATURE_NATIVE_DEBUGGER_POLLS capability and the
ogma_native_frame_debug_poll helper for Debug/Development builds or explicit
debugger feature builds. The new helper does not change existing ABI record
layouts or the semantics of ogma_native_frame_poll. Consumers negotiate
optional feature bits explicitly; consumers that require only ABI 1.3 or
earlier remain compatible.

Registration requires an exact metadata and Runtime ABI major version and rejects
a descriptor whose minor version is newer than the consumer. Older minor
versions within the same major are accepted only through the fields and value
kinds that the current validator understands; unsupported value kinds and
incompatible descriptors fail closed before registration side effects.

Generated export IDs use deterministic FNV-1a over the canonical export symbol
or signature unless the consumer supplies an explicit non-zero ID. TypeScript
declaration output is sorted by module specifier, exported type/function name,
field name and enum variant name. Repeating generation from the same validated
descriptor set produces byte-identical output. The descriptor table is the
single source for both registration and declarations, so registration changes
cannot silently diverge from the generated TypeScript surface.

## Registration example

The public API is built from generated descriptors and factories:

```rust
#[derive(OgmaExport)]
pub struct Vec2 {
    pub x: f64,
    pub y: f64,
}

#[ogma_export(name = "math.add")]
pub fn add(left: f64, right: f64) -> f64 {
    left + right
}

static GAME_FUNCTIONS: &[&ExportFunctionDescriptor] = &[
    &__OGMA_EXPORT_add,
];
static GAME_TYPES: &[&ExportTypeDescriptor] = &[
    &__OGMA_EXPORT_TYPE_Vec2,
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
    vec![__OGMA_BINDING_add()],
)?;
let declarations = context.generate_typescript_declarations()?;
```

