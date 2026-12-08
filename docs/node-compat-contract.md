# Initial Node compatibility host contract

Status: initial M2 host-side resolver and CommonJS adapter primitives.

Reference baseline: Node.js 26.13.0; Ogma compatibility profile 1.1.0.

## Ownership and feature boundary

The implementation lives in the optional `ogma-node-compat` crate. Embedding
applications opt in through the `ogma-embedding/node-compat` feature and use
the feature-gated `ogma_embedding::node_compat` re-export.

The crate does not alter ECMAScript Core, the generic `ModuleResolver`,
`ModuleDescriptor`, bytecode module graph, interpreter or Runtime. The generic
ESM loader continues to receive host-resolved canonical module IDs and verified
artifacts. Node package rules are applied only when the host explicitly creates
a `NodePackageResolver`.

## Filesystem and package-graph authority

`PackageGraph::from_pnpm` requires an explicit `PackageFileSystem`
capability, a project `node_modules` path and an exact list of authorized
package name/version pairs. A host can pass `StdPackageFileSystem` when it
intentionally grants read-only OS path access, or implement the trait for a
restricted virtual filesystem. The resolver itself has no network API and
JavaScript code receives no filesystem handle from this crate.

The graph validates the pnpm isolated-linker layout:

- `node_modules` and `node_modules/.pnpm` must be real directories.
  The project-root `.bin` entry must also be a real directory. The two
  regular pnpm 12 state files `.modules.yaml` and
  `.pnpm-workspace-state-v1.json` are allowed as metadata; symlinks or
  directories with those names are rejected.
