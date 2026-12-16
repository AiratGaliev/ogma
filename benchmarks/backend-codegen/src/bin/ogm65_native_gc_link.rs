#![recursion_limit = "256"]

//! OGM-65 native shadow-root object and linked Runtime integration proof.

#[path = "../core_ir_lowering.rs"]
mod core_ir_lowering;
#[path = "../native_execution_codegen.rs"]
mod native_execution_codegen;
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
    let document = parse_and_verify(include_str!(
        "../../fixtures/ogm65-native-gc-allocation.json"
    ))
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

fn lower_native_gc_join_fixture() -> Result<NativeFunction> {
    let document = parse_and_verify(include_str!(
        "../../fixtures/ogm65-native-gc-join-native.json"
    ))
    .map_err(|diagnostics| anyhow::anyhow!("verify OGM-65 CFG-join fixture: {diagnostics:?}"))?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!(
                "OGM-65 CFG-join fixture did not enter the native lowering pipeline: {reasons:?}"
            )
        }
    }
}

fn lower_native_execution_loop_fixture() -> Result<NativeFunction> {
    let document = parse_and_verify(include_str!(
        "../../../../tests/core-ir/fixtures/positive-loop-carried-values.json"
    ))
    .map_err(|diagnostics| {
        anyhow::anyhow!("verify OGM-67 canonical numeric loop fixture: {diagnostics:?}")
    })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!("OGM-67 numeric loop fixture did not enter native lowering: {reasons:?}")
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

fn object_inventory_with_symbols(
    path: &Path,
    expected: BTreeSet<String>,
    entry_symbol: &str,
    metadata_symbol: &str,
) -> Result<(usize, usize, usize, Vec<String>)> {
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
    ensure!(
        undefined == expected,
        "native object imports do not match the OGM-65 root protocol: {undefined:?}"
    );
    let has_entry = object.symbols().any(|symbol| {
        !symbol.is_undefined() && symbol.name().is_ok_and(|name| name == entry_symbol)
    });
    let has_metadata = object.symbols().any(|symbol| {
        !symbol.is_undefined() && symbol.name().is_ok_and(|name| name == metadata_symbol)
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
    ensure!(
        section_count > 0 && symbol_count > 0 && relocation_count >= expected.len(),
        "native object is missing sections, symbols or Runtime helper relocations"
    );
    Ok((
        section_count,
        symbol_count,
        relocation_count,
        undefined.into_iter().collect(),
    ))
}

fn allocation_object_inventory(path: &Path) -> Result<(usize, usize, usize, Vec<String>)> {
    object_inventory_with_symbols(
        path,
        BTreeSet::from([
            "ogma_context_create_object".to_owned(),
            "ogma_context_release_value".to_owned(),
            "ogma_native_frame_enter".to_owned(),
            "ogma_native_frame_leave".to_owned(),
            "ogma_native_frame_retain_root".to_owned(),
            "ogma_native_frame_safepoint".to_owned(),
        ]),
        native_gc_codegen::ENTRY_SYMBOL,
        native_gc_codegen::METADATA_SYMBOL,
    )
}

fn cfg_join_object_inventory(path: &Path) -> Result<(usize, usize, usize, Vec<String>)> {
    object_inventory_with_symbols(
        path,
        BTreeSet::from([
            "ogma_context_release_value".to_owned(),
            "ogma_native_frame_enter".to_owned(),
            "ogma_native_frame_leave".to_owned(),
            "ogma_native_frame_retain_root".to_owned(),
            "ogma_native_frame_safepoint".to_owned(),
        ]),
        native_gc_codegen::CFG_JOIN_ENTRY_SYMBOL,
        native_gc_codegen::CFG_JOIN_METADATA_SYMBOL,
    )
}

fn reentrant_call_object_inventory(path: &Path) -> Result<(usize, usize, usize, Vec<String>)> {
    object_inventory_with_symbols(
        path,
        BTreeSet::from([
            "ogma_native_frame_enter".to_owned(),
            "ogma_native_frame_leave".to_owned(),
            "ogma_native_frame_safepoint".to_owned(),
            "ogma_ogm66_context_call_adapter".to_owned(),
        ]),
        native_gc_codegen::REENTRANT_CALL_ENTRY_SYMBOL,
        native_gc_codegen::REENTRANT_CALL_METADATA_SYMBOL,
    )
}

fn execution_object_inventory(path: &Path) -> Result<(usize, usize, usize, Vec<String>)> {
    let inventory = object_inventory_with_symbols(
        path,
        BTreeSet::from([
            "ogma_native_frame_enter".to_owned(),
            "ogma_native_frame_leave".to_owned(),
            "ogma_native_frame_poll".to_owned(),
        ]),
        native_execution_codegen::ENTRY_SYMBOL,
        native_execution_codegen::METADATA_SYMBOL,
    )?;
    let bytes = fs::read(path)?;
    let object = object::File::parse(bytes.as_slice())?;
    ensure!(
        object.symbols().any(|symbol| {
            !symbol.is_undefined()
                && symbol
                    .name()
                    .is_ok_and(|name| name == native_execution_codegen::BASELINE_SYMBOL)
        }),
        "OGM-67 native object does not export the unpolled measurement baseline"
    );
    Ok(inventory)
}

fn link_and_run_host(
    backend: &str,
    allocation_object: &Path,
    cfg_join_object: &Path,
    transition_object: &Path,
    execution_object: &Path,
    root: &Path,
) -> Result<(PathBuf, String)> {
    let binary_name = match backend {
        "cranelift" => "ogma-ogm65-native-host-cranelift",
        "llvm" => "ogma-ogm65-native-host-llvm",
        _ => anyhow::bail!("unknown native backend {backend}"),
    };
    let manifest_path = root.join("benchmarks/backend-codegen/Cargo.toml");
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut command = Command::new(&cargo);
    command
        .arg("rustc")
        .arg("--manifest-path")
        .arg(&manifest_path)
        .arg("--bin")
        .arg(binary_name)
        .arg("--release")
        .arg("--locked")
        .arg("--")
        .arg("-C")
        .arg(format!("link-arg={}", allocation_object.display()))
        .arg("-C")
        .arg(format!("link-arg={}", cfg_join_object.display()))
        .arg("-C")
        .arg(format!("link-arg={}", transition_object.display()))
        .arg("-C")
        .arg(format!("link-arg={}", execution_object.display()));
    let build = command
        .current_dir(root)
        .output()
        .with_context(|| format!("cargo rustc link of {backend} OGM-65 objects"))?;
    ensure!(
        build.status.success(),
        "linking {backend} OGM-65 objects failed\nstdout:\n{}\nstderr:\n{}",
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
        execution.status.success(),
        "{backend} linked Runtime host exited with {} before producing proof evidence\nstdout:\n{stdout}\nstderr:\n{stderr}",
        execution.status
    );
    let metrics = stdout
        .lines()
        .find_map(|line| line.strip_prefix("OGM67_NATIVE_EXECUTION_METRICS "))
        .ok_or_else(|| {
            anyhow::anyhow!("{backend} host did not emit OGM-67 polling measurements\nstdout:\n{stdout}\nstderr:\n{stderr}")
        })?;
    let metrics: JsonValue =
        serde_json::from_str(metrics).context("parse OGM-67 native poll-overhead measurements")?;
    ensure!(
        metrics["samples"].as_u64().unwrap_or(0) >= 5
            && metrics["poll_calls"].as_u64().unwrap_or(0) > 0
            && metrics["polled_total_ns"].as_u64().unwrap_or(0) > 0
            && metrics["estimated_incremental_ns_per_poll"].is_number(),
        "OGM-67 native poll-overhead measurement is incomplete: {metrics}"
    );
    ensure!(
        stdout.contains("OGM65_NATIVE_GC_OK")
            && stdout.contains("OGM66_NATIVE_INTERPRETER_OK")
            && stdout.contains("OGM67_NATIVE_EXECUTION_OK"),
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
    let cfg_object_path = backend_dir.join("ogma-native-gc-cfg-join.o");
    let cfg_repeated_path = backend_dir.join("ogma-native-gc-cfg-join-repeat.o");
    let transition_object_path = backend_dir.join("ogma-native-interpreter-transition.o");
    let transition_repeated_path = backend_dir.join("ogma-native-interpreter-transition-repeat.o");
    let cfg_function = lower_native_gc_join_fixture()?;
    let execution_function = lower_native_execution_loop_fixture()?;

    let execution_object_path = backend_dir.join("ogma-native-execution-polls.o");
    let execution_repeated_path = backend_dir.join("ogma-native-execution-polls-repeat.o");

    match backend {
        "cranelift" => {
            native_gc_codegen::emit_cranelift(function, &object_path)
                .context("emit Cranelift OGM-65 allocation object")?;
            native_gc_codegen::emit_cranelift(function, &repeated_path)
                .context("repeat Cranelift OGM-65 allocation object emission")?;
            native_gc_codegen::emit_cfg_join_cranelift(&cfg_function, &cfg_object_path)
                .context("emit Cranelift OGM-65 CFG-join object")?;
            native_gc_codegen::emit_cfg_join_cranelift(&cfg_function, &cfg_repeated_path)
                .context("repeat Cranelift OGM-65 CFG-join object emission")?;
            native_gc_codegen::emit_reentrant_call_cranelift(&transition_object_path)
                .context("emit Cranelift OGM-66 native interpreter transition object")?;
            native_gc_codegen::emit_reentrant_call_cranelift(&transition_repeated_path)
                .context("repeat Cranelift OGM-66 native interpreter transition emission")?;
            native_execution_codegen::emit_cranelift(&execution_function, &execution_object_path)
                .context("emit Cranelift OGM-67 native execution polling object")?;
            native_execution_codegen::emit_cranelift(&execution_function, &execution_repeated_path)
                .context("repeat Cranelift OGM-67 native execution polling object emission")?;
        }
        "llvm" => {
            native_gc_codegen::emit_llvm(function, &object_path)
                .context("emit LLVM OGM-65 allocation object")?;
            native_gc_codegen::emit_llvm(function, &repeated_path)
                .context("repeat LLVM OGM-65 allocation object emission")?;
            native_gc_codegen::emit_cfg_join_llvm(&cfg_function, &cfg_object_path)
                .context("emit LLVM OGM-65 CFG-join object")?;
            native_gc_codegen::emit_cfg_join_llvm(&cfg_function, &cfg_repeated_path)
                .context("repeat LLVM OGM-65 CFG-join object emission")?;
            native_gc_codegen::emit_reentrant_call_llvm(&transition_object_path)
                .context("emit LLVM OGM-66 native interpreter transition object")?;
            native_gc_codegen::emit_reentrant_call_llvm(&transition_repeated_path)
                .context("repeat LLVM OGM-66 native interpreter transition emission")?;
            native_execution_codegen::emit_llvm(&execution_function, &execution_object_path)
                .context("emit LLVM OGM-67 native execution polling object")?;
            native_execution_codegen::emit_llvm(&execution_function, &execution_repeated_path)
                .context("repeat LLVM OGM-67 native execution polling object emission")?;
        }
        _ => anyhow::bail!("unknown native backend {backend}"),
    }

    let object_bytes = fs::read(&object_path)?;
    let repeated_bytes = fs::read(&repeated_path)?;
    ensure!(
        object_bytes == repeated_bytes,
        "{backend} OGM-65 allocation object emission is not deterministic"
    );
    let cfg_object_bytes = fs::read(&cfg_object_path)?;
    let cfg_repeated_bytes = fs::read(&cfg_repeated_path)?;
    ensure!(
        cfg_object_bytes == cfg_repeated_bytes,
        "{backend} OGM-65 CFG-join object emission is not deterministic"
    );
    let transition_object_bytes = fs::read(&transition_object_path)?;
    let transition_repeated_bytes = fs::read(&transition_repeated_path)?;
    ensure!(
        transition_object_bytes == transition_repeated_bytes,
        "{backend} OGM-66 native interpreter transition object emission is not deterministic"
    );
    let execution_object_bytes = fs::read(&execution_object_path)?;
    let execution_repeated_bytes = fs::read(&execution_repeated_path)?;
    ensure!(
        execution_object_bytes == execution_repeated_bytes,
        "{backend} OGM-67 native execution poll object emission is not deterministic"
    );

    let object_crc32 = format!("{:08x}", crc32fast::hash(&object_bytes));
    let (sections, symbols, relocations, required_symbols) =
        allocation_object_inventory(&object_path)?;
    let cfg_object_crc32 = format!("{:08x}", crc32fast::hash(&cfg_object_bytes));
    let (cfg_sections, cfg_symbols, cfg_relocations, cfg_required_symbols) =
        cfg_join_object_inventory(&cfg_object_path)?;
    let transition_object_crc32 = format!("{:08x}", crc32fast::hash(&transition_object_bytes));
    let (
        transition_sections,
        transition_symbols,
        transition_relocations,
        transition_required_symbols,
    ) = reentrant_call_object_inventory(&transition_object_path)?;
    let execution_object_crc32 = format!("{:08x}", crc32fast::hash(&execution_object_bytes));
    let (execution_sections, execution_symbols, execution_relocations, execution_required_symbols) =
        execution_object_inventory(&execution_object_path)?;
    let execution_plan = native_execution_codegen::build_codegen_plan(&execution_function)?;
    let execution_metadata_size = native_execution_codegen::metadata_bytes(&execution_plan).len();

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

    let cfg_plan = native_gc_codegen::build_cfg_join_codegen_plan(&cfg_function)?;
    let cfg_metadata_size = native_gc_codegen::cfg_join_metadata_bytes(&cfg_plan)?.len();
    let cfg_safepoints = cfg_function
        .gc_frame
        .safepoints
        .iter()
        .map(|map| {
            json!({
                "id": map.id,
                "kind": format!("{:?}", map.kind),
                "block_id": map.block_id,
                "edge_target": map.edge_target,
                "live_values": map.live_values,
                "live_slots": map.live_slots,
                "edge_transfers": map.edge_transfers.iter().map(|transfer| json!({
                    "source_value_id": transfer.source_value_id,
                    "destination_value_id": transfer.destination_value_id,
                    "source_slot": transfer.source_slot,
                    "destination_slot": transfer.destination_slot
                })).collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>();

    let (host, host_stdout) = link_and_run_host(
        backend,
        &object_path,
        &cfg_object_path,
        &transition_object_path,
        &execution_object_path,
        root,
    )?;
    fs::remove_file(&repeated_path).ok();
    fs::remove_file(&cfg_repeated_path).ok();
    fs::remove_file(&transition_repeated_path).ok();
    fs::remove_file(&execution_repeated_path).ok();
    Ok(json!({
        "backend": backend,
        "target": target_lexicon::HOST.to_string(),
        "allocation_object_file": object_path.display().to_string(),
        "allocation_object_size_bytes": object_bytes.len(),
        "allocation_object_crc32": object_crc32,
        "allocation_object_sections": sections,
        "allocation_object_symbols": symbols,
        "allocation_object_relocations": relocations,
        "allocation_required_runtime_symbols": required_symbols,
        "allocation_deterministic_reemission": true,
        "allocation_metadata_bytes": metadata_size,
        "allocation_function_id": codegen_plan.function_id,
        "allocation_root_slot_count": codegen_plan.root_slot_count,
        "allocation_safepoints": safepoints,
        "cfg_join_object_file": cfg_object_path.display().to_string(),
        "cfg_join_object_size_bytes": cfg_object_bytes.len(),
        "cfg_join_object_crc32": cfg_object_crc32,
        "cfg_join_object_sections": cfg_sections,
        "cfg_join_object_symbols": cfg_symbols,
        "cfg_join_object_relocations": cfg_relocations,
        "cfg_join_required_runtime_symbols": cfg_required_symbols,
        "cfg_join_deterministic_reemission": true,
        "cfg_join_metadata_bytes": cfg_metadata_size,
        "cfg_join_function_id": cfg_plan.function_id,
        "cfg_join_root_slot_count": cfg_plan.root_slot_count,
        "cfg_join_safepoints": cfg_safepoints,
        "ogm66_transition_object_file": transition_object_path.display().to_string(),
        "ogm66_transition_object_size_bytes": transition_object_bytes.len(),
        "ogm66_transition_object_crc32": transition_object_crc32,
        "ogm66_transition_object_sections": transition_sections,
        "ogm66_transition_object_symbols": transition_symbols,
        "ogm66_transition_object_relocations": transition_relocations,
        "ogm66_transition_required_runtime_symbols": transition_required_symbols,
        "ogm66_transition_deterministic_reemission": true,
        "ogm66_transition_metadata_bytes": native_gc_codegen::reentrant_call_metadata_bytes()?.len(),
        "ogm66_transition_function_id": native_gc_codegen::REENTRANT_CALL_FUNCTION_ID,
        "ogm66_transition_live_root_slots": [0, 1, 2],
        "ogm66_transition_runtime_execution": "passed",
        "ogm67_execution_object_file": execution_object_path.display().to_string(),
        "ogm67_execution_object_size_bytes": execution_object_bytes.len(),
        "ogm67_execution_object_crc32": execution_object_crc32,
        "ogm67_execution_object_sections": execution_sections,
        "ogm67_execution_object_symbols": execution_symbols,
        "ogm67_execution_object_relocations": execution_relocations,
        "ogm67_execution_required_runtime_symbols": execution_required_symbols,
        "ogm67_execution_deterministic_reemission": true,
        "ogm67_execution_metadata_bytes": execution_metadata_size,
        "ogm67_execution_work_unit_version": 1,
        "ogm67_execution_function_id": execution_plan.function_id,
        "ogm67_execution_root_slot_count": 0,
        "ogm67_execution_max_work_units_per_poll": native_execution_codegen::MAX_WORK_UNITS_PER_POLL,
        "ogm67_execution_poll_safepoints": {
            "function_entry": execution_plan.entry,
            "entry_to_loop": execution_plan.entry_to_loop,
            "loop_header": execution_plan.loop_header,
            "loop_to_body": execution_plan.loop_to_body,
            "increment_after": execution_plan.increment_after,
            "conversion_after": execution_plan.conversion_after,
            "body_to_loop_back_edge": execution_plan.body_to_loop,
            "loop_to_exit": execution_plan.loop_to_exit,
            "function_return": execution_plan.function_return
        },
        "ogm67_execution_frame_cleanup_safepoint": execution_plan.cleanup,
        "ogm67_execution_runtime_execution": "passed",
        "ogm67_poll_overhead_measurement": serde_json::from_str::<JsonValue>(
            host_stdout
                .lines()
                .find_map(|line| line.strip_prefix("OGM67_NATIVE_EXECUTION_METRICS "))
                .ok_or_else(|| anyhow::anyhow!("missing OGM-67 poll-overhead metrics"))?
        )?,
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
        "task": "OGM-67",
        "result": "passed",
        "proof_scope": "generated host-native OGM-65/66/67 objects linked into the real Engine -> Runtime -> Context embedding host; shared fuel/cancellation/deadline and frame unwind proved on x86_64-unknown-linux-gnu only",
        "prerequisite_proofs": ["OGM-65", "OGM-66"],
        "ogm66_transition_proof_scope": "bounded generated Cranelift/LLVM entry calls the public Runtime ABI 1.2 interpreter-call adapter while a precise native shadow-root frame is active; general Core IR js.call/host.call lowering remains fail-closed and out of scope",
        "ogm67_execution_proof_scope": "canonical verified Core IR Number/F64 loop with one canonical work unit per operation/CFG edge, entry/back-edge/safepoint polling and exact empty GC root maps; production backend selection remains disabled",
        "production_backend_selected": false,
        "target": target,
        "runtime_abi": {"major": abi.major, "minor": abi.minor, "patch": abi.patch},
        "native_root_protocol_version": 1,
        "native_execution_poll_feature": true,
        "native_candidates": candidates
    });
    let report_path = output.join("ogm65-native-gc-report.json");
    fs::write(&report_path, serde_json::to_vec_pretty(&report)?)
        .with_context(|| format!("write OGM-65 report {}", report_path.display()))?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
