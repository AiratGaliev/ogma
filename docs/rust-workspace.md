# Rust workspace and production crate boundaries

**Status:** M1 implementation is in progress. OGM-41/42 deliver the pinned Oxc parser, source diagnostics, owned Core IR v1 and compiler-owned lowering; OGM-45 delivers Core IR-to-OGMB v1 compilation and verification; OGM-46/47/48 deliver the interpreter, Runtime embedding facade and ESM/PromiseJobs APIs. OGM-93 adds the `ogma` compile/inspect/run executable as a thin consumer of those production crates. OGM-61 adds the opt-in DAP transport crate without moving transport into Runtime or Interpreter.

## Workspace baseline

The repository root is the only production Cargo workspace. It pins Rust **1.100.0** in `rust-toolchain.toml`, including the `rustfmt` and `clippy` components. All production crates inherit version, edition, MSRV, license, repository metadata and lint policy from the root manifest.

The root `Cargo.lock` covers the twelve workspace members, including the build-time-only `ogma-hybrid-artifacts` contract crate. The complete `benchmarks/` tree is excluded: each M0 proof/benchmark keeps its own manifest, lockfile, dependency resolution and task-specific CI. In particular, the nested `benchmarks/parser-frontend` workspace remains independent. Do not move M0 projects into the root workspace or replace their lockfiles with the root lockfile.

## Package ownership

| Crate | Responsibility | Internal dependencies |
|---|---|---|
| `ogma-frontend` | JavaScript parsing, Oxc semantic resolution, AST ownership, source spans/diagnostics and owned scope/binding/reference/capture snapshot (OGM-41/42) | Oxc parser/semantic/AST visitor crates |
| `ogma-core-ir` | Canonical backend-neutral Core IR v1 owned representation, semantic verifier and fixture cross-checks (OGM-42) | `serde`, `serde_json` |
| `ogma-runtime` | Runtime Values, heap, objects/functions, explicit roots and shared language operations (OGM-43/44) | None |
| `ogma-bytecode` | Portable OGMB container, decoding/encoding and verifier boundary (OGM-45) | None |
| `ogma-compiler` | Compiler-owned semantic analysis and lowering of frontend syntax into verified Core IR v1 documents (OGM-42); later Core IR-to-OGMB compilation (OGM-45) | `ogma-frontend`, `ogma-core-ir`, `ogma-bytecode` |
| `ogma-hybrid-artifacts` | Build-time-only versioned hybrid manifest, deterministic function/module selection, portable fallback verification and host/Node graph closure (OGM-68) | `ogma-bytecode`, `ogma-node-compat`, `ogma-embedding` (ABI feature IDs), `anyhow`, `object`, `serde`, `serde_json` |
| `ogma-interpreter` | Execution of verified portable bytecode using the shared Runtime (OGM-46) | `ogma-bytecode`, `ogma-runtime` |
| `ogma-bindgen` | OGM-55 derive/attribute proc macros that generate checked, versioned Rust export metadata | `syn`, `quote`, `proc-macro2` (compile-time only) |
| `ogma-embedding` | Consumer-facing Rust Runtime/Context and host-call API plus generated export-metadata registration (OGM-47/55); opt-in `debugger` feature exposes the existing owner-thread DebuggerSession facade | `ogma-interpreter`, `ogma-runtime`, `ogma-bindgen` |
| `ogma-dap` | Optional DAP v1 stdio framing, request/response and event translation over the backend-neutral DebuggerPort; host-owned launch/attach provider boundary (OGM-61) | `ogma-embedding`, `serde_json` |
| `ogma-cli` | Single `ogma` executable; compile/inspect/run orchestration plus optional `dap` command and verified artifact/sidecar launch composition (OGM-93/61) | `ogma-compiler`, `ogma-frontend`, `ogma-bytecode`, `ogma-embedding`, optional `ogma-dap` (`dap-transport`), `ogma-runtime`, `oxc_allocator` |

The dependency graph is intentionally acyclic. Arrows point from a dependency to the crate that consumes it:

The `ogma-bindgen` proc-macro crate is a compile-time dependency of `ogma-embedding`. It depends only on Rust syntax/token libraries; its generated code targets the public export-metadata API in `ogma-embedding`. It does not depend on Runtime, Heap, Interpreter or compiler internals, and no production execution crate depends on `ogma-bindgen`.

```text
ogma-frontend ─────┐
ogma-core-ir ──────┼──> ogma-compiler
ogma-bytecode ─────┘

ogma-bytecode ─────┐
ogma-runtime ──────┴──> ogma-interpreter

ogma-interpreter ──┐
ogma-runtime ──────┴──> ogma-embedding
ogma-bindgen ───────────────> ogma-embedding (proc-macro expansion only)

ogma-embedding ─────────────> ogma-dap (only with `dap`)
ogma-dap ──────────────────┐
ogma-embedding ────────────┴──> ogma-cli (only with `dap-transport`)

ogma-bytecode ──────────────┐
ogma-node-compat ───────────┤
ogma-embedding (ABI IDs) ───┼──> ogma-hybrid-artifacts (build-time only)
object / anyhow / serde ────┘
```

