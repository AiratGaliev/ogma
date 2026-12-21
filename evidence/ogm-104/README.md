# OGM-104 - JoltPhysics.js single-thread WASM probe

## Result

The package baseline and package-resolver checks pass. Both generated single-thread WASM variants are **OUT_OF_PROFILE** for the current Ogma host. This is an explicit compatibility result, not a claim that Jolt or WebAssembly executes in Ogma.

The current compatibility profile 1.1.0 excludes WebAssembly targets and requires a capability adapter to be compiled, registered and tested for each supported target tuple. The current Rust Runtime/Host source contains no `WebAssembly.*` API implementation and no explicit Jolt package-asset loader. The application bundle's ordinary asset copying and SHA-256 verification do not provide either capability.

## Frozen package and provenance

- Package: `jolt-physics@1.1.2`, ESM.
- Package manager / lockfile: pnpm 12.18.0 / lockfile v9.
- npm tarball integrity: `sha512-rkwIYyagu1O7Kl4LbeUcfoYDKAHXcBl6KuJEXjGLcPWTrWO81sCB5IOMnMkiIjpgr+HnVqcAySAKnYlVW5mKXg==`.
- Repository: `https://github.com/jrouwe/JoltPhysics.js.git`.
- License: MIT; the published package's LICENSE file is included and hashed in the JSON report.
- Runtime npm dependencies: none. The pnpm snapshot is empty; the package does not add a transitive runtime dependency.
- Installation was performed with `pnpm install --frozen-lockfile --ignore-scripts --no-optional`.

The shared OGM-59 fixture now pins the exact package. Both package subpaths are covered by the materialized pnpm package-graph resolver integration test:
- `jolt-physics/wasm-compat` -> `dist/jolt-physics.wasm-compat.js`
- `jolt-physics/wasm` -> `dist/jolt-physics.wasm.js`

The manifest also exports `./jolt-physics.wasm.wasm` -> `dist/jolt-physics.wasm.wasm`; the file is present and begins with the WebAssembly magic bytes `00 61 73 6d`. It is 2,027,832 bytes. Exact artifact digests are in [jolt-wasm-capability-report.json](jolt-wasm-capability-report.json).

## Generated glue inventory

The machine-readable report is generated from the materialized package files, not hand-entered. It records every direct `WebAssembly.*` property reference found in each pinned glue file, `globalThis.*` properties, discovered ambient-global identifiers, binary helper identifiers, typed-array constructors, Emscripten `Module.*` hooks and Node builtin imports. This keeps WebAssembly APIs, binary conversion helpers, host globals and asynchronous loader hooks as separate inventories.

### `wasm-compat`

- Direct WebAssembly API references: `WebAssembly.instantiate`, `WebAssembly.RuntimeError`.
- The WASM payload is embedded in an escaped JS string and converted to bytes by `caa()` using `charCodeAt` and `Uint8Array`. In this published build it is **not** a Base64 data URI and does not call `atob`.
- No external WASM sidecar, `fetch` or `XMLHttpRequest` path occurs in this glue.
- The detected ambient globals include `globalThis`, `window`, `WorkerGlobalScope`, `navigator`, `process`, `TextDecoder`, `URL`, `performance`, `console` and `setTimeout`.
- The Node-only branch imports `node:module`, `node:fs`, `node:path` and `node:url`. Those Node facilities are not an allowed Ogma fallback.
- Detected binary helpers include `charCodeAt`, `Uint8Array` and `TextDecoder`; typed arrays and Emscripten hooks are listed in the JSON report.
- Emscripten exposes an `instantiateWasm` override and asynchronous initialization hooks, but Ogma has no WebAssembly implementation to supply.

**Status: OUT_OF_PROFILE.** Inline bytes remove the external asset requirement; they do not remove the WebAssembly engine requirement.

### `wasm`

- Direct WebAssembly API references: `WebAssembly.instantiateStreaming`, `WebAssembly.instantiate`, `WebAssembly.RuntimeError`.
- Emscripten calls `Module.locateFile("jolt-physics.wasm.wasm", ...)` to resolve the sidecar location. The default is a URL derived from `import.meta.url`.
- The actual browser/worker loader then calls ambient `fetch` and has an `XMLHttpRequest` fallback. The Node-specific branch imports `node:module`, `node:fs`, `node:path` and `node:url`.
- Detected binary/loading helpers include `Uint8Array`, `TextDecoder`, `fetch`, `XMLHttpRequest` and `readFileSync`.
- Detected ambient globals include `globalThis`, `window`, `WorkerGlobalScope`, `navigator`, `fetch`, `XMLHttpRequest`, `process`, `TextDecoder`, `URL`, `performance`, `console` and `setTimeout`.
- No `Module.wasmBinary` hook is present in the pinned glue. A custom `Module.instantiateWasm` hook exists, but there is no corresponding Ogma WebAssembly engine or explicit package-asset capability.
- `locateFile` returns a location; it does not load or verify bytes. The existing application bundle asset manifest cannot be substituted for a runtime loader.

**Status: OUT_OF_PROFILE.** Using the glue as-is would require forbidden ambient browser or Node facilities. No such fallback was enabled.

## Verification status

| Area | Result |
|---|---|
| Exact package pin and tarball integrity in shared fixture | PASS |
| Frozen pnpm install with lifecycle scripts disabled | PASS |
| MIT license and upstream repository provenance inspected | PASS |
| Both ESM subpath exports resolve through Ogma's authorized pnpm graph | PASS |
| Selected package has no runtime npm dependency closure | PASS |
| Generated glue / WebAssembly API / host-global inventory | PASS |
| Single-thread `wasm-compat` execution, simulation and disposal | OUT_OF_PROFILE - no Ogma WebAssembly engine |
| Single-thread `wasm` sidecar loading through a host capability | OUT_OF_PROFILE - no WebAssembly engine or host asset loader |
| Application bundle's package/asset closure and clean relocation for Jolt | DEFERRED - no supported runtime path to package/launch |
| Missing/corrupt/denied WASM asset runtime failures | DEFERRED - no supported runtime loader |
| Jolt ownership / double-free / stale-handle tests | DEFERRED - no execution path; no synthetic lifecycle proof claimed |
| Interpreter/AOT equivalence and performance metrics | NOT RUN - no supported interpreter/AOT WebAssembly contract |

The package's MIT license and repository identity are recorded alongside the exact tarball integrity in this evidence and are preserved in the shared dependency fixture. This is not represented as a generated application SBOM: no Jolt-capable application bundle was produced.

## Reproduction

From the repository root, after materializing the pinned fixture:

```powershell
corepack pnpm --dir tests/node-compat/pnpm-fixture install --frozen-lockfile --ignore-scripts --no-optional
$env:OGMA_PNPM_FIXTURE_NODE_MODULES = (Resolve-Path tests/node-compat/pnpm-fixture/node_modules).Path
node tests/node-compat/jolt-wasm-package-probe.mjs
cargo test --locked -p ogma-node-compat --test pnpm_isolated -- --nocapture
```

The Node probe checks the lock/manifest pin, license, exports, package closure, WASM magic, glue API/global inventory and current host source inventory. It emits the deterministic JSON report. It does **not** execute the WebAssembly or invoke Emscripten initialization.
