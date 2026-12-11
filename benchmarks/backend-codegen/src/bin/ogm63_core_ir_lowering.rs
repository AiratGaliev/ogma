//! Execute the OGM-63 Core IR lowering proof against both native candidates.
//!
//! This binary uses the production frontend/compiler, canonical Core IR verifier,
//! OGMB compiler and production interpreter as its semantic oracle. It emits
//! separate PIC object files from one shared native SSA plan and invokes the
//! linked native functions. Dynamic, object, closure, host and exception cases
//! are checked for explicit portable fallback rather than silently approximated.

#[path = "../core_ir_lowering.rs"]
mod core_ir_lowering;

use anyhow::{Context as _, Result, anyhow, bail};
use core_ir_lowering::{
    LoweringDecision, NativeFunction, compile_cranelift, compile_llvm, lower_function,
    verify_native_function,
};
use libloading::Library;
use ogma_core_ir::{FunctionDocument, parse_and_verify};
use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
use ogma_interpreter::{ExecutableModule, ExecutionCompletion, ExecutionOptions};
use ogma_runtime::{Heap, HeapConfig, Value};
use oxc_allocator::Allocator;
use serde_json::json;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

type NativeFn0 = unsafe extern "C" fn() -> f64;
type NativeFn2 = unsafe extern "C" fn(f64, f64) -> f64;
type NativeFn3 = unsafe extern "C" fn(f64, f64, f64) -> f64;

#[derive(Clone, Copy)]
enum NativeEntry {
    Zero(NativeFn0),
    Two(NativeFn2),
    Three(NativeFn3),
}

struct LoadedNative {
    _library: Library,
    entry: NativeEntry,
}

impl LoadedNative {
    fn load(path: &Path, function: &NativeFunction) -> Result<Self> {
        let library = unsafe { Library::new(path) }
            .with_context(|| format!("load native library {}", path.display()))?;
        let symbol = function.symbol.as_bytes();
        let entry = unsafe {
            match function.parameters.len() {
                0 => NativeEntry::Zero(*library.get::<NativeFn0>(symbol)
                    .with_context(|| format!("resolve {}", function.symbol))?),
                2 => NativeEntry::Two(*library.get::<NativeFn2>(symbol)
                    .with_context(|| format!("resolve {}", function.symbol))?),
                3 => NativeEntry::Three(*library.get::<NativeFn3>(symbol)
                    .with_context(|| format!("resolve {}", function.symbol))?),
                count => bail!("test harness has no native invocation ABI for {count} parameters"),
            }
        };
        Ok(Self { _library: library, entry })
    }

    fn invoke(&self, arguments: &[f64]) -> Result<f64> {
        let result = unsafe {
            match self.entry {
                NativeEntry::Zero(function) if arguments.is_empty() => function(),
                NativeEntry::Two(function) if arguments.len() == 2 => function(arguments[0], arguments[1]),
                NativeEntry::Three(function) if arguments.len() == 3 => function(arguments[0], arguments[1], arguments[2]),
                _ => bail!("native invocation arguments do not match the verified function signature"),
            }
        };
        Ok(result)
    }
}

fn repo_root() -> Result<PathBuf> {
    env::current_dir().context("resolve repository working directory")
}

fn load_fixture(root: &Path, relative: &str) -> Result<FunctionDocument> {
    let content = fs::read_to_string(root.join(relative))
        .with_context(|| format!("read Core IR fixture {relative}"))?;
    parse_and_verify(&content)
        .map_err(|diagnostics| anyhow!("Core IR fixture {relative} failed verification: {diagnostics:?}"))
}

fn compile_source_documents() -> Result<Vec<FunctionDocument>> {
    const SOURCE_PATH: &str = "benchmarks/backend-codegen/sources/ogm62-source-branch.js";
    let source_text = include_str!("../../sources/ogm62-source-branch.js");
    let allocator = Allocator::default();
    let source = SourceFile::new("ogm63-source-branch", SOURCE_PATH, None, source_text)
        .context("construct OGM-63 source workload")?;
    let parsed = parse(&allocator, &source, ParseRequestOptions::default())
        .map_err(|error| anyhow!("production frontend failed to parse OGM-63 source: {error:?}"))?;
    let compiled = ogma_compiler::compile(&parsed)
        .map_err(|error| anyhow!("production compiler failed to lower OGM-63 source: {error:?}"))?;
    Ok(compiled.functions)
}