- Package aliases (a symlink name that differs from the target package's manifest name) are outside this initial profile and are rejected; workspace symlinks and non-store links are also not accepted.
- Each authorized package must exist beneath the canonical `.pnpm` root and
  its `package.json` name/version must exactly match the host allowlist.
- Every project-root package link must match an explicitly authorized
  direct dependency and its exact store target; unlisted, hoisted and
  transitive-only root links are rejected.
- In pnpm's isolated layout, transitive dependency symlinks are siblings of
  the package directory inside `.pnpm/<package-id>/node_modules/`, not under
  `<package>/node_modules/`.
- Broken, cyclic, non-symlink, out-of-store and non-authorized package links
  are rejected while the graph is built.
- Project-relative imports cannot enter `node_modules`, including an
  authorized package's physical `.pnpm` directory; packages must be reached
  through their approved bare specifier so the package's `exports`
  encapsulation is always applied.
- Resolution cannot discover arbitrary packages by walking parent directories,
  reading a package-manager lockfile, contacting a registry or consulting a
  global Node installation.

The caller is responsible for deriving the allowlist from the application
manifest/lockfile and for selecting the permitted project root. This crate
does not turn package presence into a host permission grant.

## Resolution contract

The resolver supports the selected subset of `package.json` fields:
`type`, `main`, `exports` and `imports`.

It implements package self-reference through the package's declared name and
exports map, exact package subpaths, exact top-level `#imports` entries,
conditional target selection in source key order, exports encapsulation and
canonical file identity. An existing exports map is authoritative: a missing
subpath does not fall back to a filesystem path or `main`.

Conditions are:

- `import` or `require`, selected from the requested loading mode;
- `node`, only when the host explicitly enables the Node profile and confirms
  the corresponding Node adapters are registered;
- `ogma`, `development` and `production`, only when explicitly configured;
- `default`, when reached in the source-ordered condition map.

`browser` is not implicit and `node-addons` is disabled. Unrecognized
conditions do not match. Package export/import arrays, wildcard/pattern maps,
general extension probing, directory probing and arbitrary package targets are
outside this initial profile. For legacy packages without `exports`, CommonJS
`require` applies a narrow `.js` fallback to an extensionless `main` or
subpath target; this does not apply to ESM `import`, `exports` targets or
directory/index probing. Relative files are limited to `.mjs`, `.cjs` and
`.js`; `.js` uses the owning package's `type` (default CommonJS).

Errors have stable Ogma/Node-style codes, including
`ERR_PACKAGE_PATH_NOT_EXPORTED`, `ERR_PACKAGE_IMPORT_NOT_DEFINED`,
`ERR_INVALID_PACKAGE_TARGET`, `ERR_UNKNOWN_BUILTIN_MODULE` and
`ERR_MODULE_NOT_FOUND`.

## CommonJS host adapter boundary

`wrap_commonjs_source` produces the standard five-parameter function scope:
`exports`, `require`, `module`, `__filename` and `__dirname`.
`CommonJsModuleCache<T>` is realm-scoped and keyed by the resolver's
canonical file identity. It installs a record before evaluation, exposes
partial exports to a cycle, retains the final `module.exports`, keeps the
original `exports` parameter separate after reassignment, and removes a
failed in-progress record so a subsequent request can retry.

The cache also stores host-created builtin values by canonical `node:`
identity. Bare aliases such as `util` and `tty` resolve to the same canonical
identity as `node:util` and `node:tty`.

`NodePackageResolver::create_require` accepts an absolute parent path;
`create_require_from_file_url` accepts a local `file:` URL with UTF-8
percent-decoding. The parent file may not exist yet, but its containing
directory must canonicalize inside the host-authorized project root and, when
under `node_modules`, inside an authorized package. Relative paths, non-file
URLs, remote file authorities on non-Windows hosts, query/fragment components
and encoded path separators are rejected. This does not add ambient filesystem
access: subsequent resolution still uses the same graph and host capability.

`CommonJsModuleCache::require_with` is the host-driven require state machine:
it resolves the cache transition, invokes the host wrapper evaluator exactly
once for a new module, returns partial exports on a recursive request, returns
the final cached `module.exports` on later requests and evicts only a failed
in-progress module. `BoundRequire::require_with` additionally resolves from
the explicit parent path captured by `create_require`. The evaluator receives
the cache and current module identity so its host implementation can construct
the five wrapper arguments, invoke the Runtime through the existing ABI and
recursively require dependencies without bypassing this cache.

This crate supplies the wrapper source and host-driven cache/evaluation
contract; the embedding host still compiles and executes the wrapper and
supplies the five argument values. It does not silently inject a global
`require` into ECMAScript Core, and this initial change does not claim
Context-integrated JavaScript execution of CommonJS. Hosts must keep the cache
and values in the same Runtime/realm and honor the Runtime's existing execution
budget, cancellation, host callback and capability paths.

The supported interop boundary is deliberately narrow:

- CommonJS-to-CommonJS `require` uses canonical filename cache identity and
  partial exports during cycles.
- `require()` of an ESM resource fails with `ERR_REQUIRE_ESM`.
- Synthetic named exports and full ESM importing of CommonJS are not provided
  by this initial adapter. No cross-format cache identity is promised.

## Builtin metadata and host permissions

Builtin module and export records carry both the Ogma profile revision and
Node reference version, owning layer, implementation status, adapter
availability, optional capability requirement and optional native requirement.

The initial registry recognizes `node:module`, `node:util`, `node:tty`
and `node:crypto`. The resolver exposes Rust-side `create_require`,
`is_builtin` and immutable builtin-list metadata for the selected subset.
The JavaScript builtin facade is not declared complete by this metadata:
`node:util`, `node:tty` and `node:crypto` exports remain deferred and a
registered-but-unavailable builtin fails with `ERR_OGMA_BUILTIN_UNAVAILABLE`.

Capability identifiers and native requirement identifiers are distinct
namespaces. For example, `crypto.digest` is a host permission while
`native.crypto.digest` is a logical native-service requirement. Neither is a
Cargo crate name, provider ID or implementation selection. Importing a
builtin or resolving a package never grants a capability. The Rust host
continues to decide whether a requested capability is available at invocation.

## Test evidence and follow-on work

Unit tests cover ordered conditions, active loading mode, self-reference and
imports behaviour, exports encapsulation, builtin aliases, CommonJS cache
cycles, module.exports replacement, failure retry and ESM rejection. Unix
security tests cover escaping, unauthorized, broken and cyclic symlinks.
The CI fixture materializes exact `debug@4.4.3`, `ms@2.1.3`,
`strip-ansi@7.1.0` and `ansi-regex@6.2.2` packages using pnpm 12.18.0 with
the isolated linker and disabled optional dependencies.

The package resolver does not consume a pnpm lockfile; the host owns that
allowlist input. The CI fixture pins the pnpm 12.18.0 boot document and the
project lockfile (schema 9.0), then installs with
`--frozen-lockfile --ignore-scripts`. pnpm 12 reads resolution and node-linker
settings from `pnpm-workspace.yaml`; the legacy `package.json#pnpm` field is
intentionally absent. The adjacent `.npmrc` retains the originally selected
`node-linker=isolated` fixture declaration for earlier consumers, while the
workspace file is the effective pnpm 12 configuration. The initial Node Base facade implementation and direct Runtime/host-ABI API tests are tracked in M2 OGM-101. End-to-end execution of the debug and strip-ansi package sources is a separate M4 consumer acceptance in OGM-79, gated by the ECMAScript semantics owned by OGM-74. Full browser/runtime acceptance is performed only on the integrated promotion candidate, not on a feature PR.
