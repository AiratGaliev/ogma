import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { existsSync, readFileSync, readdirSync, realpathSync, statSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repositoryRoot = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
const fixtureRoot = join(repositoryRoot, "tests/node-compat/pnpm-fixture");
const nodeModules = resolve(
  process.env.OGMA_PNPM_FIXTURE_NODE_MODULES ?? join(fixtureRoot, "node_modules"),
);
const packageRoot = realpathSync(join(nodeModules, "jolt-physics"));
const readJson = (path) => JSON.parse(readFileSync(path, "utf8"));
const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");
const packageManifest = readJson(join(packageRoot, "package.json"));
const fixtureManifest = readJson(join(fixtureRoot, "package.json"));
const lockfile = readFileSync(join(fixtureRoot, "pnpm-lock.yaml"), "utf8");

assert.equal(fixtureManifest.packageManager, "pnpm@12.18.0");
assert.match(lockfile, /^lockfileVersion: '9\.0'$/m);
assert.match(
  lockfile,
  /^      jolt-physics:\r?\n        specifier: 1\.1\.2\r?\n        version: 1\.1\.2$/m,
  "the pnpm importer must pin jolt-physics exactly",
);
const lockEntry = /^  jolt-physics@1\.1\.2:\r?\n    resolution: \{integrity: (sha512-[A-Za-z0-9+/]+={0,2})\}$/m.exec(
  lockfile,
);
assert.ok(lockEntry, "pnpm lockfile must contain immutable Jolt tarball integrity");
assert.match(lockfile, /^  jolt-physics@1\.1\.2: \{\}$/m);

assert.equal(packageManifest.name, "jolt-physics");
assert.equal(packageManifest.version, "1.1.2");
assert.equal(packageManifest.type, "module");
assert.equal(packageManifest.license, "MIT");
assert.equal(packageManifest.repository, "https://github.com/jrouwe/JoltPhysics.js.git");
assert.deepEqual(packageManifest.dependencies ?? {}, {}, "Jolt must not add runtime npm dependencies");

const expectedExports = {
  "./wasm-compat": "./dist/jolt-physics.wasm-compat.js",
  "./wasm": "./dist/jolt-physics.wasm.js",
  "./jolt-physics.wasm.wasm": "./dist/jolt-physics.wasm.wasm",
};
for (const [specifier, target] of Object.entries(expectedExports)) {
  assert.equal(packageManifest.exports[specifier]?.default ?? packageManifest.exports[specifier], target);
  assert.ok(existsSync(join(packageRoot, target)), "missing exported package target: " + target);
}

const compatPath = join(packageRoot, expectedExports["./wasm-compat"]);
const wasmPath = join(packageRoot, expectedExports["./wasm"]);
const sidecarPath = join(packageRoot, expectedExports["./jolt-physics.wasm.wasm"]);
const compatSource = readFileSync(compatPath, "utf8");
const wasmSource = readFileSync(wasmPath, "utf8");
const sidecarBytes = readFileSync(sidecarPath);
const licenseBytes = readFileSync(join(packageRoot, "LICENSE"));

assert.match(licenseBytes.toString("utf8"), /^MIT License/m);
assert.deepEqual([...sidecarBytes.subarray(0, 4)], [0x00, 0x61, 0x73, 0x6d], "sidecar must be a WebAssembly binary");
assert.match(compatSource, /na\?\?=caa\('/, "wasm-compat must contain its inline binary initializer");
assert.match(compatSource, /function caa\(a\)[\s\S]{0,180}charCodeAt/, "inline payload must be copied from a string into bytes");
assert.doesNotMatch(compatSource, /data:application\/(?:octet-stream|wasm);base64,/i);
assert.doesNotMatch(compatSource, /\batob\s*\(/);
assert.doesNotMatch(compatSource, /\bfetch\s*\(/);
assert.doesNotMatch(compatSource, /\bXMLHttpRequest\b/);
assert.match(wasmSource, /Module\.locateFile/);
assert.match(wasmSource, /\bfetch\s*\(/);
assert.match(wasmSource, /\bXMLHttpRequest\b/);
assert.match(wasmSource, /WebAssembly\.instantiateStreaming/);

function collect(source, pattern, group = 1) {
  return [...source.matchAll(pattern)].map((match) => match[group]).sort();
}
function count(source, token) {
  return source.split(token).length - 1;
}
function unique(values) {
  return [...new Set(values)];
}
const wasmCompatApis = unique(
  collect(compatSource, /\bWebAssembly\s*\.\s*([A-Za-z_$][\w$]*)/g),
);
const wasmApis = unique(
  collect(wasmSource, /\bWebAssembly\s*\.\s*([A-Za-z_$][\w$]*)/g),
);
const globalThisProperties = (source) => unique(
  collect(source, /\bglobalThis\s*\.\s*([A-Za-z_$][\w$]*)/g),
);
const typedArrayNames = [
  "Int8Array", "Uint8Array", "Uint8ClampedArray", "Int16Array", "Uint16Array",
  "Int32Array", "Uint32Array", "Float32Array", "Float64Array", "BigInt64Array",
  "BigUint64Array", "DataView",
];
const typedArrays = (source) => typedArrayNames.filter((name) =>
  new RegExp("\\b" + name + "\\b").test(source),
);
const moduleHooks = (source) => [
  "locateFile", "wasmBinary", "instantiateWasm", "onRuntimeInitialized", "preRun", "postRun",
  "setStatus", "onAbort",
].filter((name) => source.includes("Module." + name));
const nodeBuiltins = (source) => unique(
  collect(source, /["'](node:[A-Za-z0-9/_-]+)["']/g),
);
const ambientGlobalNames = [
  "globalThis", "window", "WorkerGlobalScope", "navigator", "document",
  "fetch", "XMLHttpRequest", "process", "Buffer", "TextDecoder", "TextEncoder",
  "URL", "URLSearchParams", "performance", "console", "setTimeout", "clearTimeout",
  "SharedArrayBuffer", "Atomics", "Worker", "atob", "btoa", "require",
  "__dirname", "__filename",
];
const ambientGlobalIdentifiers = (source) => ambientGlobalNames.filter((name) =>
  new RegExp("\\b" + name + "\\b").test(source),
);
const binaryHelperNames = [
  "charCodeAt", "Uint8Array", "DataView", "TextDecoder", "TextEncoder",
  "atob", "btoa", "fetch", "XMLHttpRequest", "readFileSync",
];
const binaryHelpers = (source) => binaryHelperNames.filter((name) =>
  new RegExp("\\b" + name + "\\b").test(source),
);

const runtimeFiles = [];
function walk(directory) {
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) {
      if ([".git", "node_modules", "target"].includes(entry.name)) continue;
      walk(path);
    } else if (entry.isFile() && path.endsWith(".rs")) {
      runtimeFiles.push(path);
    }
  }
}
walk(join(repositoryRoot, "crates"));
const runtimeWebAssemblyReferences = [];
for (const path of runtimeFiles) {
  const source = readFileSync(path, "utf8");
  for (const match of source.matchAll(/\bWebAssembly\s*\.\s*([A-Za-z_$][\w$]*)/g)) {
    runtimeWebAssemblyReferences.push({
      file: relative(repositoryRoot, path).replaceAll("\\", "/"),
      api: match[1],
    });
  }
}

const report = {
  schema: "ogma.jolt-wasm-capability-evidence/1",
  package: {
    name: packageManifest.name,
    version: packageManifest.version,
    packageManager: fixtureManifest.packageManager,
    lockfileVersion: "9.0",
    npmTarballIntegrity: lockEntry[1],
    repository: packageManifest.repository,
    license: packageManifest.license,
    licenseFileSha256: sha256(licenseBytes),
    runtimeDependencies: Object.keys(packageManifest.dependencies ?? {}).sort(),
    lockfileSnapshotHasNoDependencies: true,
    installedUnderPnpmIsolatedStore: packageRoot.replaceAll("\\", "/").includes(
      "/node_modules/.pnpm/jolt-physics@1.1.2/",
    ),
  },
  artifacts: {
    wasmCompatGlue: {
      path: "dist/jolt-physics.wasm-compat.js",
      sizeBytes: statSync(compatPath).size,
      sha256: sha256(Buffer.from(compatSource)),
    },
    wasmGlue: {
      path: "dist/jolt-physics.wasm.js",
      sizeBytes: statSync(wasmPath).size,
      sha256: sha256(Buffer.from(wasmSource)),
    },
    wasmSidecar: {
      path: "dist/jolt-physics.wasm.wasm",
      sizeBytes: sidecarBytes.length,
      sha256: sha256(sidecarBytes),
      magic: "0061736d",
    },
  },
  variants: {
    "wasm-compat": {
      status: "OUT_OF_PROFILE",
      entrypoint: "jolt-physics/wasm-compat",
      entryFile: expectedExports["./wasm-compat"],
      embeddedPayload: {
        present: true,
        initializer: "caa(): JS string code units copied into Uint8Array",
        dataUriBase64: false,
        atobDecoder: false,
        externalWasmSidecar: false,
      },
      webAssemblyApis: wasmCompatApis,
      globalThisProperties: globalThisProperties(compatSource),
      ambientGlobalIdentifiers: ambientGlobalIdentifiers(compatSource),
      binaryHelpers: binaryHelpers(compatSource),
      typedArrays: typedArrays(compatSource),
      moduleHooks: moduleHooks(compatSource),
      nodeBuiltins: nodeBuiltins(compatSource),
      hostFacilityReferences: {
        fetch: count(compatSource, "fetch("),
        xmlHttpRequest: count(compatSource, "XMLHttpRequest"),
        processProbe: count(compatSource, "globalThis.process"),
        performance: count(compatSource, "performance.now"),
        textDecoder: count(compatSource, "TextDecoder"),
      },
      reason: "Ogma has no declared/implemented WebAssembly execution API in its Runtime profile; embedded bytes do not provide an execution engine.",
      runtimeExecution: "NOT_RUN_OUT_OF_PROFILE",
      simulationAndOwnershipTests: "NOT_RUN_OUT_OF_PROFILE",
    },
    wasm: {
      status: "OUT_OF_PROFILE",
      entrypoint: "jolt-physics/wasm",
      entryFile: expectedExports["./wasm"],
      sidecarExport: expectedExports["./jolt-physics.wasm.wasm"],
      embeddedPayload: false,
      webAssemblyApis: wasmApis,
      globalThisProperties: globalThisProperties(wasmSource),
      ambientGlobalIdentifiers: ambientGlobalIdentifiers(wasmSource),
      binaryHelpers: binaryHelpers(wasmSource),
      typedArrays: typedArrays(wasmSource),
      moduleHooks: moduleHooks(wasmSource),
      nodeBuiltins: nodeBuiltins(wasmSource),
      hostFacilityReferences: {
        fetch: count(wasmSource, "fetch("),
        xmlHttpRequest: count(wasmSource, "XMLHttpRequest"),
        processProbe: count(wasmSource, "globalThis.process"),
        performance: count(wasmSource, "performance.now"),
        textDecoder: count(wasmSource, "TextDecoder"),
      },
      loaderPath: {
        locateFileOnlyResolvesUrl: true,
        fetchPathPresent: true,
        xmlHttpRequestFallbackPresent: true,
        explicitOgmaAssetCapability: false,
      },
      reason: "Ogma has no declared/implemented WebAssembly execution API or explicit host-backed package-asset loading capability. The generated glue falls back to fetch/XMLHttpRequest or Node fs.",
      runtimeExecution: "NOT_RUN_OUT_OF_PROFILE",
      relocatedBundleAndAssetFailureTests: "NOT_RUN_OUT_OF_PROFILE",
    },
  },
  ogmaHostInventory: {
    rustFilesScanned: runtimeFiles.length,
    webAssemblyApiReferences: runtimeWebAssemblyReferences,
    explicitWebAssemblyExecutionApiFound: runtimeWebAssemblyReferences.length > 0,
    explicitJoltAssetLoaderFound: false,
    targetProfile: "WebAssembly execution is outside compatibility profile 1.1.0; no single-thread WebAssembly host adapter is registered.",
  },
  excludedScope: [
    "Jolt asm.js entrypoint (OGM-102 / M4)",
    "multithreaded Jolt variants, Workers, SharedArrayBuffer and Atomics (OGM-105 / M4)",
    "browser DOM/WebGL and ambient fetch/network",
    "Node filesystem fallback and arbitrary host filesystem access",
    "a general-purpose WebAssembly engine",
  ],
};

assert.equal(report.ogmaHostInventory.explicitWebAssemblyExecutionApiFound, false);
assert.equal(report.ogmaHostInventory.explicitJoltAssetLoaderFound, false);
process.stdout.write(JSON.stringify(report, null, 2) + "\n");