fn compile_portable_module(documents: &[FunctionDocument]) -> Result<ExecutableModule> {
    let compiled = ogma_compiler::bytecode::compile_functions(documents)
        .map_err(|errors| anyhow!("Core IR to portable OGMB compilation failed: {errors:?}"))?;
    let artifacts = compiled.iter()
        .map(|function| function.artifact.bytes.as_slice())
        .collect::<Vec<_>>();
    ExecutableModule::load(artifacts)
        .map_err(|error| anyhow!("production interpreter rejected generated OGMB: {error:?}"))
}

fn interpreter_result(
    documents: &[FunctionDocument],
    function_name: &str,
    arguments: &[f64],
) -> Result<f64> {
    let module = compile_portable_module(documents)?;
    let function_id = module.functions().into_iter()
        .find(|function| function.name == function_name)
        .map(|function| function.id)
        .with_context(|| format!("portable module has no function named {function_name}"))?;
    let mut heap = Heap::new(HeapConfig::default())
        .context("create production Runtime heap for interpreter oracle")?;
    let values = arguments.iter().copied().map(Value::number).collect::<Vec<_>>();
    let report = module.execute_without_host(
        &mut heap,
        &function_id,
        &values,
        ExecutionOptions::default(),
    ).map_err(|error| anyhow!("production interpreter failed for {function_name}: {error:?}"))?;
    match report.completion {
        ExecutionCompletion::Return(value) => value.as_number()
            .with_context(|| format!("production interpreter returned a non-Number from {function_name}")),
        ExecutionCompletion::Throw(value) => bail!("production interpreter threw from {function_name}: {value:?}"),
        ExecutionCompletion::Interrupted(reason) => bail!("production interpreter interrupted {function_name}: {reason:?}"),
    }
}

