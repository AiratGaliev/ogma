# OGM-52 approved initial Native AOT target matrix

Decision date: 2026-12-24

The product owner approved the following initial Native AOT target scope.

| Target triple | ABI / object format | CPU baseline | Product scope |
|---|---|---|---|
| `x86_64-pc-windows-msvc` | MSVC / COFF | x86-64, SSE2 | Approved |
| `x86_64-unknown-linux-gnu` | GNU / ELF | x86-64, SSE2 | Approved |
| `x86_64-apple-darwin` | Apple / Mach-O | x86-64, SSE2 | Approved |
| `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin` | ARM64 | Not applicable | Portable interpreter only; AOT deferred |

## Validation contract

Approval of product scope is not a claim that a target is already supported by a production compiler. Before the initial production target matrix can be populated, both current candidates must pass the same target-local proof on every approved x86-64 runner:

1. Consume the same verified, production-produced Core IR fixture and shared Ogma Runtime ABI.
2. Emit target-native Cranelift and LLVM objects with host-specific CPU extensions disabled.
3. Inspect object architecture, format, sections, symbols and relocations.
4. Verify deterministic re-emission and the versioned native-object manifest.
5. Link each object into a Rust host and execute it through the real `Engine -> Runtime -> Context`.
6. Verify that code-generation libraries are build-time dependencies and do not appear as dynamic dependencies of the linked host.
7. Retain the target triple, CPU baseline, compiler/linker versions, linker arguments and executable evidence as CI artifacts.

The generic x86-64 baseline is the architectural x86-64/SSE2 baseline. Host-specific AVX, AVX2 and later extensions must not be enabled by CPU autodetection. Linux uses the pinned LLVM 18.1.8 x86-64 Ubuntu archive; Windows and macOS use pinned LLVM 18.1.8 archives. The selected backend must ultimately be evaluated on equivalent compiler optimization goals and the representative Ogma workload corpus, not selected solely from the fact that both candidates link.

## ARM64 boundary

ARM64 remains a required portable-interpreter target. Native AOT for ARM64 is explicitly deferred until object/link/execute checks and a real physical low- or mid-range ARM64 device measurement are available. The x64 runner matrix does not imply ARM64 support.

## Current decision state

The approved product scope is recorded separately from technical support. Until exact-target evidence and the comparative backend decision are reviewed, the production Native AOT target matrix remains empty and OGM-62 remains NO-GO. No production codegen backend dependency or crate is introduced by this proof.
