# OGM-69 — Native debug information proof

## Scope

This proof exercises native debug metadata for the already-proven `x86_64-unknown-linux-gnu` host target. It consumes the verified Core IR function from `positive-ssa-branch.json` and compares the existing Cranelift 0.137.2 and LLVM 18 / Inkwell 0.11.0 evidence backends.

It does not select a production backend, add code generation to the interpreter/runtime, claim Windows/macOS/WebAssembly support, or implement DAP. The release profile and production dependency graph remain unchanged.

## Artifact contract

Each backend produces a versioned `ogma.native-debug/1.1.0` manifest. It binds the Core IR function, native ABI and `hybrid-native-release` profile to:

- source revision, compiler/toolchain identity, target and optimization profile;
- exact SHA-256 and size for the native code object, debug object, linked stripped executable and external post-mortem symbols;
- source-file identity/path/language and exact source-file SHA-256;
- source ranges including Core IR UTF-16 positions, DWARF byte columns, stable instruction/terminator identity, lexical binding metadata and inline provenance;
- an explicit capability matrix. A false capability is unsupported, not an empty or fabricated debug record.

Core IR remains the owner of source identities and spans. Backend address mappings are derived only from backend output; source offsets are never estimated from instruction order.

## Backend implementations

### Cranelift

The lowering path assigns stable `SourceLoc` identifiers to user-authored Core IR instructions and terminators. After machine code generation it consumes Cranelift's sorted machine source-location ranges, expands relative source locations and validates every function-relative byte range against the emitted symbol size.

A DWARF 5 sidecar object contains a compile unit, function DIE, line program and relocations to the actual exported function symbol. User locations produce real source rows; generated ranges produce line-zero rows so they cannot inherit an adjacent user line. Both the code object and DWARF sidecar are re-emitted and compared byte-for-byte.

### LLVM

The LLVM DIBuilder path emits a DWARF 5 compile unit, function/subroutine metadata, source DILocations and parameter DIEs with `dbg.value` locations. Because LLVM's C API accepts a closed source-language enum, the emitter passes a valid C89 placeholder to DIBuilder and then patches the emitted root `DW_AT_language` `data2` field to `DW_LANG_lo_user` (0x8000) using a strict DWARF32/v5 parser. The patcher rejects unexpected LLVM layouts or placeholder values. Source paths are stored relative to the repository root to avoid duplicating the compile directory during address resolution. Compiler-generated instructions receive explicit line-zero locations.

Core IR `SourceFrame` currently identifies an inlined function and source span, but does not define the caller/callee relationship or frame ordering needed to construct a correct DWARF `inlined_at` chain. The original frames are retained in the versioned source-range manifest for future use; neither backend claims native inline-frame reconstruction until that contract is explicit. This avoids inventing callsites or presenting a misleading stack.

LLVM object code contains its relocatable DWARF sections. Function-relative addresses are intentionally not copied into the manifest before linking; the object's relocated line table is authoritative.

## Post-mortem symbol lifecycle

The proof links each object into the existing Cargo-managed Ogma native host, executes the exported C ABI function, extracts a separate debug file with GNU `objcopy --only-keep-debug`, strips the executable with `strip --strip-all`, and attaches the external file with `.gnu_debuglink`.

The proof-only Rust host link explicitly uses `-C strip=none` as the symbol-extraction stage: the runner first emits the external debug/symbol file, then strips the linked executable and adds `.gnu_debuglink`. It checks that the stripped executable still runs and resolves an in-function address through `addr2line` using the separate symbols.

Before building either candidate, the runner reads the checked-in `hybrid-native-release` entry from `contracts/runtime-profiles/v1/profiles.json` and fails closed unless the profile disables the debugger API, interpreter hooks, DAP, Inspector, REPL, profiler and Hot Reload; strips embedded source/debug metadata; retains source maps, debug symbols and crash artifacts externally; and requests full AOT debug information with external symbols. The generated proof report records this exact profile policy, and CI independently compares the report against the checked-in profile document. The final proof executable is stripped more aggressively (`strip --strip-all`) than the profile's Rust-runtime strip setting (`debuginfo`); successful address resolution therefore demonstrates that the external symbol file remains usable even after the symbol table is removed from the executable.

The root Cargo `release` profile remains the portable-interpreter baseline. This task verifies the hybrid-native Release profile contract and the native artifact split-symbol lifecycle, but does not wire a production application packager to consume the profile; that integration belongs to the production native-artifact pipeline.

## Capability matrix

| Capability | Cranelift proof | LLVM proof |
|---|---:|---:|
| Function symbols | Supported | Supported |
| DWARF 5 source line tables | Supported | Supported |
| Core IR source identity and span manifest | Supported | Supported |
| Explicit compiler-generated ranges and no-line markers | Supported | Supported |
| Exact native function-relative code ranges in manifest | Supported | Deferred to linked DWARF |
| Parameter locations | Unsupported | Supported |
| Lexical scopes | Unsupported | Unsupported |
| Local variable locations | Unsupported | Unsupported |
| Inline-frame provenance | Unsupported | Unsupported; source frames retained in manifest |
| Tail-call frame reconstruction | Unsupported | Unsupported |
| Unwind/exception debug metadata | Unsupported | Unsupported |
| Separate post-mortem symbols for stripped executable | Supported | Supported |

## Verification

The dedicated `ogm69-native-debug-info-proof` job in `.github/workflows/ci.yml` runs on Ubuntu 24.04 with the pinned Rust 1.100 toolchain and LLVM 18. It runs formatting, Clippy with warnings denied, backend contract tests, both native emit/link/execute paths, deterministic re-emission, split-symbol inspection, `llvm-dwarfdump-18 --verify`, ELF inspection, parameter-location inspection and `addr2line` resolution. Its generated objects, symbols, manifests and report are uploaded as CI evidence.

The proof is intentionally limited to the target above. Full browser/runtime acceptance on an integrated promotion candidate and production target coverage are outside this engineering issue.
