# OGM-104 — JoltPhysics.js single-thread WASM probe

## Result

The exact package baseline, both ESM subpath exports, generated-glue inventory and selected-variant application **asset bundle closure** are verified. Both generated single-thread WASM variants remain **OUT_OF_PROFILE** for the current Ogma Runtime: this PR does not claim that Jolt or WebAssembly executes in Ogma.

Compatibility profile 1.1.0 does not declare a WebAssembly execution capability. The current Rust Runtime/Host source contains no `WebAssembly.*` execution API implementation and no explicit Jolt runtime asset-loading capability. The existing OGM-94 application bundler can nevertheless stage explicitly selected regular files and integrity-bind them into its application manifest; that packaging contract is independently tested below.

## Frozen package and provenance

- Package: `jolt-physics@1.1.2`, ESM.
- Package manager / lockfile: pnpm 12.18.0 / lockfile v9, isolated linker.
- npm tarball integrity: `sha512-rkwIYyagu1O7Kl4LbeUcfoYDKAHXcBl6KuJEXjGLcPWTrWO81sCB5IOMnMkiIjpgr+HnVqcAySAKnYlVW5mKXg==`.
- Repository: `https://github.com/jrouwe/JoltPhysics.js.git`.
- License: MIT; the upstream package LICENSE file is inspected and hashed.
- Runtime npm dependencies: none. The Jolt pnpm snapshot is empty; this pin adds no transitive runtime package.
- Installation: `pnpm install --frozen-lockfile --ignore-scripts --no-optional`.

The shared OGM-59 fixture pins the exact package. The materialized pnpm package-graph resolver integration test authorizes and resolves both ESM entrypoints:
- `jolt-physics/wasm-compat` -> `dist/jolt-physics.wasm-compat.js`
- `jolt-physics/wasm` -> `dist/jolt-physics.wasm.js`

The package manifest also exports `./jolt-physics.wasm.wasm` -> `dist/jolt-physics.wasm.wasm`. That 2,027,832-byte sidecar is present and begins with WebAssembly magic bytes `00 61 73 6d`. Exact glue/sidecar byte sizes and SHA-256 digests are captured in [jolt-wasm-capability-report.json](jolt-wasm-capability-report.json).

## Generated glue inventory

The machine-readable report is generated from the materialized package files. It records direct `WebAssembly.*` property references, `globalThis.*` properties, ambient-global identifiers, binary helper identifiers, typed-array constructors, Emscripten `Module.*` hooks and Node builtin imports separately. The inventory is static evidence of generated-code references; it is not a runtime feature probe.

### `wasm-compat`

- Direct WebAssembly API references: `WebAssembly.instantiate`, `WebAssembly.RuntimeError`.
- The payload is embedded in an escaped JS string and converted by `caa()` from string code units to `Uint8Array` using `charCodeAt`. In this published package it is **not** a Base64 data URI and does not call `atob`.
- This variant has no external WASM sidecar and no `fetch`/`XMLHttpRequest` path in its generated glue.
- Detected ambient globals include `globalThis`, `window`, `WorkerGlobalScope`, `navigator`, `process`, `TextDecoder`, `URL`, `performance`, `console` and `setTimeout`.
- The Node-only branch imports `node:module`, `node:fs`, `node:path` and `node:url`; those Node facilities are not an allowed Ogma fallback.
- Emscripten exposes an `instantiateWasm` override and asynchronous initialization hooks, but Ogma has no WebAssembly engine to supply.

**Runtime status: OUT_OF_PROFILE.** Embedded bytes remove the external sidecar requirement; they do not provide a WebAssembly execution engine.

### `wasm`

- Direct WebAssembly API references: `WebAssembly.instantiateStreaming`, `WebAssembly.instantiate`, `WebAssembly.RuntimeError`.
- Emscripten calls `Module.locateFile("jolt-physics.wasm.wasm", ...)` to resolve the sidecar location. The default is a URL derived from `import.meta.url`.
- The generated browser/worker loader then uses ambient `fetch` with an `XMLHttpRequest` fallback. The Node-specific branch imports `node:module`, `node:fs`, `node:path` and `node:url`.
- `locateFile` returns a location; it does not load or verify bytes. No explicit Ogma host-backed asset capability is available.
- No `Module.wasmBinary` hook is present in this pinned glue. A custom `Module.instantiateWasm` hook exists but still requires an actual WebAssembly engine.

**Runtime status: OUT_OF_PROFILE.** Running this glue as-is would rely on unsupported WebAssembly execution and forbidden ambient browser/Node loading facilities. No such fallback was enabled.

