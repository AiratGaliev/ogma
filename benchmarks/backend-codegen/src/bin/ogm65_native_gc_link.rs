//! OGM-65 native shadow-root object and linked Runtime integration proof.

#[path = "../core_ir_lowering.rs"]
mod core_ir_lowering;
#[path = "../native_gc_codegen.rs"]
mod native_gc_codegen;

use anyhow::{Context as _, Result, ensure};
use core_ir_lowering::{LoweringDecision, NativeFunction, lower_function};
use object::{Object as _, ObjectSection as _, ObjectSymbol as _};
use ogma_core_ir::parse_and_verify;
use serde_json::{Value as JsonValue, json};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn repository_root() -> Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .context("resolve Ogma repository root")
}

fn lower_native_gc_fixture() -> Result<NativeFunction> {
    let document = parse_and_verify(include_str!("../../fixtures/ogm65-native-gc-allocation.json"))
        .map_err(|diagnostics| anyhow::anyhow!("verify OGM-65 Core IR fixture: {diagnostics:?}"))?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!(
                "OGM-65 Core IR fixture did not enter the native lowering pipeline: {reasons:?}"
            )
        }
    }
}

fn output_directory() -> PathBuf {
    let mut args = env::args().skip(1);
    let mut output = None;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--output-dir" => {
                output = Some(PathBuf::from(
                    args.next().expect("--output-dir requires a path"),
                ));
            }
            other => panic!("unknown OGM-65 argument: {other}"),
        }
    }
    output.unwrap_or_else(|| env::temp_dir().join("ogma-ogm65-native-gc"))
}

fn object_inventory(path: &Path) -> Result<(usize, usize, usize, Vec<String>)> {
    let bytes = fs::read(path).with_context(|| format!("read object {}", path.display()))?;
    let object = object::File::parse(bytes.as_slice())
        .with_context(|| format!("parse object {}", path.display()))?;
    ensure!(
        object.format() == object::BinaryFormat::Elf,
        "OGM-65 link proof currently accepts ELF host objects only"
    );
    let undefined = object
        .symbols()
        .filter(|symbol| symbol.is_undefined())
        .filter_map(|symbol| symbol.name().ok())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    let expected = BTreeSet::from([
        "ogma_context_create_object".to_owned(),
        "ogma_context_release_value".to_owned(),
        "ogma_native_frame_enter".to_owned(),
        "ogma_native_frame_leave".to_owned(),
        "ogma_native_frame_retain_root".to_owned(),
        "ogma_native_frame_safepoint".to_owned(),
    ]);
    ensure!(
        undefined == expected,
        "native object imports do not match the OGM-65 root protocol: {undefined:?}"
    );
    let has_entry = object.symbols().any(|symbol| {
        !symbol.is_undefined()
            && symbol
                .name()
                .is_ok_and(|name| name == native_gc_codegen::ENTRY_SYMBOL)
    });
    let has_metadata = object.symbols().any(|symbol| {
        !symbol.is_undefined()
            && symbol
                .name()
                .is_ok_and(|name| name == native_gc_codegen::METADATA_SYMBOL)
    });
    ensure!(
        has_entry,
        "native object does not export its generated entry point"
    );
    ensure!(
        has_metadata,
        "native object does not export generated root-map metadata"
    );
    let section_count = object.sections().count();
    let symbol_count = object.symbols().count();
    let relocation_count = object
        .sections()
        .map(|section| section.relocations().count())
        .sum();
    ensure!(section_count > 0 && symbol_count > 0 && relocation_count >= expected.len());
    Ok((
        section_count,
        symbol_count,
        relocation_count,
        undefined.into_iter().collect(),
    ))
}

fn link_and_run_host(backend: &str, object_path: &Path, root: &Path) -> Result<(PathBuf, String)> {
    let binary_name = match backend {
        "cranelift" => "ogma-ogm65-native-host-cranelift",
        "llvm" => "ogma-ogm65-native-host-llvm",
        _ => anyhow::bail!("unknown native backend {backend}"),
    };
    let manifest_path = root.join("benchmarks/backend-codegen/Cargo.toml");
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let args = [
        "rustc".to_owned(),
        "--manifest-path".to_owned(),
        manifest_path.display().to_string(),
        "--bin".to_owned(),
        binary_name.to_owned(),
        "--release".to_owned(),
        "--locked".to_owned(),
        "--".to_owned(),
        "-C".to_owned(),
        format!("link-arg={}", object_path.display()),
    ];
    let build = Command::new(&cargo)
        .args(args)
        .current_dir(root)
        .output()
        .with_context(|| format!("cargo rustc link of {backend} OGM-65 object"))?;
    ensure!(
        build.status.success(),
        "linking {backend} OGM-65 object failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let configured_target_dir = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"));
    let target_dir = if configured_target_dir.is_absolute() {
        configured_target_dir
    } else {
        root.join(configured_target_dir)
    };
    let executable = target_dir.join("release").join(binary_name);
    ensure!(
        executable.is_file(),
        "cargo rustc did not create linked host executable {}",
        executable.display()
    );
    let execution = Command::new(&executable)
        .arg(backend)
        .current_dir(root)
        .output()
        .with_context(|| format!("execute {backend} OGM-65 host"))?;
    let stdout = String::from_utf8_lossy(&execution.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&execution.stderr).trim().to_owned();
    ensure!(
        execution.status.success() && stdout.contains("OGM65_NATIVE_GC_OK"),
        "{backend} linked Runtime host failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    Ok((executable, stdout))
}