fn link_object(object: &Path, shared: &Path) -> Result<()> {
    let output = Command::new("cc")
        .arg("-shared")
        .arg("-o")
        .arg(shared)
        .arg(object)
        .output()
        .context("invoke the target C linker for native proof object")?;
    if !output.status.success() {
        bail!(
            "linking {} failed: {}",
            object.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

fn native_artifact(
    backend: &str,
    function: &NativeFunction,
    directory: &Path,
) -> Result<(LoadedNative, u64, u64, u64)> {
    let stem = format!("{backend}-{}", function.id);
    let object = directory.join(format!("{stem}.o"));
    let shared = directory.join(format!("{stem}.so"));
    let compile_ns = match backend {
        "cranelift" => compile_cranelift(function, &object)?,
        "llvm" => compile_llvm(function, &object)?,
        _ => bail!("unknown native candidate {backend}"),
    };
    let object_bytes = fs::metadata(&object)?.len();
    link_object(&object, &shared)?;
    let shared_bytes = fs::metadata(&shared)?.len();
    let loaded = LoadedNative::load(&shared, function)?;
    Ok((loaded, compile_ns, object_bytes, shared_bytes))
}

fn assert_same_number(expected: f64, actual: f64, context: &str) -> Result<()> {
    if expected.to_bits() != actual.to_bits() {
        bail!(
            "{context}: native/interpreter mismatch (expected bits 0x{:016x}, got 0x{:016x})",
            expected.to_bits(),
            actual.to_bits()
        );
    }
    Ok(())
}

fn benchmark_native(entry: &LoadedNative, arguments: &[f64], iterations: u64) -> Result<(u128, u64)> {
    for _ in 0..100 {
        std::hint::black_box(entry.invoke(arguments)?);
    }
    let started = Instant::now();
    let mut checksum = 0_u64;
    for _ in 0..iterations {
        checksum ^= std::hint::black_box(entry.invoke(arguments)?).to_bits();
    }
    Ok((started.elapsed().as_nanos(), checksum))
}

fn benchmark_interpreter(
    documents: &[FunctionDocument],
    function_name: &str,
    arguments: &[f64],
    iterations: u64,
) -> Result<(u128, u64)> {
    let module = compile_portable_module(documents)?;
    let function_id = module.functions().into_iter()
        .find(|function| function.name == function_name)
        .map(|function| function.id)
        .with_context(|| format!("portable module has no function named {function_name}"))?;
    let mut heap = Heap::new(HeapConfig::default())
        .context("create production Runtime heap for interpreter benchmark")?;
    let values = arguments.iter().copied().map(Value::number).collect::<Vec<_>>();
    for _ in 0..100 {
        let warmup = module.execute_without_host(
            &mut heap,
            &function_id,
            &values,
            ExecutionOptions::default(),
        ).map_err(|error| anyhow!("production interpreter warmup failed: {error:?}"))?;
        if !matches!(warmup.completion, ExecutionCompletion::Return(_)) {
            bail!("production interpreter warmup did not return normally");
        }
    }
    let started = Instant::now();
    let mut checksum = 0_u64;
    for _ in 0..iterations {
        let report = module.execute_without_host(
            &mut heap,
            &function_id,
            &values,
            ExecutionOptions::default(),
        ).map_err(|error| anyhow!("production interpreter benchmark failed: {error:?}"))?;
        match report.completion {
            ExecutionCompletion::Return(value) => checksum ^= value.as_number().context("production interpreter benchmark returned a non-Number")?.to_bits(),
            ExecutionCompletion::Throw(value) => bail!("production interpreter benchmark threw: {value:?}"),
            ExecutionCompletion::Interrupted(reason) => bail!("production interpreter benchmark interrupted: {reason:?}"),
        }
    }
    Ok((started.elapsed().as_nanos(), checksum))
}

fn native_plan(document: &FunctionDocument) -> Result<NativeFunction> {
    match lower_function(document)? {
        LoweringDecision::Native { function } => Ok(function),
        LoweringDecision::PortableFallback { reasons } => {
            bail!("expected native eligibility for {} but got portable fallback: {reasons:?}", document.function.name)
        }
    }
}

fn fallback_summary(documents: &[FunctionDocument]) -> Result<Vec<serde_json::Value>> {
    let mut result = Vec::new();
    for document in documents {
        match lower_function(document)? {
            LoweringDecision::Native { function } => {
                result.push(json!({
                    "function": function.name,
                    "decision": "native",
                    "symbol": function.symbol,
                    "inline_operation_count": function.inline_operation_count
                }));
            }
            LoweringDecision::PortableFallback { reasons } => {
                result.push(json!({
                    "function": document.function.name,
                    "decision": "portable_ogmb_interpreter",
                    "reasons": reasons
                }));
            }
        }
    }
    Ok(result)
}

fn run_native_comparison(
    work_directory: &Path,
    documents: &[FunctionDocument],
    function_name: &str,
    cases: &[Vec<f64>],
) -> Result<serde_json::Value> {
    let document = documents.iter().find(|item| item.function.name == function_name)
        .with_context(|| format!("Core IR function {function_name} is missing"))?;
    let function = native_plan(document)?;

    let mut results = Vec::new();
    for arguments in cases {
        let expected = interpreter_result(documents, function_name, arguments)?;
        results.push(json!({
            "arguments_bits": arguments.iter().map(|value| format!("0x{:016x}", value.to_bits())).collect::<Vec<_>>(),
            "interpreter_result_bits": format!("0x{:016x}", expected.to_bits())
        }));
    }

    let mut candidates = Vec::new();
    for backend in ["cranelift", "llvm"] {
        let (entry, compile_ns, object_bytes, shared_bytes) =
            native_artifact(backend, &function, work_directory)?;
        let mut checked_results = Vec::new();
        for (index, arguments) in cases.iter().enumerate() {
            let actual = entry.invoke(arguments)?;
            let expected = interpreter_result(documents, function_name, arguments)?;
            assert_same_number(expected, actual, &format!("{backend}/{function_name}/case-{index}"))?;
            checked_results.push(json!({
                "case": index,
                "result_bits": format!("0x{:016x}", actual.to_bits()),
                "matches_interpreter": true
            }));
        }
        let benchmark_arguments = cases.first().context("at least one native case is required")?;
        let iterations = 20_000_u64;
        let (native_elapsed_ns, native_checksum) = benchmark_native(&entry, benchmark_arguments, iterations)?;
        let oracle_iterations = iterations;
        let (interpreter_elapsed_ns, interpreter_checksum) =
            benchmark_interpreter(documents, function_name, benchmark_arguments, oracle_iterations)?;
        candidates.push(json!({
            "backend": backend,
            "optimization_profile": if backend == "cranelift" { "Cranelift speed; PIC" } else { "LLVM Default; PIC" },
            "compile_time_ns": compile_ns,
            "object_bytes": object_bytes,
            "linked_shared_library_bytes": shared_bytes,
            "verified_case_results": checked_results,
            "native_benchmark": {
                "iterations": iterations,
                "elapsed_ns": native_elapsed_ns,
                "nanoseconds_per_call": native_elapsed_ns as f64 / iterations as f64,
                "checksum": native_checksum
            },
            "interpreter_benchmark": {
                "iterations": oracle_iterations,
                "elapsed_ns": interpreter_elapsed_ns,
                "nanoseconds_per_call": interpreter_elapsed_ns as f64 / oracle_iterations as f64,
                "checksum": interpreter_checksum
            },
            "helper_calls_in_native_function": 0,
            "native_managed_allocation_operations": 0,
            "interpreter_allocation_counts": "not_instrumented",
            "gc_effects": "elided only for the explicitly proven Number/F64 operations; GC-capable Runtime operations remain on portable fallback"
        }));
    }

    Ok(json!({
        "function": function.name,
        "function_id": function.id,
        "symbol": function.symbol,
        "entry_contract": function.entry_contract,
        "inline_operation_count": function.inline_operation_count,
        "elided_effect_operation_count": function.elided_effect_operation_count,
        "source_map_entries": function.source_map.len(),
        "optimizations": function.optimizations,
        "same_backend_neutral_plan_used_by_both_candidates": true,
        "interpreter_observations": results,
        "candidates": candidates,
        "production_backend_selected": false
    }))
}

fn main() -> Result<()> {
    let root = repo_root()?;
    let output = env::args_os().skip(1).next()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("artifacts/ogm63-native-lowering-report.json"));
    let work_directory = env::temp_dir().join(format!("ogm63-native-lowering-{}", std::process::id()));
    fs::create_dir_all(&work_directory)?;

    let branch = load_fixture(&root, "tests/core-ir/fixtures/positive-ssa-branch.json")?;
    let loop_carried = load_fixture(&root, "tests/core-ir/fixtures/positive-number-loop-carried.json")?;
    let branch_results = run_native_comparison(
        &work_directory, std::slice::from_ref(&branch), "sample",
        &[vec![7.0, 7.0], vec![7.0, 8.0], vec![-0.0, 0.0], vec![f64::NAN, f64::NAN]],
    )?;
    let loop_results = run_native_comparison(
        &work_directory, std::slice::from_ref(&loop_carried), "loop_carried_number_subtract",
        &[vec![0.0, 3.0, -1.0], vec![5.0, 5.0, 0.0], vec![-2.0, 2.0, -1.0]],
    )?;

    let source_documents = compile_source_documents()?;
    let source_fallbacks = fallback_summary(&source_documents)?;
    let source_branch_results = run_native_comparison(
        &work_directory, &source_documents, "ogm62_source_branch", &[Vec::new()],
    )?;
    if !source_fallbacks.iter().any(|item| item["function"] == "ogm62_native_dispatch" && item["decision"] == "portable_ogmb_interpreter") {
        bail!("source-derived callback dispatcher was not kept on portable fallback");
    }

    let fallback_paths = [
        "tests/core-ir/fixtures/positive-loop-carried-values.json",
        "tests/core-ir/fixtures/positive-dynamic-exception.json",
        "tests/core-ir/fixtures/positive-call-boundary.json",
        "tests/core-ir/fixtures/positive-host-call.json",
        "tests/core-ir/fixtures/positive-closure-source.json",
        "tests/core-ir/fixtures/positive-dynamic-environment-store.json",
        "tests/core-ir/fixtures/positive-promise-operations.json",
        "tests/core-ir/fixtures/positive-async-suspension.json",
    ];
    let mut portable_fallbacks = Vec::new();
    for path in fallback_paths {
        let document = load_fixture(&root, path)?;
        match lower_function(&document)? {
            LoweringDecision::PortableFallback { reasons } => portable_fallbacks.push(json!({
                "fixture": path,
                "function": document.function.name,
                "decision": "portable_ogmb_interpreter",
                "reasons": reasons
            })),
            LoweringDecision::Native { function } => bail!("unsupported fixture {path} was incorrectly lowered as {}", function.name),
        }
    }

    let report = json!({
        "schema": "ogma.ogm63.native-lowering-evidence",
        "version": 1,
        "task": "OGM-63",
        "repository_revision": env::var("GITHUB_SHA").unwrap_or_else(|_| "local-checkout".to_owned()),
        "target": {
            "architecture": env::consts::ARCH,
            "operating_system": env::consts::OS,
            "rust_host_triple": env::var("TARGET").unwrap_or_else(|_| "runner-host".to_owned())
        },
        "decision": {
            "production_backend": null,
            "production_codegen_crate_added": false,
            "candidates_are_research_adapters": true,
            "portable_ogmb_interpreter_remains_semantic_oracle": true
        },
        "native_functions": [branch_results, loop_results, source_branch_results],
        "explicit_portable_fallbacks": portable_fallbacks,
        "source_compiler_fallbacks": source_fallbacks,
        "limitations": [
            "This first general lowering profile covers scalar Number/F64 arithmetic, strict equality, numeric relational comparisons, explicit CFG edges, loop-carried SSA and return paths.",
            "Native entries are specialized internal functions. A dynamic caller must prove or guard Number/F64 arguments; otherwise the canonical function must use portable OGMB/interpreter.",
            "Dynamic addition without a numeric proof, property/element operations, calls, host calls, closures/environments, local exception handlers, Promise/async suspension and other unsupported forms remain on the portable interpreter.",
            "No production Runtime dispatch, native GC root maps/stack maps, safepoint/frame lifecycle, mixed native/interpreter call transitions or production linker/packaging integration is implemented here; those remain in their owning M3 tasks.",
            "The measured primitive native subset has zero generated Runtime helper calls and no GC-capable operation after proof; allocation counts for the interpreter are not instrumented by this harness."
        ]
    });

    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&output, serde_json::to_vec_pretty(&report)?)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    let _ = fs::remove_dir_all(work_directory);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_branch_and_loop_lower_to_verified_native_ssa() {
        let root = repo_root().unwrap();
        for path in [
            "tests/core-ir/fixtures/positive-ssa-branch.json",
            "tests/core-ir/fixtures/positive-number-loop-carried.json",
        ] {
            let document = load_fixture(&root, path).unwrap();
            let LoweringDecision::Native { function } = lower_function(&document).unwrap() else {
                panic!("expected native lowering for {path}");
            };
            verify_native_function(&function).unwrap();
        }
    }

    #[test]
    fn dynamic_and_effectful_operations_retain_portable_fallback() {
        let root = repo_root().unwrap();
        for path in [
            "tests/core-ir/fixtures/positive-dynamic-exception.json",
            "tests/core-ir/fixtures/positive-call-boundary.json",
            "tests/core-ir/fixtures/positive-host-call.json",
            "tests/core-ir/fixtures/positive-closure-source.json",
            "tests/core-ir/fixtures/positive-dynamic-environment-store.json",
            "tests/core-ir/fixtures/positive-promise-operations.json",
            "tests/core-ir/fixtures/positive-async-suspension.json",
        ] {
            let document = load_fixture(&root, path).unwrap();
            assert!(
                matches!(lower_function(&document).unwrap(), LoweringDecision::PortableFallback { .. }),
                "{path} must remain on portable OGMB"
            );
        }
    }

    #[test]
    fn numeric_fast_paths_preserve_the_canonical_core_ir_document() {
        let root = repo_root().unwrap();
        let document = load_fixture(&root, "tests/core-ir/fixtures/positive-number-loop-carried.json").unwrap();
        let original = document.clone();
        let LoweringDecision::Native { function } = lower_function(&document).unwrap() else {
            panic!("expected native lowering");
        };
        assert_eq!(document, original);
        assert!(function.optimizations.iter().any(|item| item.operation == "js.subtract"));
        assert!(function.optimizations.iter().any(|item| item.operation == "js.to_number"));
        assert!(function.elided_effect_operation_count >= 2);
        assert!(!function.source_map.is_empty());
    }
}