## OGM-94 package and selected-asset closure verification

The new integration test `build_bundles_selected_jolt_wasm_asset_closure_and_license_provenance` uses the existing `ogma build --assets` path. It creates two separate temporary application bundles from the pinned pnpm project, with a small ordinary ECMAScript control entry (`main.mjs`, exporting `result = 42`). It does **not** import, initialize or execute Jolt in Ogma.

Each variant gets only its own package files staged under `assets/jolt-physics/...`:

| Selected variant | Files staged | Files explicitly excluded |
|---|---|---|
| `wasm-compat` | `jolt-physics.wasm-compat.js` (embedded payload) | separate-file glue and `.wasm` sidecar |
| `wasm` | `jolt-physics.wasm.js` plus `jolt-physics.wasm.wasm` | embedded-payload `wasm-compat` glue |

Both bundles also include the upstream MIT `LICENSE` and a `ogma.third-party-provenance/1` JSON record with package name/version, upstream repository, license, exact npm tarball integrity, selected variant/file list, and LICENSE SHA-256. This is **task-specific third-party provenance**, not a claim that Ogma emits a formal SPDX or CycloneDX SBOM.

The test verifies all of the following:
- The pnpm build plan contains `jolt-physics@1.1.2` and the exact tarball integrity.
- The top-level `application.ogma.json` asset list is exactly the selected glue/sidecar closure plus the license and provenance files; it does not contain the unselected variant.
- Each asset is bound by its relative path, exact byte size and SHA-256 in the OGM-94 application manifest.
- The manifest validator rejects a missing selected Jolt file and a modified selected Jolt file; it accepts the restored original bytes.
- The finished bundle can be moved to a different directory, the source project/package inputs can be deleted, the relocated manifest still validates, and the bundled `ogma-host` runs the ordinary control application with `PATH` empty.

**Package/asset closure status: PASS for both selected file sets.** This proves the OGM-94 generic asset packaging and integrity contract. It does not prove that `Module.locateFile` is connected to an Ogma runtime loader or that the Jolt glue can execute.

## Verification status

| Area | Result |
|---|---|
| Exact package pin and tarball integrity in shared pnpm fixture | PASS |
| Frozen pnpm install with lifecycle scripts disabled | PASS |
| Both ESM subpath exports resolve through authorized pnpm package graph | PASS |
| Generated glue WebAssembly APIs, globals, helpers and Emscripten hooks inventoried | PASS |
| `wasm-compat` selected-file asset closure in OGM-94 bundle | PASS |
| `wasm` glue + sidecar selected-file asset closure in OGM-94 bundle | PASS |
| MIT license and task-specific third-party provenance included and integrity-bound | PASS |
| Missing/corrupt selected asset rejected by application manifest validation | PASS |
| Relocated ordinary control application launches without source project or PATH tooling | PASS |
| Actual `wasm-compat` instantiation, fixed-step simulation and disposal | OUT_OF_PROFILE - no Ogma WebAssembly engine |
| Actual `wasm` sidecar loading through `locateFile` and host capability | OUT_OF_PROFILE - no WebAssembly engine or runtime asset loader |
| Denied asset capability at runtime | NOT RUN - no such host capability exists |
| Jolt ownership/double-free/stale-handle lifecycle tests | OUT_OF_PROFILE - no Jolt execution path |
| Interpreter/AOT equivalence, cold start, physics metrics and memory | NOT RUN - no supported WebAssembly execution contract |

The bundle launch in this test is deliberately an ordinary control application; it is not Jolt runtime acceptance. Browser/runtime acceptance remains for a future promotion candidate after the required WebAssembly and host asset capabilities are declared and implemented.

## Reproduction

From the repository root, after materializing the pinned fixture:

```powershell
corepack pnpm --dir tests/node-compat/pnpm-fixture install --frozen-lockfile --ignore-scripts --no-optional
$env:OGMA_PNPM_FIXTURE_NODE_MODULES = (Resolve-Path tests/node-compat/pnpm-fixture/node_modules).Path
node tests/node-compat/jolt-wasm-package-probe.mjs
cargo test --locked -p ogma-node-compat --test pnpm_isolated -- --nocapture
cargo test --locked -j 1 -p ogma-cli --all-features --test packaging build_bundles_selected_jolt_wasm_asset_closure_and_license_provenance -- --exact --nocapture
```

The Node probe inspects the pinned package and emits the deterministic glue/capability inventory. The Rust integration test checks application package/asset closure, provenance, integrity, missing/corrupt assets and relocation. Neither test runs the Jolt WebAssembly glue or invokes its Emscripten initializer.
