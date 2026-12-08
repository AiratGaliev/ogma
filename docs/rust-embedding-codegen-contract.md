# Rust embedding code generation for portable OGMB

- **Status:** implemented in the OGM-106 topic branch; see the CLI/output contract and automated consumer evidence below.
- **Owner:** [OGM-106 — Generate Rust embedding modules from portable OGMB artifacts](https://linear.app/ogma-engine/issue/OGM-106/generate-rust-embedding-modules-from-portable-ogmb-artifacts).
- **Architecture authority:** Ogma Notion specification, sections 4, 8, 12 and 13.
- **Related contracts:** [Portable bytecode container](portable-bytecode-contract.md), [Rust embedding ABI proof](rust-abi-contract.md).

## 1. Purpose

Ogma will be able to emit a Rust source module for a JavaScript/TypeScript program that has been compiled through the normal Ogma pipeline. The generated module will embed the canonical portable `.ogmb` bytes into a Rust application so that Rust compilation places those bytes in the resulting executable.

This is the Rust embedding-code-generation capability discussed as a qjsc-like workflow. It is **not** a JavaScript/TypeScript-to-Rust transpiler: JavaScript control flow, values, objects and runtime semantics are not rewritten as Rust implementations.

The generated Rust source is an embedding wrapper around a bytecode artifact. It is not an execution backend, a native AOT output or a new artifact format.

## 2. Artifact model

The M2 generator emits a deterministic pair:

1. A Rust source module (for example, `game.rs`).
2. The companion canonical `game.ogmb` artifact referenced by that module.

The Rust module uses compile-time inclusion, normally `include_bytes!`, to expose the exact artifact bytes and a small amount of stable module/format metadata. Generate one Rust module/artifact pair per canonical `.ogmb` compilation-unit artifact. This contract does not define a multi-artifact dependency graph, module registry bundle or application package; those remain separate build/packaging concerns. The companion `.ogmb` must be available while Rust compiles the generated module; after linking, the bytes are part of the Rust executable and the application does not need a separate `.ogmb` file at runtime.

Illustrative generated surface (not a frozen API or an existing implementation):

~~~rust
pub const OGMB_FORMAT_VERSION: u16 = 1;
pub const SOURCE_ID: &str = "source_...";
pub const MODULE_ID: Option<&str> = Some("game");
pub const FUNCTION_ID: &str = "...";
pub const FUNCTION_NAME: &str = "<program>";
pub static ARTIFACT_BYTES: &[u8] = include_bytes!("game.ogmb");
~~~

The implemented module exposes `OGMB_FORMAT_VERSION`, `SOURCE_ID`, optional `MODULE_ID`, `FUNCTION_ID`, `FUNCTION_NAME` and `ARTIFACT_BYTES`. `OGMB_FORMAT_VERSION` is generated from the bytecode crate's canonical format-version constant, so the metadata cannot drift independently from the encoder. The last constant is a byte slice backed by `include_bytes!`; it does not decode or validate the file. These are stable artifact identifiers/metadata, not Runtime object or ABI layouts. The inclusion path is relative to the generated Rust source file, so it also works when the pair is written below Cargo's `OUT_DIR`.

### CLI contract

Use the existing command and preserve the canonical OGMB output path:

```text
ogma compile scripts/game.ts -o "$OUT_DIR/game.ogmb" --emit rust
```

- `--emit ogmb` is the default and preserves the existing compile behavior.
- `--emit rust` writes the canonical `game.ogmb` plus `game.rs` beside it.
- Every additional function artifact in the compilation unit receives its own `.rs` wrapper beside its `.ogmb` file in the existing `game.ogmb.d` sidecar tree. Dependency-module artifacts are treated the same way. The command JSON reports all generated paths in `rust_sources`.
- Each wrapper embeds only its matching sibling artifact. For a script with multiple function artifacts, the host explicitly includes the required generated wrappers and passes their byte slices together to the public `Context::load_module` API. This is not a synthesized umbrella module or graph bundle.
- The generator refuses to replace a pre-existing non-generated Rust source or a symlink. Generated files carry a stable marker and may be regenerated deterministically.

Rust emission does not alter source parsing, semantic diagnostics, compiler options, OGMB bytes or the normal compile exit-code contract. The `.ogmb` file remains a compile-time input to Rust, not a runtime file.

## 3. Required compilation and execution path

The feature reuses the existing compiler path:

~~~text
JavaScript / TypeScript
  -> existing frontend and semantic analysis
  -> canonical backend-neutral Core IR
  -> existing portable bytecode lowering and OGMB v1 emission
  -> canonical .ogmb + generated Rust embedding module
  -> Rust compiler embeds the .ogmb bytes
  -> application calls the public Ogma Runtime / embedding API
  -> Runtime decodes and verifies the artifact
  -> portable bytecode interpreter executes it
~~~

The `.ogmb` bytes produced alongside the Rust module must be byte-for-byte identical to ordinary portable compilation when source and compiler options are identical. Rust emission must not add a second frontend, Core IR, bytecode encoder, optimization pipeline or semantic execution path.

The generated module only supplies bytes and stable metadata. Loading, module registration, Runtime ownership, resource budgets, capability enforcement, exceptions, host calls and execution remain governed by the existing public Rust embedding API and Runtime contracts. The generator must not invent an API that bypasses those contracts or expose internal VM/heap structures.

## 4. Cargo integration

A Rust application can include the generated module as ordinary Rust source. A Cargo `build.rs` may invoke the same `ogma compile --emit rust` command and write the pair into `OUT_DIR`. For example:

```rust
// build.rs
use std::{env, path::PathBuf, process::Command};

fn main() {
    let source = "scripts/game.js";
    println!("cargo:rerun-if-changed={source}");
    println!("cargo:rerun-if-env-changed=OGMA_CLI");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    let artifact = out.join("game.ogmb");
    let cli = env::var_os("OGMA_CLI").unwrap_or_else(|| "ogma".into());
    let status = Command::new(cli)
        .args(["compile", source, "-o"])
        .arg(&artifact)
        .args(["--emit", "rust"])
        .status()
        .expect("run ogma compiler");
    assert!(status.success(), "ogma compile --emit rust failed");
}
```

Include the generated module from the consumer crate and load its bytes through the public API:

```rust
mod game {
    include!(concat!(env!("OUT_DIR"), "/game.rs"));
}

let engine = ogma_embedding::Engine::new(ogma_embedding::EngineConfig::default())?;
let mut runtime = engine.create_runtime()?;
let mut context = runtime.create_context()?;
context.load_module([game::ARTIFACT_BYTES])?;
```

The build script must also print `cargo:rerun-if-changed` for every imported source and configuration input in the compilation graph; the example above is a self-contained Script input. The compiler CLI is a build-time tool and must be available to the build environment (through `OGMA_CLI` or `PATH`).

This is an invocation pattern for the same compiler capability, not a separate compiler or code-generation implementation. A dedicated `ogma-build` crate is not a prerequisite; extract a reusable helper only if an actual stable API/dependency boundary is demonstrated.

Compile-time dependencies (Ogma CLI/compiler, TypeScript frontend tooling and any build helper) must not leak into the final application's runtime dependency graph. The linked consumer needs only the generated embedding module and the public Ogma Runtime/embedding crates. The source JS/TS and companion `.ogmb` are build inputs, not files that must be distributed beside the finished executable.

## 5. Verification, safety and determinism

- The generated module must embed the exact canonical `.ogmb` bytes; it must not patch, normalize or silently trust the artifact.
- Embedded bytes remain untrusted input. The normal Runtime loader must perform the same version, feature, bounds, integrity and bytecode-verifier checks as for a file-loaded artifact.
- Corrupt, truncated, unsupported-version or unsupported-feature artifacts must continue to fail closed. Rust emission is not a verifier shortcut or a signature of trust.
- Generated Rust must be deterministic, safe and narrowly scoped. It must not expose raw Runtime pointers, `JsValue` layouts, GC cells, VM frames, compiler data structures or an unstable Rust ABI.
- Source diagnostics and source/module identity must be the same as ordinary `ogma compile`.
- Identical source, toolchain and compile options must produce identical `.ogmb` and Rust source outputs.
- The feature must preserve portable bytecode semantics and must not require native executable-memory support or target-specific native objects.

## 6. Ownership boundaries

| Area | Owner | Boundary |
|---|---|---|
| Rust module wrapping canonical portable bytecode | OGM-106 (M2) | Emits the Rust wrapper and companion `.ogmb`; does not translate JS/TS semantics into Rust. |
| Rust exports to TypeScript declarations and host registration | OGM-55 / OGM-56 (M2) | Opposite generation direction: Rust APIs become visible to TypeScript. |
| Public Runtime/embedding API and ABI | OGM-47 (M1) | Owns lifecycle and execution surface called by the generated-module consumer. |
| JS/TS frontends and canonical bytecode compilation | OGM-41–46, OGM-54 and OGM-93 | Own the existing compilation pipeline and portable artifact. |
| Native AOT, dependency graph ingestion, `ogma build`, linker and application packaging | OGM-62–68 and OGM-94 (M3) | Consume canonical portable/native artifacts; must not implement a duplicate `.ogmb`-to-Rust emitter. |

This feature does not change the `.ogmb` v1 layout, Core IR semantics, Runtime ABI or native AOT artifact contract. It does not generate native machine code and does not replace M3 application packaging. M3 packaging can consume canonical `.ogmb` artifacts directly; a Rust embedding module may be consumed where the chosen host integration calls for it.

## 7. Acceptance evidence

OGM-106 must provide focused automated evidence for:

- deterministic generation of the Rust source and companion `.ogmb`;
- byte-for-byte identity between the embedded bytes and ordinary portable compilation output;
- compilation of the generated module by a real Cargo consumer on the supported Rust toolchain/MSRV;
- execution through the public Runtime API with observable parity against direct `.ogmb` loading;
- successful launch after the source JS/TS and separate `.ogmb` build input are absent from the runtime deployment directory;
- verifier rejection of malformed/unsupported embedded artifacts;
- absence of compiler/CLI dependencies from the final runtime dependency graph.

OGM-106 verification covers the generator and a minimal standalone Cargo consumer through the public embedding API. The consumer dependency-tree check must remain limited to normal dependencies so the compiler/CLI stay out of the executable runtime graph. ESM module-graph execution, automatic sidecar discovery/registration and application bundling remain outside the per-artifact wrapper contract; those require the owning module/build integration.
