//! End-to-end command-line integration tests for the persisted M1 compilation unit.

use ogma_compiler::compile_to_bytecode;
use ogma_embedding::{
    Engine, EngineConfig, ExecutionRequest, ModuleResolver, ModuleResolverError, ResolvedModule,
};
use ogma_frontend::{ParseGoal, ParseMode, ParseRequestOptions, SourceFile, parse};
use oxc_allocator::Allocator;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
use std::process::{Command, Output};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let id = NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ogma-cli-test-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args(args)
        .output()
        .expect("run ogma subprocess")
}

fn compile(source: &Path, output: &Path, mode: Option<&str>) -> Output {
    let source = source.to_string_lossy();
    let output = output.to_string_lossy();
    let mut args = vec!["compile", source.as_ref(), "-o", output.as_ref()];
    if let Some(mode) = mode {
        args.push(mode);
    }
    cli(&args)
}

#[test]
fn script_compile_inspect_and_run_use_a_persisted_ogmb_artifact() {
    let directory = TestDirectory::new();
    let source = directory.path().join("main.js");
    let artifact = directory.path().join("program.ogmb");
    fs::write(
        &source,
        "function add(value) { return value + 2; }\nlet value = add(40);\n",
    )
    .expect("write source");

    let compiled = compile(&source, &artifact, None);
    assert!(
        compiled.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    assert!(artifact.is_file());
    assert!(artifact.metadata().expect("artifact metadata").len() > 48);

    let inspected = cli(&["inspect", artifact.to_str().expect("UTF-8 path")]);
    assert!(
        inspected.status.success(),
        "inspect failed: {}",
        String::from_utf8_lossy(&inspected.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&inspected.stdout).expect("inspection JSON");
    assert_eq!(report["container"]["format"], "ogma.ogmb");
    assert_eq!(report["container"]["version"], "1.0");
    assert_eq!(report["execution_model"], "register");
    assert!(report["container"]["instructions"].as_u64().unwrap() > 0);
    assert!(report["source"]["files"].as_array().is_some());
    assert!(
        report["compilation_unit"]["function_count"]
            .as_u64()
            .unwrap()
            > 1
    );

    let executed = cli(&[
        "run",
        artifact.to_str().expect("UTF-8 path"),
        "--heap-bytes",
        "1048576",
        "--stack-bytes",
        "1048576",
        "--call-depth",
        "64",
        "--fuel",
        "500000",
        "--timeout-ms",
        "10000",
        "--job-capacity",
        "128",
    ]);
    assert!(
        executed.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&executed.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&executed.stdout).expect("run JSON");
    assert_eq!(result["completion"], "return");
}

#[test]
fn esm_entry_graph_supports_relative_imports_cycles_and_live_bindings() {
    let directory = TestDirectory::new();
    let entry = directory.path().join("entry.mjs");
    let dependency = directory.path().join("dependency.mjs");
    let artifact = directory.path().join("entry.ogmb");
    fs::write(
        &entry,
        r#"import { value, increment, readyState } from "./dependency.mjs";
export let ready = false;
increment();
ready = true;
export const result = value + 1;
export const observedReady = readyState();
"#,
    )
    .expect("write entry module");
    fs::write(
        &dependency,
        r#"import { ready } from "./entry.mjs";
export let value = 40;
export function increment() { value = value + 2; }
export function readyState() { return ready; }
"#,
    )
    .expect("write dependency");

    let compiled = compile(&entry, &artifact, None);
    assert!(
        compiled.status.success(),
        "module compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let inspected = cli(&["inspect", artifact.to_str().expect("UTF-8 path")]);
    assert!(inspected.status.success());
    let inspection: serde_json::Value =
        serde_json::from_slice(&inspected.stdout).expect("inspection JSON");
    assert_eq!(
        inspection["compilation_unit"]["module"]["imports"][0]["specifier"],
        "./dependency.mjs"
    );
    assert_eq!(inspection["compilation_unit"]["dependency_module_count"], 1);
    assert_eq!(
        inspection["compilation_unit"]["source"]["path"],
        "entry.mjs"
    );
    assert_eq!(
        inspection["compilation_unit"]["dependencies"][0]["source"]["path"],
        "dependency.mjs"
    );

    let executed = cli(&["run", artifact.to_str().expect("UTF-8 path")]);
    assert!(
        executed.status.success(),
        "ESM run failed: {}",
        String::from_utf8_lossy(&executed.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&executed.stdout).expect("run JSON");
    assert_eq!(result["completion"], "evaluated");
    assert_eq!(result["modules"].as_array().map(Vec::len), Some(2));
    assert_eq!(result["exports"]["result"].as_f64(), Some(43.0));
    assert_eq!(result["exports"]["ready"].as_bool(), Some(true));
    assert_eq!(result["exports"]["observedReady"].as_bool(), Some(true));

    let direct_result = evaluate_with_public_embedding_api(&entry, &dependency);
    assert_eq!(result["exports"]["result"].as_f64(), Some(direct_result));

    fs::remove_file(&entry).expect("remove entry source after compilation");
    fs::remove_file(&dependency).expect("remove dependency source after compilation");
    let offline_run = cli(&["run", artifact.to_str().expect("UTF-8 path")]);
    assert!(
        offline_run.status.success(),
        "persisted ESM compilation unit depended on source files: {}",
        String::from_utf8_lossy(&offline_run.stderr)
    );
    let offline_result: serde_json::Value =
        serde_json::from_slice(&offline_run.stdout).expect("offline run JSON");
    assert_eq!(offline_result["exports"]["result"].as_f64(), Some(43.0));
    assert_eq!(
        offline_result["exports"]["observedReady"].as_bool(),
        Some(true)
    );
}

#[test]
fn standalone_verified_ogmb_without_cli_sidecar_remains_runnable() {
    let directory = TestDirectory::new();
    let source = directory.path().join("main.js");
    let artifact = directory.path().join("standalone.ogmb");
    fs::write(&source, "let value = 40 + 2;\n").expect("write source");
    let compiled = compile(&source, &artifact, None);
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    fs::remove_dir_all(artifact.with_file_name("standalone.ogmb.d"))
        .expect("remove compilation-unit sidecar");

    let result = cli(&["run", artifact.to_str().expect("UTF-8 path")]);
    assert!(
        result.status.success(),
        "standalone OGMB failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn configured_heap_quota_is_enforced_by_the_production_runtime() {
    let directory = TestDirectory::new();
    let source = directory.path().join("allocate.js");
    let artifact = directory.path().join("allocate.ogmb");
    fs::write(
        &source,
        "let result = \"this string must be allocated in the Runtime heap\";\n",
    )
    .expect("write allocating source");
    let compiled = compile(&source, &artifact, None);
    assert!(
        compiled.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let result = cli(&[
        "run",
        artifact.to_str().expect("UTF-8 path"),
        "--heap-bytes",
        "1",
    ]);
    assert_eq!(
        result.status.code(),
        Some(6),
        "one-byte heap quota was not enforced: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn malformed_and_unsupported_artifacts_are_rejected_before_runtime_execution() {
    let directory = TestDirectory::new();
    let source = directory.path().join("main.js");
    let artifact = directory.path().join("program.ogmb");
    let corrupt = directory.path().join("corrupt.ogmb");
    fs::write(&source, "let value = 1;\n").expect("write source");
    let compiled = compile(&source, &artifact, None);
    assert!(compiled.status.success());
    let bytes = fs::read(&artifact).expect("read artifact");
    fs::write(&corrupt, &bytes[..bytes.len().min(20)]).expect("write truncated artifact");
    let empty = directory.path().join("empty.ogmb");
    fs::write(&empty, []).expect("write empty artifact");

    let empty_run = cli(&["run", empty.to_str().expect("UTF-8 path")]);
    assert_eq!(empty_run.status.code(), Some(5));
    let empty_inspect = cli(&["inspect", empty.to_str().expect("UTF-8 path")]);
    assert_eq!(empty_inspect.status.code(), Some(5));

    let result = cli(&["run", corrupt.to_str().expect("UTF-8 path")]);
    assert_eq!(result.status.code(), Some(5));
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("container.truncated_header"),
        "unexpected diagnostic: {}",
        String::from_utf8_lossy(&result.stderr)
    );

    let mut unsupported = bytes;
    unsupported[4..6].copy_from_slice(&2_u16.to_le_bytes());
    let unsupported_path = directory.path().join("unsupported.ogmb");
    fs::write(&unsupported_path, unsupported).expect("write unsupported version");
    let result = cli(&["run", unsupported_path.to_str().expect("UTF-8 path")]);
    assert_eq!(result.status.code(), Some(5));

    let mut unsupported_features = fs::read(&artifact).expect("read valid artifact");
    let feature_flags = u64::from_le_bytes(
        unsupported_features[12..20]
            .try_into()
            .expect("feature flag header"),
    );
    unsupported_features[12..20].copy_from_slice(&(feature_flags | (1_u64 << 63)).to_le_bytes());
    let feature_path = directory.path().join("unsupported-features.ogmb");
    fs::write(&feature_path, unsupported_features).expect("write unsupported feature artifact");
    let result = cli(&["run", feature_path.to_str().expect("UTF-8 path")]);
    assert_eq!(result.status.code(), Some(5));
}

#[test]
fn compilation_unit_rejects_helper_path_traversal_before_reading_outside_files() {
    let directory = TestDirectory::new();
    let source = directory.path().join("main.js");
    let artifact = directory.path().join("program.ogmb");
    fs::write(
        &source,
        "function add(value) { return value + 2; }\nlet value = add(40);\n",
    )
    .expect("write source");
    let compiled = compile(&source, &artifact, None);
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let sidecar = artifact.with_file_name("program.ogmb.d");
    let manifest_path = sidecar.join("unit.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).expect("read unit manifest"))
            .expect("parse unit manifest");
    let functions = manifest["functions"]
        .as_array_mut()
        .expect("functions array");
    let helper = functions
        .iter_mut()
        .find(|item| item["file"].is_string())
        .expect("helper artifact");
    helper["file"] = serde_json::Value::String("../outside.ogmb".to_owned());
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("encode manifest"),
    )
    .expect("tamper manifest");

    let inspected = cli(&["inspect", artifact.to_str().expect("UTF-8 path")]);
    assert_eq!(inspected.status.code(), Some(5));
    assert!(
        String::from_utf8_lossy(&inspected.stderr).contains("unsafe helper artifact path"),
        "unexpected diagnostic: {}",
        String::from_utf8_lossy(&inspected.stderr)
    );
}

#[test]
fn module_compilation_rejects_imports_that_escape_the_entry_directory() {
    let directory = TestDirectory::new();
    let entry_directory = directory.path().join("entry");
    fs::create_dir_all(&entry_directory).expect("create entry directory");
    let entry = entry_directory.join("entry.mjs");
    let outside = directory.path().join("outside.mjs");
    let artifact = directory.path().join("escaped.ogmb");
    fs::write(&entry, "import \"../outside.mjs\";\n").expect("write entry");
    fs::write(&outside, "export default 1;\n").expect("write outside dependency");

    let result = compile(&entry, &artifact, None);
    assert_eq!(result.status.code(), Some(4));
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("outside the entry source directory"),
        "unexpected diagnostic: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!artifact.exists());
}

#[test]
fn compile_failure_keeps_source_location_and_returns_compile_exit_code() {
    let directory = TestDirectory::new();
    let source = directory.path().join("broken.js");
    let artifact = directory.path().join("broken.ogmb");
    fs::write(&source, "const = ;\n").expect("write source");

    let result = compile(&source, &artifact, None);
    assert_eq!(result.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("broken.js:1:"),
        "diagnostic lost source location: {stderr}"
    );
    assert!(!artifact.exists());
}

#[test]
fn runtime_throw_and_instruction_budget_have_distinct_exit_codes() {
    let directory = TestDirectory::new();
    let throwing_source = directory.path().join("throw.js");
    let throwing_artifact = directory.path().join("throw.ogmb");
    fs::write(&throwing_source, "throw 42;\n").expect("write throwing source");
    let compiled = compile(&throwing_source, &throwing_artifact, None);
    assert!(compiled.status.success());

    let thrown = cli(&["run", throwing_artifact.to_str().expect("UTF-8 path")]);
    assert_eq!(thrown.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&thrown.stderr).contains("42"));

    let loop_source = directory.path().join("loop.js");
    let loop_artifact = directory.path().join("loop.ogmb");
    fs::write(&loop_source, "while (true) {}\n").expect("write loop source");
    let compiled = compile(&loop_source, &loop_artifact, None);
    assert!(compiled.status.success());

    let interrupted = cli(&[
        "run",
        loop_artifact.to_str().expect("UTF-8 path"),
        "--fuel",
        "32",
    ]);
    assert_eq!(interrupted.status.code(), Some(7));

    let deadline = cli(&[
        "run",
        loop_artifact.to_str().expect("UTF-8 path"),
        "--timeout-ms",
        "1",
    ]);
    assert_eq!(deadline.status.code(), Some(7));

    let stack_limit = cli(&[
        "run",
        loop_artifact.to_str().expect("UTF-8 path"),
        "--stack-bytes",
        "1",
    ]);
    assert_eq!(stack_limit.status.code(), Some(7));
}

#[test]
fn configured_call_depth_is_enforced_by_the_production_runtime() {
    let directory = TestDirectory::new();
    let source = directory.path().join("recursive.js");
    let artifact = directory.path().join("recursive.ogmb");
    fs::write(
        &source,
        "function recurse(value) { return recurse(value + 1); }\nrecurse(0);\n",
    )
    .expect("write recursive source");
    let compiled = compile(&source, &artifact, None);
    assert!(
        compiled.status.success(),
        "recursive compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let result = cli(&[
        "run",
        artifact.to_str().expect("UTF-8 path"),
        "--call-depth",
        "4",
    ]);
    assert_eq!(result.status.code(), Some(7));
}

#[test]
fn promise_job_call_depth_limit_uses_interrupted_exit_code() {
    let directory = TestDirectory::new();
    let source = directory.path().join("promise-recursion.js");
    let artifact = directory.path().join("promise-recursion.ogmb");
    fs::write(
        &source,
        "function recurse(value) { return recurse(value + 1); }\nPromise.resolve(0).then(function () { recurse(0); });\n",
    )
    .expect("write Promise callback source");

    let compiled = compile(&source, &artifact, None);
    assert!(
        compiled.status.success(),
        "Promise callback compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let result = cli(&[
        "run",
        artifact.to_str().expect("UTF-8 path"),
        "--call-depth",
        "4",
    ]);
    assert_eq!(
        result.status.code(),
        Some(7),
        "Promise callback call-depth exhaustion must use the interruption exit code: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn promise_job_capacity_is_enforced_by_the_production_runtime() {
    let directory = TestDirectory::new();
    let source = directory.path().join("promise-capacity.js");
    let artifact = directory.path().join("promise-capacity.ogmb");
    fs::write(
        &source,
        "Promise.resolve(0).then(function () {});\nPromise.resolve(1).then(function () {});\n",
    )
    .expect("write Promise queue capacity source");

    let compiled = compile(&source, &artifact, None);
    assert!(
        compiled.status.success(),
        "Promise capacity fixture compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let result = cli(&[
        "run",
        artifact.to_str().expect("UTF-8 path"),
        "--job-capacity",
        "1",
    ]);
    assert_eq!(
        result.status.code(),
        Some(6),
        "a second pending PromiseJob must exceed the one-job Runtime capacity: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn zero_runtime_limits_are_rejected_before_execution() {
    let result = cli(&["run", "missing.ogmb", "--job-capacity", "0"]);
    assert_eq!(result.status.code(), Some(2));
}

#[cfg(unix)]
#[test]
fn sigint_requests_cooperative_runtime_cancellation() {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }

    let directory = TestDirectory::new();
    let source = directory.path().join("loop.js");
    let artifact = directory.path().join("loop.ogmb");
    fs::write(&source, "while (true) {}\n").expect("write loop source");
    let compiled = compile(&source, &artifact, None);
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let started = Instant::now();
    let child = Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args([
            "run",
            artifact.to_str().expect("UTF-8 path"),
            "--fuel",
            "999999999999",
            "--timeout-ms",
            "10000",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ogma process");
    thread::sleep(Duration::from_millis(150));
    let sent = unsafe { kill(child.id() as i32, 2) };
    assert_eq!(sent, 0, "failed to send SIGINT to ogma process");
    let output = child.wait_with_output().expect("wait for ogma");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "SIGINT cancellation did not stop the process promptly"
    );
    assert_eq!(
        output.status.code(),
        Some(7),
        "SIGINT was not converted to Runtime cancellation: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn module_identity(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).expect("module is below graph root");
    let stable_path = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    format!(
        "source_{}",
        ogma_bytecode::sha256_hex(stable_path.as_bytes())
    )
}

fn compile_module(root: &Path, path: &Path) -> ResolvedModule {
    let canonical = fs::canonicalize(path).expect("canonical module path");
    let identity = module_identity(root, &canonical);
    let uri = format!("memory:///cli/{identity}/source.js");
    let text = fs::read_to_string(&canonical).expect("read module source");
    let source = SourceFile::new(identity, uri, None, text).expect("source metadata");
    let allocator = Allocator::default();
    let parsed = parse(
        &allocator,
        &source,
        ParseRequestOptions {
            goal: ParseGoal::Module,
            mode: ParseMode::Sloppy,
        },
    )
    .expect("parse module");
    let compiled = compile_to_bytecode(&parsed).expect("compile module");
    ResolvedModule {
        descriptor: compiled.module.expect("module descriptor"),
        artifacts: compiled
            .functions
            .into_iter()
            .map(|item| item.artifact.bytes)
            .collect(),
    }
}

struct DirectResolver {
    root: PathBuf,
    modules: HashMap<String, ResolvedModule>,
    sources: HashMap<String, PathBuf>,
}

impl ModuleResolver for DirectResolver {
    fn resolve(
        &mut self,
        referrer_module_id: &str,
        specifier: &str,
    ) -> Result<String, ModuleResolverError> {
        if !(specifier.starts_with("./") || specifier.starts_with("../")) {
            return Err(ModuleResolverError::new(
                "test resolver accepts relative paths only",
            ));
        }
        let referrer = self
            .sources
            .get(referrer_module_id)
            .ok_or_else(|| ModuleResolverError::new("unknown referrer identity"))?;
        let candidate = referrer.parent().expect("referrer parent").join(specifier);
        let canonical = fs::canonicalize(&candidate)
            .map_err(|error| ModuleResolverError::new(error.to_string()))?;
        if !canonical.starts_with(&self.root) {
            return Err(ModuleResolverError::new("module escapes test root"));
        }
        Ok(module_identity(&self.root, &canonical))
    }

    fn load(&mut self, module_id: &str) -> Result<ResolvedModule, ModuleResolverError> {
        self.modules
            .get(module_id)
            .cloned()
            .ok_or_else(|| ModuleResolverError::new(format!("unknown test module {module_id}")))
    }
}

fn evaluate_with_public_embedding_api(entry: &Path, dependency: &Path) -> f64 {
    let entry = fs::canonicalize(entry).expect("entry canonical path");
    let dependency = fs::canonicalize(dependency).expect("dependency canonical path");
    let root = entry.parent().expect("entry parent").to_path_buf();
    let entry_module = compile_module(&root, &entry);
    let dependency_module = compile_module(&root, &dependency);
    let entry_id = entry_module.descriptor.id.clone();
    let dependency_id = dependency_module.descriptor.id.clone();
    let mut resolver = DirectResolver {
        root,
        modules: HashMap::from([
            (entry_id.clone(), entry_module),
            (dependency_id.clone(), dependency_module),
        ]),
        sources: HashMap::from([
            (entry_id.clone(), entry.clone()),
            (dependency_id, dependency.clone()),
        ]),
    };
    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");
    let report = context
        .evaluate_module_graph(&entry_id, &mut resolver, ExecutionRequest::default())
        .expect("evaluate module graph through embedding API");
    assert_eq!(report.failure, None);
    let jobs = context
        .run_promise_jobs_until_idle(Some(1024))
        .expect("pump jobs");
    assert_eq!(jobs.outcome, ogma_embedding::JobPumpOutcome::Idle);
    let handle = context
        .read_module_export(&entry_id, "result")
        .expect("read result export");
    let value = context.resolve(handle).expect("resolve result export");
    let number = value.as_number().expect("numeric result export");
    context.release(handle).expect("release export root");
    number
}

#[test]
fn typescript_type_erasure_uses_the_production_compiler_and_runtime() {
    let directory = TestDirectory::new();
    let source = directory.path().join("main.ts");
    let artifact = directory.path().join("program.ogmb");
    fs::write(
        &source,
        include_str!("../../../tests/typescript/fixtures/type-erasure.ts"),
    )
    .expect("write TypeScript source");

    let compiled = compile(&source, &artifact, None);
    assert!(
        compiled.status.success(),
        "TypeScript compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let inspected = cli(&["inspect", artifact.to_str().expect("UTF-8 path")]);
    assert!(
        inspected.status.success(),
        "inspect failed: {}",
        String::from_utf8_lossy(&inspected.stderr)
    );
    let inspection: serde_json::Value =
        serde_json::from_slice(&inspected.stdout).expect("inspection JSON");
    assert_eq!(inspection["compilation_unit"]["dependency_module_count"], 0);
    assert!(
        inspection["compilation_unit"]["module"]["imports"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let executed = cli(&["run", artifact.to_str().expect("UTF-8 path")]);
    assert!(
        executed.status.success(),
        "TypeScript Runtime execution failed: {}",
        String::from_utf8_lossy(&executed.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&executed.stdout).expect("run JSON");
    assert_eq!(result["completion"], "evaluated");
    assert_eq!(result["exports"]["result"].as_f64(), Some(42.0));
}

#[test]
fn tsx_without_jsx_uses_the_same_type_erasure_pipeline() {
    let directory = TestDirectory::new();
    let source = directory.path().join("main.tsx");
    let artifact = directory.path().join("program.ogmb");
    fs::write(
        &source,
        include_str!("../../../tests/typescript/fixtures/tsx-type-erasure.tsx"),
    )
    .expect("write TSX source");

    let compiled = compile(&source, &artifact, None);
    assert!(
        compiled.status.success(),
        "TSX type-erasure compile failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let executed = cli(&["run", artifact.to_str().expect("UTF-8 path")]);
    assert!(
        executed.status.success(),
        "TSX Runtime execution failed: {}",
        String::from_utf8_lossy(&executed.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&executed.stdout).expect("run JSON");
    assert_eq!(result["exports"]["marker"].as_f64(), Some(7.0));
}

#[test]
fn unsupported_typescript_runtime_syntax_fails_with_stable_diagnostic_codes() {
    let cases = [
        (
            "unsupported-enum.ts",
            include_str!("../../../tests/typescript/fixtures/unsupported-enum.ts"),
            "typescript.enum_runtime_not_supported",
            "1:1",
        ),
        (
            "unsupported-namespace.ts",
            include_str!("../../../tests/typescript/fixtures/unsupported-namespace.ts"),
            "typescript.namespace_runtime_not_supported",
            "1:1",
        ),
        (
            "unsupported-parameter-property.ts",
            include_str!("../../../tests/typescript/fixtures/unsupported-parameter-property.ts"),
            "typescript.parameter_property_not_supported",
            "1:25",
        ),
        (
            "unsupported-decorator.ts",
            include_str!("../../../tests/typescript/fixtures/unsupported-decorator.ts"),
            "typescript.decorators_not_supported",
            "1:1",
        ),
        (
            "unsupported-jsx.tsx",
            include_str!("../../../tests/typescript/fixtures/unsupported-jsx.tsx"),
            "typescript.jsx_requires_external_transform",
            "1:14",
        ),
        (
            "unsupported-import-equals.ts",
            include_str!("../../../tests/typescript/fixtures/unsupported-import-equals.ts"),
            "typescript.import_equals_not_supported",
            "1:1",
        ),
        (
            "unsupported-export-assignment.ts",
            include_str!("../../../tests/typescript/fixtures/unsupported-export-assignment.ts"),
            "typescript.export_assignment_not_supported",
            "2:1",
        ),
    ];
    for (name, contents, expected_code, expected_position) in cases {
        let directory = TestDirectory::new();
        let source = directory.path().join(name);
        let artifact = directory.path().join("rejected.ogmb");
        fs::write(&source, contents).expect("write unsupported fixture");
        let result = compile(&source, &artifact, None);
        assert_eq!(
            result.status.code(),
            Some(4),
            "{name} should fail as a source compilation error: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains(expected_code),
            "{name}: missing {expected_code}: {stderr}"
        );
        assert!(
            stderr.contains(&format!(":{expected_position}: error")),
            "{name}: expected source location {expected_position}: {stderr}"
        );
        assert!(
            !artifact.exists(),
            "{name}: rejected source must not leave an artifact"
        );
    }
}

#[test]
fn declaration_files_are_not_executable_compile_inputs() {
    let directory = TestDirectory::new();
    for extension in ["d.ts", "d.mts", "d.cts"] {
        let source = directory.path().join(format!("types.{extension}"));
        let artifact = directory.path().join(format!("types-{extension}.ogmb"));
        fs::write(&source, "export interface Shape { value: number }\n")
            .expect("write declaration file");

        let result = compile(&source, &artifact, None);
        assert!(
            !result.status.success(),
            "{extension} must not compile as an executable entry point"
        );
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("declaration files"),
            "{extension}: missing declaration-file rejection diagnostic"
        );
        assert!(
            !artifact.exists(),
            "{extension}: declaration input must not produce an artifact"
        );
    }
}

fn compile_with_rust_emission(source: &Path, output: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ogma"))
        .args([
            "compile",
            source.to_str().expect("UTF-8 source path"),
            "-o",
            output.to_str().expect("UTF-8 output path"),
            "--emit",
            "rust",
        ])
        .output()
        .expect("run ogma Rust emission")
}

#[test]
fn rust_emission_generates_deterministic_wrappers_for_every_compilation_unit_artifact() {
    let directory = TestDirectory::new();
    let source = directory.path().join("entry.mjs");
    let first_output = directory.path().join("first").join("program.ogmb");
    let second_output = directory.path().join("second").join("program.ogmb");
    fs::write(
        &source,
        r#"import { answer } from "./dependency.mjs";
export const result = answer + 1;
"#,
    )
    .expect("write ESM entry");
    fs::write(
        directory.path().join("dependency.mjs"),
        "export const answer = 41;\n",
    )
    .expect("write ESM dependency");

    let first = compile_with_rust_emission(&source, &first_output);
    assert!(
        first.status.success(),
        "Rust emission failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = compile_with_rust_emission(&source, &second_output);
    assert!(
        second.status.success(),
        "repeated Rust emission failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );

    let first_json: serde_json::Value =
        serde_json::from_slice(&first.stdout).expect("first compile JSON");
    let second_json: serde_json::Value =
        serde_json::from_slice(&second.stdout).expect("second compile JSON");
    let first_sources = first_json["rust_sources"]
        .as_array()
        .expect("Rust source output list");
    let second_sources = second_json["rust_sources"]
        .as_array()
        .expect("repeated Rust source output list");
    assert!(
        first_sources.len() >= 2,
        "entry and dependency wrappers emitted"
    );
    assert_eq!(first_sources.len(), second_sources.len());
    assert_eq!(
        first_json["functions"], second_json["functions"],
        "compilation-unit function count is stable"
    );

    let first_bytes = fs::read(&first_output).expect("first canonical OGMB");
    let second_bytes = fs::read(&second_output).expect("second canonical OGMB");
    assert_eq!(first_bytes, second_bytes, "OGMB bytes are deterministic");

    let first_root = fs::canonicalize(first_output.parent().expect("first output directory"))
        .expect("canonicalize first output directory");
    let second_root = fs::canonicalize(second_output.parent().expect("second output directory"))
        .expect("canonicalize second output directory");
    for (first_path, second_path) in first_sources.iter().zip(second_sources) {
        let first_path =
            fs::canonicalize(PathBuf::from(first_path.as_str().expect("first Rust path")))
                .expect("canonicalize first Rust source");
        let second_path = fs::canonicalize(PathBuf::from(
            second_path.as_str().expect("second Rust path"),
        ))
        .expect("canonicalize second Rust source");
        let first_relative = first_path
            .strip_prefix(&first_root)
            .expect("first Rust module is inside its output directory");
        let second_relative = second_path
            .strip_prefix(&second_root)
            .expect("second Rust module is inside its output directory");
        assert_eq!(first_relative, second_relative);
        let first_source = fs::read(&first_path).expect("read generated Rust source");
        let second_source = fs::read(&second_path).expect("read repeated Rust source");
        assert_eq!(first_source, second_source, "Rust source is deterministic");
        let rust_source = String::from_utf8(first_source).expect("generated Rust is UTF-8");
        assert!(rust_source.contains("include_bytes!("));
        assert!(rust_source.contains("pub static ARTIFACT_BYTES: &[u8]"));
        let first_artifact =
            fs::read(first_path.with_extension("ogmb")).expect("read first companion artifact");
        let second_artifact =
            fs::read(second_path.with_extension("ogmb")).expect("read repeated companion artifact");
        assert_eq!(
            first_artifact, second_artifact,
            "every companion OGMB artifact is deterministic"
        );
        assert!(
            first_artifact.len() > 48,
            "companion artifact is non-empty and valid-sized"
        );
    }
}

#[test]
fn typescript_rust_emission_reuses_the_canonical_compile_result_and_preserves_diagnostics() {
    let directory = TestDirectory::new();
    let source = directory.path().join("main.ts");
    let rust_artifact = directory.path().join("rust").join("program.ogmb");
    let normal_artifact = directory.path().join("normal").join("program.ogmb");
    fs::write(&source, "export const answer: number = 40 + 2;\n").expect("write TypeScript source");

    let emitted = compile_with_rust_emission(&source, &rust_artifact);
    assert!(
        emitted.status.success(),
        "TypeScript Rust emission failed: {}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    let normal = compile(&source, &normal_artifact, None);
    assert!(
        normal.status.success(),
        "ordinary TypeScript compile failed: {}",
        String::from_utf8_lossy(&normal.stderr)
    );
    assert_eq!(
        fs::read(&rust_artifact).expect("Rust-mode OGMB"),
        fs::read(&normal_artifact).expect("ordinary OGMB"),
        "Rust mode must preserve the canonical compiler artifact"
    );
    assert!(rust_artifact.with_extension("rs").is_file());

    let unsupported_source = directory.path().join("unsupported.ts");
    let normal_rejected = directory.path().join("normal-rejected.ogmb");
    let rust_rejected = directory.path().join("rust-rejected.ogmb");
    fs::write(&unsupported_source, "enum Mode { Fast, Safe }\n")
        .expect("write unsupported TypeScript source");
    let normal_failure = compile(&unsupported_source, &normal_rejected, None);
    let rust_failure = compile_with_rust_emission(&unsupported_source, &rust_rejected);
    assert_eq!(normal_failure.status.code(), Some(4));
    assert_eq!(rust_failure.status.code(), Some(4));
    assert_eq!(normal_failure.stderr, rust_failure.stderr);
    assert!(!normal_rejected.exists());
    assert!(!rust_rejected.exists());
    assert!(!rust_rejected.with_extension("rs").exists());
}

#[test]
fn rust_emission_refuses_to_overwrite_user_authored_rust_source() {
    let directory = TestDirectory::new();
    let source = directory.path().join("program.js");
    let output = directory.path().join("program.ogmb");
    let rust_source = output.with_extension("rs");
    let original = "// user-owned Rust source\nfn main() {}\n";
    fs::write(&source, "globalThis.result = 42;\n").expect("write JavaScript source");
    fs::write(&rust_source, original).expect("write user Rust source");

    let result = compile_with_rust_emission(&source, &output);
    assert_eq!(result.status.code(), Some(4));
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("non-generated Rust source"),
        "unexpected diagnostic: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(fs::read_to_string(&rust_source).unwrap(), original);
    assert!(!output.exists(), "preflight prevents partial OGMB output");
}

#[test]
fn embedded_ogmb_is_compiled_into_a_real_cargo_consumer_and_runs_without_build_inputs() {
    let directory = TestDirectory::new();
    let source = directory.path().join("program.js");
    let consumer = directory.path().join("consumer");
    fs::create_dir_all(&consumer).expect("create Rust consumer");
    let artifact = consumer.join("program.ogmb");
    let rust_source = consumer.join("program.rs");

    fs::write(
        &source,
        "function addOne(value) { return value + 1; }\nglobalThis.result = addOne(41);\n",
    )
    .expect("write JavaScript source");
    let emitted = compile_with_rust_emission(&source, &artifact);
    assert!(
        emitted.status.success(),
        "Rust embedding generation failed: {}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    assert!(rust_source.is_file());
    assert!(artifact.is_file());
    let emitted_json: serde_json::Value =
        serde_json::from_slice(&emitted.stdout).expect("Rust compile JSON");
    let rust_sources = emitted_json["rust_sources"]
        .as_array()
        .expect("generated Rust source paths")
        .iter()
        .map(|path| PathBuf::from(path.as_str().expect("generated Rust path")))
        .collect::<Vec<_>>();
    assert!(
        rust_sources.len() >= 2,
        "the entry and addOne helper must both have Rust wrappers"
    );
    assert_eq!(
        fs::canonicalize(&rust_sources[0]).expect("canonicalize generated entry wrapper"),
        fs::canonicalize(&rust_source).expect("canonicalize expected entry wrapper"),
        "the entry wrapper is emitted first"
    );

    let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("resolve repository root");
    let embedding_crate = repository
        .join("crates/ogma-embedding")
        .canonicalize()
        .expect("resolve public embedding crate");
    let embedding_path =
        serde_json::to_string(&embedding_crate.to_string_lossy()).expect("quote Cargo path");
    fs::write(
        consumer.join("Cargo.toml"),
        format!(
            "[package]\nname = \"ogma-embedding-consumer\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nogma-embedding = {{ path = {embedding_path} }}\n"
        ),
    )
    .expect("write consumer Cargo manifest");
    // The temp consumer is outside the workspace; preserve its lock graph so
    // offline resolution does not need registry metadata for already-locked yanked versions.
    fs::copy(repository.join("Cargo.lock"), consumer.join("Cargo.lock"))
        .expect("seed consumer with the workspace's pinned dependency graph");
    let consumer_src = consumer.join("src");
    fs::create_dir_all(&consumer_src).expect("create consumer source directory");
    let mut consumer_main = String::from(
        "use ogma_embedding::{Engine, EngineConfig, ExecutionRequest};\n\nfn main() {\n",
    );
    for (index, path) in rust_sources.iter().enumerate() {
        let include_path = serde_json::to_string(&path.to_string_lossy())
            .expect("quote generated Rust include path");
        consumer_main.push_str(&format!(
            "mod artifact_{index} {{ include!({include_path}); }}\n"
        ));
    }
    consumer_main.push_str("\n    assert_eq!(artifact_0::OGMB_FORMAT_VERSION, 1);\n");
    consumer_main.push_str("    assert!(!artifact_0::SOURCE_ID.is_empty());\n");
    consumer_main.push_str("    assert!(artifact_0::MODULE_ID.is_none());\n");
    consumer_main
        .push_str("    let engine = Engine::new(EngineConfig::default()).expect(\"Engine\");\n");
    consumer_main.push_str("    let mut runtime = engine.create_runtime().expect(\"Runtime\");\n");
    consumer_main
        .push_str("    let mut context = runtime.create_context().expect(\"embedded Context\");\n");
    let embedded_artifacts = rust_sources
        .iter()
        .enumerate()
        .map(|(index, _)| format!("artifact_{index}::ARTIFACT_BYTES"))
        .collect::<Vec<_>>()
        .join(", ");
    consumer_main.push_str(&format!(
        "    context.load_module([{embedded_artifacts}]).expect(\"load and verify all embedded OGMB artifacts\");\n"
    ));
    consumer_main.push_str("    let entry_id = artifact_0::FUNCTION_ID;\n");
    consumer_main.push_str("    let entry = context.functions().expect(\"embedded functions\").into_iter().find(|item| item.id == entry_id).expect(\"embedded entry function\");\n");
    consumer_main.push_str("    assert_eq!(entry.name, artifact_0::FUNCTION_NAME);\n");
    consumer_main.push_str("    context.execute(entry_id, &[], ExecutionRequest::default()).expect(\"execute embedded artifacts\");\n");
    consumer_main
        .push_str("    let global = context.global_this().expect(\"embedded global object\");\n");
    consumer_main.push_str("    let embedded_result = context.get_property(global, \"result\").expect(\"read embedded side effect\").as_number().expect(\"embedded numeric result\");\n");
    consumer_main.push_str("    assert_eq!(embedded_result, 42.0);\n");
    consumer_main.push_str("    if std::env::args().any(|arg| arg == \"--compare-direct\") {\n");
    let direct_paths = rust_sources
        .iter()
        .map(|path| {
            serde_json::to_string(&path.with_extension("ogmb").to_string_lossy())
                .expect("quote direct OGMB path")
        })
        .map(|path| format!("std::fs::read({path}).expect(\"read direct OGMB artifact\")"))
        .collect::<Vec<_>>()
        .join(", ");
    consumer_main.push_str(&format!(
        "        let direct_artifacts = vec![{direct_paths}];\n"
    ));
    consumer_main.push_str(
        "        let mut direct_context = runtime.create_context().expect(\"direct Context\");\n",
    );
    consumer_main.push_str("        direct_context.load_module(direct_artifacts.iter().map(Vec::as_slice)).expect(\"load companion OGMB files directly\");\n");
    consumer_main.push_str("        direct_context.execute(entry_id, &[], ExecutionRequest::default()).expect(\"execute direct OGMB artifacts\");\n");
    consumer_main.push_str("        let direct_global = direct_context.global_this().expect(\"direct global object\");\n");
    consumer_main.push_str("        let direct_result = direct_context.get_property(direct_global, \"result\").expect(\"read direct side effect\").as_number().expect(\"direct numeric result\");\n");
    consumer_main.push_str("        assert_eq!(embedded_result, direct_result, \"embedded and directly loaded OGMB execution must have identical observable results\");\n");
    consumer_main.push_str("        println!(\"direct-result={direct_result}\");\n");
    consumer_main.push_str("    }\n");
    consumer_main.push_str("    println!(\"embedded-result={embedded_result}\");\n}\n");
    fs::write(consumer_src.join("main.rs"), consumer_main).expect("write consumer source");
    fs::copy(
        repository.join("rust-toolchain.toml"),
        consumer.join("rust-toolchain.toml"),
    )
    .expect("copy pinned Rust toolchain");

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let target = consumer.join("target");
    let generate_lock = Command::new(&cargo)
        .args(["generate-lockfile", "--offline", "--manifest-path"])
        .arg(consumer.join("Cargo.toml"))
        .current_dir(&consumer)
        .output()
        .expect("generate consumer lockfile");
    assert!(
        generate_lock.status.success(),
        "consumer lockfile generation failed: {}",
        String::from_utf8_lossy(&generate_lock.stderr)
    );

    let build = Command::new(&cargo)
        .args(["build", "--locked", "--offline", "--manifest-path"])
        .arg(consumer.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .current_dir(&consumer)
        .output()
        .expect("build real Rust consumer");
    assert!(
        build.status.success(),
        "real Cargo consumer build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let tree = Command::new(&cargo)
        .args([
            "tree",
            "--locked",
            "--offline",
            "--edges",
            "normal",
            "--manifest-path",
        ])
        .arg(consumer.join("Cargo.toml"))
        .current_dir(&consumer)
        .output()
        .expect("inspect consumer runtime dependencies");
    assert!(
        tree.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&tree.stderr)
    );
    let tree = String::from_utf8_lossy(&tree.stdout);
    let package_names = tree
        .lines()
        .filter_map(|line| {
            line.split("──")
                .last()
                .unwrap_or(line)
                .split_whitespace()
                .next()
        })
        .collect::<Vec<_>>();
    for forbidden in ["ogma-cli", "ogma-compiler", "oxc_allocator"] {
        assert!(
            !package_names.contains(&forbidden),
            "{forbidden} leaked into the consumer normal dependency graph:\n{tree}"
        );
    }

    let executable = target.join("debug").join(format!(
        "ogma-embedding-consumer{}",
        std::env::consts::EXE_SUFFIX
    ));
    let compared = Command::new(&executable)
        .arg("--compare-direct")
        .current_dir(&consumer)
        .output()
        .expect("launch consumer to compare embedded and direct OGMB loading");
    assert!(
        compared.status.success(),
        "embedded/direct comparison failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&compared.stdout),
        String::from_utf8_lossy(&compared.stderr)
    );
    let compared_stdout = String::from_utf8_lossy(&compared.stdout);
    assert!(
        compared_stdout.contains("direct-result=42"),
        "consumer did not report the directly loaded result: {compared_stdout}"
    );
    assert!(
        compared_stdout.contains("embedded-result=42"),
        "consumer did not report the embedded result: {compared_stdout}"
    );

    fs::remove_file(&source).expect("remove original JS source");
    for rust_source in &rust_sources {
        fs::remove_file(rust_source).expect("remove generated Rust source");
        fs::remove_file(rust_source.with_extension("ogmb"))
            .expect("remove companion OGMB artifact");
    }
    let sidecar = artifact.with_file_name("program.ogmb.d");
    if sidecar.exists() {
        fs::remove_dir_all(&sidecar).expect("remove compilation sidecar");
    }

    let launched = Command::new(&executable)
        .current_dir(&consumer)
        .output()
        .expect("launch embedded consumer without build inputs");
    assert!(
        launched.status.success(),
        "embedded consumer failed after deleting source/artifacts:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&launched.stdout),
        String::from_utf8_lossy(&launched.stderr)
    );
    assert!(
        String::from_utf8_lossy(&launched.stdout).contains("embedded-result=42"),
        "consumer did not report expected embedded result: {}",
        String::from_utf8_lossy(&launched.stdout)
    );
}

#[test]
fn embedded_artifacts_remain_subject_to_the_public_runtime_verifier() {
    let directory = TestDirectory::new();
    let source = directory.path().join("program.js");
    let artifact = directory.path().join("program.ogmb");
    fs::write(&source, "globalThis.result = 42;\n").expect("write source");
    let compiled = compile(&source, &artifact, None);
    assert!(compiled.status.success());
    let valid = fs::read(&artifact).expect("read OGMB");
    assert!(valid.len() > 48);

    let engine = Engine::new(EngineConfig::default()).expect("Engine");
    let mut runtime = engine.create_runtime().expect("Runtime");
    let mut context = runtime.create_context().expect("Context");

    let mut truncated = valid.clone();
    truncated.truncate(47);
    assert!(context.load_module([truncated.as_slice()]).is_err());

    let mut unsupported_version = valid.clone();
    unsupported_version[4] = 2;
    assert!(
        context
            .load_module([unsupported_version.as_slice()])
            .is_err()
    );

    let mut unsupported_features = valid.clone();
    unsupported_features[12] = 1;
    assert!(
        context
            .load_module([unsupported_features.as_slice()])
            .is_err()
    );

    let mut corrupted = valid;
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0x01;
    assert!(context.load_module([corrupted.as_slice()]).is_err());
}
