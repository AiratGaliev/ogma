# OGM-64 — Native object format and Rust-host link proof

## Status and architectural boundary

This document describes an isolated engineering proof, not a production AOT provider.
OGM-62 recorded an explicit NO-GO for selecting Cranelift or LLVM as the production
backend. OGM-64 therefore keeps both candidates inside
benchmarks/backend-codegen and does not add native backend dependencies or object-link
APIs to the production workspace.

The proof establishes a small, directly linkable native artifact contract. It does
not close production backend selection, native stack maps/root integration, native
exception propagation, or final application bundling.

## Artifact contract

Each candidate emits two separate files:

- ogma-native.o — a target-specific relocatable object produced by the existing
  semantics-preserving OGM-63 lowering.
- ogma-native.ogma-manifest — a versioned JSON sidecar with format identifier
  ogma.native-object and schema version 1.0.0.

The manifest records:

- backend candidate and pinned code-generator/toolchain versions;
- target triple, object format, architecture, pointer width, endianness and the
  host CPU feature-selection policy;
- Runtime ABI major/minimum minor/patch compatibility;
- exported entry symbol, explicit C calling convention and native signature;
- every section, named symbol, relocation and undefined external symbol;
- object byte length and CRC32 fingerprint;
- source revision, Core IR contract, Rust compiler, and repeated-emission result;
- the exact Cargo/rustc invocation, working directory, target-linker configuration,
  available C compiler/system-linker versions and host execution outcome.
  These fields describe the proof environment; they are not a portable authenticated
  toolchain lockfile.

CRC32 is a deterministic content fingerprint, not a cryptographic signature or
artifact authenticity mechanism. The manifest schema contains no serialized Rust
pointer, Runtime-private layout, machine address, or portable .ogmb payload field.
Unknown fields are rejected during deserialization.

## Pre-link validation

The Rust harness parses the object bytes using the pinned object crate and checks
the parsed inventory against the manifest before invoking rustc. It rejects:

- unknown manifest format/schema versions;
- a target triple, architecture, object format, pointer width or endianness mismatch;
- a Runtime ABI major mismatch or a minimum minor newer than the linked Runtime;
- a missing/non-exported native entry symbol or an unsupported C signature;
- an executable/shared-library image where a relocatable object is required;
- unreadable section/symbol metadata, object size/fingerprint changes or a changed
  section/symbol/relocation inventory;
- object emission that is not byte-identical when repeated with the same inputs.
Relocation targets preserve whether they refer to a symbol, section or absolute
address, avoiding ambiguous name-only targets.

Undefined object symbols are recorded as the artifact's explicit host/runtime symbol
requirements. The current two-argument primitive numeric fixture has no external
native helper references, so the set is empty and checked as such. A future artifact
using Runtime helpers must list those symbols and the corresponding compatible
Runtime/host provider; it must not infer them from Rust internal symbols or pointers.

The selected leaf function may legitimately contain no relocation records because
its machine code references no external function or data. Its emitted relocation
inventory is still parsed and compared before linking. A separate compiler-generated
C fixture calls an undefined external function and tests that the same object reader
records a real relocation and its required symbol. This avoids manufacturing a
relocation in the AOT function merely to satisfy a non-semantic test condition.

## Direct Rust-host integration

The runner emits the same Core IR branch function using Cranelift 0.137.2 and LLVM
18, then invokes cargo rustc for a dedicated Cargo-managed Rust host target,
passing each object file as a direct linker argument. Cargo resolves the pinned
standalone dependency graph and the exact ogma-embedding/transitive metadata for
the host. The generated Rust host obtains the public ABI-v1 descriptor, creates an
Engine, Runtime and Context, then calls
the exported object symbol using extern C fn(f64, f64) -> f64. It checks the native
branch results against known values.

The object and .ogma-manifest are not merged into .ogmb; they remain target
artifacts. The linked host uses the embedding/interpreter/runtime dependency graph
needed by this small host. The host does not enable Node compatibility. CI inspects
the linked executables' dynamic dependency tables and rejects accidental LLVM,
Clang or Cranelift shared-library dependencies; the production interpreter-only
dependency-boundary check remains a separate Fast-CI guard.

Linker failures include the backend, target triple, object fingerprint, Rust
compiler version, reproducible command arguments, stdout and stderr.

## Target and reproducibility boundary

The dedicated OGM-64 CI proof runs on Ubuntu 24.04 and verifies the host-native
x86_64-unknown-linux-gnu object/link/execution path for both candidates. The
architecture specification identifies Windows, Linux and macOS, including ARM64,
as platform goals, but OGM-62 has not approved the concrete initial OS/ABI/CPU
matrix. This proof therefore does not satisfy cross-target acceptance by implication.
Before OGM-64 can be marked complete against the full target criterion, the initial
matrix must be explicitly approved and every entry must have a real object/link/host
execution result. Until then this PR establishes only the Linux x86-64 host proof;
it must not be presented as ARM64, Windows, macOS, cross-linking, or production
supported-target evidence.

Object determinism is checked by emitting the same candidate twice in one pinned
runner with the same source revision, backend version, target triple and host CPU
selection, then requiring byte-for-byte equality. This is a bounded same-host
reproducibility claim, not cross-machine/cross-toolchain reproducibility.

## Reproduction

~~~sh
sudo apt-get update
sudo apt-get install -y llvm-18-dev clang-18 build-essential binutils
export LLVM_SYS_181_PREFIX=/usr/lib/llvm-18

cargo fmt --manifest-path benchmarks/backend-codegen/Cargo.toml -- --check
cargo clippy --manifest-path benchmarks/backend-codegen/Cargo.toml --all-targets --all-features --locked -- -D warnings
cargo test --manifest-path benchmarks/backend-codegen/Cargo.toml --all-features --locked
cargo run --manifest-path benchmarks/backend-codegen/Cargo.toml --locked --release \
  --bin ogma-ogm64-native-object-link -- \
  --output-dir /tmp/ogm64-native-object-link --revision "$(git rev-parse HEAD)"
~~~

The task-specific CI artifact retains the per-backend object, sidecar manifest,
generated Rust host source, linked host executable and machine-readable report.