fn emit_candidate(
    backend: &str,
    output: &Path,
    root: &Path,
    function: &NativeFunction,
) -> Result<JsonValue> {
    let backend_dir = output.join(backend);
    fs::create_dir_all(&backend_dir)
        .with_context(|| format!("create OGM-65 output directory {}", backend_dir.display()))?;
    let object_path = backend_dir.join("ogma-native-gc.o");
    let repeated_path = backend_dir.join("ogma-native-gc-repeat.o");
    match backend {
        "cranelift" => {
            native_gc_codegen::emit_cranelift(function, &object_path)
                .context("emit Cranelift OGM-65 object")?;
            native_gc_codegen::emit_cranelift(function, &repeated_path)
                .context("repeat Cranelift OGM-65 object emission")?;
        }
        "llvm" => {
            native_gc_codegen::emit_llvm(function, &object_path)
                .context("emit LLVM OGM-65 object")?;
            native_gc_codegen::emit_llvm(function, &repeated_path)
                .context("repeat LLVM OGM-65 object emission")?;
        }
        _ => anyhow::bail!("unknown native backend {backend}"),
    }
    let object_bytes = fs::read(&object_path)?;
    let repeated_bytes = fs::read(&repeated_path)?;
    ensure!(
        object_bytes == repeated_bytes,
        "{backend} OGM-65 object emission is not deterministic"
    );
    let object_crc32 = format!("{:08x}", crc32fast::hash(&object_bytes));
    let (sections, symbols, relocations, required_symbols) = object_inventory(&object_path)?;
    let codegen_plan = native_gc_codegen::build_codegen_plan(function)?;
    let metadata_size = native_gc_codegen::metadata_bytes(&codegen_plan)?.len();
    let safepoints = function
        .gc_frame
        .safepoints
        .iter()
        .map(|map| {
            json!({
                "id": map.id,
                "kind": format!("{:?}", map.kind),
                "live_values": map.live_values,
                "live_slots": map.live_slots,
                "edge_target": map.edge_target,
                "edge_transfers": map.edge_transfers.iter().map(|transfer| json!({
                    "source_value_id": transfer.source_value_id,
                    "destination_value_id": transfer.destination_value_id,
                    "source_slot": transfer.source_slot,
                    "destination_slot": transfer.destination_slot
                })).collect::<Vec<_>>(),
                "requires_exception_handoff": map.requires_exception_handoff,
                "requires_continuation_transfer": map.requires_continuation_transfer
            })
        })
        .collect::<Vec<_>>();
    let (host, host_stdout) = link_and_run_host(backend, &object_path, root)?;
    fs::remove_file(&repeated_path).ok();
    Ok(json!({
        "backend": backend,
        "target": target_lexicon::HOST.to_string(),
        "object_file": object_path.display().to_string(),
        "object_size_bytes": object_bytes.len(),
        "object_crc32": object_crc32,
        "deterministic_reemission": true,
        "exported_entry": native_gc_codegen::ENTRY_SYMBOL,
        "exported_metadata": native_gc_codegen::METADATA_SYMBOL,
        "metadata_bytes": metadata_size,
        "function_id": codegen_plan.function_id,
        "root_slot_count": codegen_plan.root_slot_count,
        "core_ir_function_id": function.id,
        "core_ir_operations": function.blocks.iter().flat_map(|block| &block.instructions).map(|instruction| instruction.core_ir_operation.as_str()).collect::<Vec<_>>(),
        "safepoints": safepoints,
        "sections": sections,
        "symbols": symbols,
        "relocations": relocations,
        "required_runtime_symbols": required_symbols,
        "host_executable": host.display().to_string(),
        "link_and_execution": "passed",
        "host_stdout": host_stdout
    }))
}

fn main() -> Result<()> {
    let output = output_directory();
    fs::create_dir_all(&output)
        .with_context(|| format!("create OGM-65 output directory {}", output.display()))?;
    let root = repository_root()?;
    let target = target_lexicon::HOST.to_string();
    ensure!(
        target == "x86_64-unknown-linux-gnu",
        "OGM-65 native-object proof is scoped to x86_64-unknown-linux-gnu, got {target}"
    );
    let function = lower_native_gc_fixture()?;
    let candidates = ["cranelift", "llvm"]
        .into_iter()
        .map(|backend| emit_candidate(backend, &output, &root, &function))
        .collect::<Result<Vec<_>>>()?;
    let abi = ogma_embedding::ogma_abi_version();
    let report = json!({
        "task": "OGM-65",
        "result": "passed",
        "proof_scope": "generated host-native objects linked into the real Engine -> Runtime -> Context embedding host; x86_64-unknown-linux-gnu only",
        "production_backend_selected": false,
        "target": target,
        "runtime_abi": {"major": abi.major, "minor": abi.minor, "patch": abi.patch},
        "native_root_protocol_version": 1,
        "native_candidates": candidates
    });
    let report_path = output.join("ogm65-native-gc-report.json");
    fs::write(&report_path, serde_json::to_vec_pretty(&report)?)
        .with_context(|| format!("write OGM-65 report {}", report_path.display()))?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