The `ogma-runtime` and `ogma-bytecode` packages do not depend on compile-time crates. The interpreter path is `ogma-interpreter → ogma-bytecode + ogma-runtime`; the embedding path adds only the embedding facade. Neither path depends on `ogma-compiler`, `ogma-frontend`, `ogma-core-ir` or `ogma-hybrid-artifacts`. A CI dependency-tree assertion protects this boundary.

The `ogma-hybrid-artifacts` crate is a build-time/toolchain contract consumer, not an execution dependency. It reads the public embedding ABI feature identifiers so the manifest can fail before linking when shadow roots or native execution polls are not negotiated. It has no Cranelift/LLVM dependency and does not enter the portable interpreter or Runtime dependency graph. The authoritative serialization, validation and selection rules are documented in [Hybrid Artifact Contract](hybrid-artifacts-contract.md).

The production package set includes the OGM-93 `ogma-cli` composition layer and the OGM-61 `ogma-dap` tooling crate. `ogma-dap` depends on the public embedding facade and never on Runtime/Interpreter internals; `ogma-cli` enables it only through the explicit `dap-transport` feature. The compile-time CLI dependencies combine compiler-side crates with the public embedding facade; the interpreter/Runtime dependency boundary remains unchanged. `ogma-cli` must not become a dependency of `ogma-interpreter`, `ogma-embedding` or `ogma-runtime`. Do not add further DAP transport code to Runtime or Interpreter.

## Dependency and feature policy

- The M1 JavaScript frontend pins Oxc 0.158.0 for parsing, early-error analysis and lexical symbol/reference resolution. Oxc stays within `ogma-frontend`; compiler, Core IR, interpreter and Runtime consume the owned Ogma contracts and must not depend directly on Oxc. OGM-14 contains the bounded Oxc/SWC dependency-footprint evidence; OGM-41/42 record the production integration boundary.
- Internal dependencies are declared once in `[workspace.dependencies]` and inherited by member manifests.
- Logical identifiers in `contracts/runtime-profiles/v1/profiles.json` are not mapped wholesale to Cargo features. OGM-61 adds only concrete, non-default features consumed by real code: `ogma-interpreter/debugger` gates debugger hooks/API in optimized builds, `ogma-embedding/debugger` forwards that opt-in, `ogma-dap/dap` gates the DAP transport crate, and `ogma-cli/dap-transport` enables the optional CLI dependency and host integration. A normal Release CLI build excludes DAP; use `cargo build -p ogma-cli --release --features dap-transport` to opt in.
- Native Providers are a future Host Integration/build capability, not a reason to add an M1 crate. Their logical requirement IDs are not Cargo crate names or feature flags; provider crates must be explicitly present in the Rust host's Cargo graph, and Cargo remains authoritative for their versions, feature unification and target dependencies. See [Native Provider Architecture](native-provider-architecture.md).
- Keep the interpreter/embedding dependency path compile-time independent. Compiler, parser or semantic-analysis dependencies belong to the compiler/frontend side and must never be added to `ogma-runtime`, `ogma-bytecode` or `ogma-interpreter`.
- Add optional dependencies only with the crate that owns the capability. An interpreter-only build must not enable a compiler feature through default-feature unification.

## Build, formatting and lint policy

Run from the repository root with the pinned toolchain:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
```

- `rustfmt.toml` pins the Rust 2024 formatting edition.
- Root `Cargo.lock` is committed and all workspace verification uses `--locked`.
- Rust `missing_docs` is warned and Clippy `all` is enabled at workspace scope; Fast CI promotes warnings to errors.
- `unsafe_op_in_unsafe_fn` is denied. Do not blanket-forbid unsafe code: the future embedding/FFI boundary may require narrowly scoped unsafe blocks with documented invariants and review.
- Cargo profiles are centralized at the root. `dev` represents Debug, `development` represents optimized Development with debug metadata, and `release` is the portable-interpreter baseline. A hybrid-native symbol-preserving profile is introduced with the AOT backend, not in this bootstrap.

The OGM-40 PR also runs a task-scoped matrix of the existing lockfile-bearing M0 standalone proof crates. That regression matrix is not part of the required `fast-checks` context and does not run Test262, browser acceptance or E2E. The parser frontend benchmark has no checked-in lockfile and remains under its existing OGM-14 workflow.

## Smoke-test boundary

The initial OGM-40 bootstrap tests checked only crate compilation and contract identifiers. OGM-41 adds real JavaScript parser/source-diagnostic unit tests and a bounded pinned parser-corpus Fast-CI smoke through the Rust adapter. These checks do not execute JavaScript and do not test bytecode execution, Runtime values, GC, callbacks or embedding behavior; those remain with their owning issues.
