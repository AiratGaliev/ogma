#![recursion_limit = "512"]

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
use ogma_compiler::bytecode::compile_function;
use ogma_core_ir::parse_and_verify;
use ogma_frontend::{ParseRequestOptions, SourceFile, parse};
use ogma_hybrid_artifacts::{
    BackendCandidate, FunctionSelectionInput, HostModuleDefinition, HybridBuildInput,
    ModuleGraphInput, ModuleReference, NativeEntryCandidate, NativeModuleEntryRecord,
    NativeObjectInput, PortableArtifactInput, ProfileMode, RuntimeAbiRecord, SelectionOverride,
    build_manifest, initial_node_module_definition, sha256_hex,
};
use oxc_allocator::Allocator;
use serde_json::{Value as JsonValue, json};
use std::{
    collections::{BTreeMap, BTreeSet},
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

fn lower_native_reentrant_call_fixture() -> Result<NativeFunction> {
    let document = parse_and_verify(include_str!("../../fixtures/ogm66-native-js-call.json"))
        .map_err(|diagnostics| {
            anyhow::anyhow!("verify OGM-66 native JS-call Core IR fixture: {diagnostics:?}")
        })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!(
                "OGM-66 Core IR js.call fixture did not enter the native lowering pipeline: {reasons:?}"
            )
        }
    }
}

fn lower_native_reentrant_host_call_fixture() -> Result<NativeFunction> {
    let document = parse_and_verify(include_str!("../../fixtures/ogm66-native-host-call.json"))
        .map_err(|diagnostics| {
            anyhow::anyhow!("verify OGM-66 native host-call Core IR fixture: {diagnostics:?}")
        })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!("OGM-66 static host-call fixture did not lower natively: {reasons:?}")
        }
    }
}

fn lower_native_reentrant_construct_fixture() -> Result<NativeFunction> {
    let document = parse_and_verify(include_str!(
        "../../fixtures/ogm66-native-js-construct.json"
    ))
    .map_err(|diagnostics| {
        anyhow::anyhow!("verify OGM-66 native JS-construct Core IR fixture: {diagnostics:?}")
    })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!(
                "OGM-66 Core IR js.construct fixture did not enter the native lowering pipeline: {reasons:?}"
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

fn lower_native_gc_property_write_fixture() -> Result<NativeFunction> {
    let source = include_str!("../../fixtures/ogm65-native-gc-property-write.json");
    let document = parse_and_verify(source).map_err(|diagnostics| {
        anyhow::anyhow!("verify OGM-52 property-write Core IR: {diagnostics:?}")
    })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!(
                "OGM-52 static property-write fixture did not lower natively: {reasons:?}"
            )
        }
    }
}

fn lower_native_gc_property_fixture() -> Result<NativeFunction> {
    let source = include_str!("../../fixtures/ogm65-native-gc-property-read.json");
    let document = parse_and_verify(source).map_err(|diagnostics| {
        anyhow::anyhow!("verify OGM-65 portable/native property-read Core IR: {diagnostics:?}")
    })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            anyhow::bail!("OGM-65 static property-read fixture did not lower natively: {reasons:?}")
        }
    }
}

struct HybridManifestObjects<'a> {
    allocation: &'a Path,
    property_read: &'a Path,
    property_write: &'a Path,
    transition: &'a Path,
    construct: &'a Path,
    host_call: &'a Path,
}

fn build_hybrid_manifest(
    backend: &str,
    backend_dir: &Path,
    root: &Path,
    objects: HybridManifestObjects<'_>,
) -> Result<(PathBuf, String, usize)> {
    let backend_candidate = match backend {
        "cranelift" => BackendCandidate::Cranelift,
        "llvm" => BackendCandidate::Llvm,
        _ => anyhow::bail!("unknown hybrid backend candidate {backend}"),
    };

    let allocation_source = include_str!("../../fixtures/ogm65-native-gc-allocation.json");
    let allocation_document = parse_and_verify(allocation_source).map_err(|diagnostics| {
        anyhow::anyhow!("verify OGM-65 portable fallback Core IR: {diagnostics:?}")
    })?;
    let allocation_function = compile_function(&allocation_document).map_err(|diagnostics| {
        anyhow::anyhow!("compile OGM-65 portable fallback OGMB: {diagnostics:?}")
    })?;

    let property_source = include_str!("../../fixtures/ogm65-native-gc-property-read.json");
    let property_document = parse_and_verify(property_source).map_err(|diagnostics| {
        anyhow::anyhow!("verify OGM-65 property-read portable Core IR: {diagnostics:?}")
    })?;
    let property_function = compile_function(&property_document).map_err(|diagnostics| {
        anyhow::anyhow!("compile OGM-65 static property-read portable OGMB: {diagnostics:?}")
    })?;
    let property_write_source = include_str!("../../fixtures/ogm65-native-gc-property-write.json");
    let property_write_document =
        parse_and_verify(property_write_source).map_err(|diagnostics| {
            anyhow::anyhow!("verify OGM-52 property-write portable Core IR: {diagnostics:?}")
        })?;
    let property_write_function =
        compile_function(&property_write_document).map_err(|diagnostics| {
            anyhow::anyhow!("compile OGM-52 property-write portable OGMB: {diagnostics:?}")
        })?;

    let dynamic_source = include_str!("../../fixtures/ogm68-hybrid.js");
    let dynamic_uri = "memory:///ogm68-hybrid.js";
    let allocator = Allocator::default();
    let source = SourceFile::new("ogm68-hybrid", dynamic_uri, None, dynamic_source)
        .context("create OGM-68 dynamic fallback source")?;
    let parsed =
        parse(&allocator, &source, ParseRequestOptions::default()).map_err(|diagnostics| {
            anyhow::anyhow!("parse OGM-68 dynamic fallback source: {diagnostics:?}")
        })?;
    let core_ir = ogma_compiler::compile(&parsed).map_err(|diagnostics| {
        anyhow::anyhow!("lower OGM-68 dynamic fallback source: {diagnostics:?}")
    })?;
    let dynamic_document = core_ir
        .functions
        .iter()
        .find(|document| document.function.name == "dynamicFallback")
        .context("OGM-68 dynamicFallback Core IR function is missing")?;
    let ineligibility_reasons = match lower_function(dynamic_document)? {
        LoweringDecision::PortableFallback { reasons } => reasons
            .into_iter()
            .map(|item| item.code)
            .collect::<Vec<_>>(),
        LoweringDecision::Native { .. } => {
            anyhow::bail!("dynamicFallback unexpectedly entered native lowering")
        }
    };
    ensure!(
        ineligibility_reasons
            .iter()
            .any(|code| code == "native.dynamic_add_fallback"),
        "dynamicFallback did not preserve the native.dynamic_add_fallback diagnostic: {ineligibility_reasons:?}"
    );
    // Compile the complete source unit, not only dynamicFallback in isolation.
    // Its OGMB record references the module's parent lexical environment, so the
    // root/program artifact and all sibling function artifacts must be loaded as
    // one compilation unit by Runtime.
    let dynamic_module = core_ir.emit_bytecode().map_err(|error| {
        anyhow::anyhow!("compile OGM-68 dynamic fallback module to OGMB: {error:?}")
    })?;
    let dynamic_function = dynamic_module
        .functions
        .iter()
        .find(|function| function.name == "dynamicFallback")
        .context("OGM-68 dynamicFallback OGMB function is missing")?;

    let allocation_module_id = "ogm65-native-gc";
    let property_module_id = "ogm66-native-property-read";
    let property_write_module_id = "ogm52-native-property-write";
    let dynamic_module_id = "ogm68-hybrid";
    let allocation_relative_path = "portable/ogm65-native-gc/ogm65-native-gc-allocation.ogmb";
    let property_relative_path =
        "portable/ogm66-native-property-read/ogm66-native-property-read.ogmb";
    let property_write_relative_path =
        "portable/ogm52-native-property-write/ogm52-native-property-write.ogmb";
    let dynamic_relative_path = "portable/ogm68-hybrid/ogm68-dynamic-fallback.ogmb";
    let allocation_artifact_path = backend_dir.join(allocation_relative_path);
    fs::create_dir_all(
        allocation_artifact_path
            .parent()
            .context("allocation artifact has no parent")?,
    )?;
    fs::write(
        &allocation_artifact_path,
        &allocation_function.artifact.bytes,
    )?;
    let property_artifact_path = backend_dir.join(property_relative_path);
    fs::create_dir_all(
        property_artifact_path
            .parent()
            .context("property-read artifact has no parent")?,
    )?;
    fs::write(&property_artifact_path, &property_function.artifact.bytes)?;
    let property_write_artifact_path = backend_dir.join(property_write_relative_path);
    fs::create_dir_all(
        property_write_artifact_path
            .parent()
            .context("property-write artifact has no parent")?,
    )?;
    fs::write(
        &property_write_artifact_path,
        &property_write_function.artifact.bytes,
    )?;

    let mut dynamic_portable_artifacts = Vec::with_capacity(dynamic_module.functions.len());
    let mut dynamic_function_selections = Vec::with_capacity(dynamic_module.functions.len());
    for (index, function) in dynamic_module.functions.iter().enumerate() {
        let artifact_id = format!("ogmb:{dynamic_module_id}:{}", function.id);
        let relative_path = if function.id == dynamic_function.id {
            dynamic_relative_path.to_owned()
        } else {
            format!("portable/ogm68-hybrid/module-function-{index:03}.ogmb")
        };
        let artifact_path = backend_dir.join(&relative_path);
        fs::create_dir_all(
            artifact_path
                .parent()
                .context("dynamic module artifact has no parent")?,
        )?;
        fs::write(&artifact_path, &function.artifact.bytes)?;
        dynamic_portable_artifacts.push(PortableArtifactInput {
            id: artifact_id.clone(),
            module_id: dynamic_module_id.to_owned(),
            function_id: function.id.clone(),
            function_name: function.name.clone(),
            relative_path,
            bytes: function.artifact.bytes.clone(),
        });

        let is_dynamic_fallback = function.id == dynamic_function.id;
        dynamic_function_selections.push(FunctionSelectionInput {
            module_id: dynamic_module_id.to_owned(),
            function_id: function.id.clone(),
            function_name: function.name.clone(),
            portable_artifact_id: artifact_id,
            native_candidate: None,
            native_ineligibility_reasons: if is_dynamic_fallback {
                ineligibility_reasons.clone()
            } else {
                Vec::new()
            },
            profitability: None,
            selection_override: if is_dynamic_fallback {
                SelectionOverride::Auto
            } else {
                SelectionOverride::ForceInterpreter
            },
            source_uri: dynamic_uri.to_owned(),
            source_sha256: sha256_hex(dynamic_source.as_bytes()),
        });
    }
    let allocation_object_bytes = fs::read(objects.allocation).with_context(|| {
        format!(
            "read native allocation object {}",
            objects.allocation.display()
        )
    })?;
    let property_object_bytes = fs::read(objects.property_read).with_context(|| {
        format!(
            "read native static property-read object {}",
            objects.property_read.display()
        )
    })?;
    let property_write_object_bytes = fs::read(objects.property_write).with_context(|| {
        format!(
            "read native static property-write object {}",
            objects.property_write.display()
        )
    })?;
    let transition_object_bytes = fs::read(objects.transition).with_context(|| {
        format!(
            "read native transition object {}",
            objects.transition.display()
        )
    })?;
    let construct_object_bytes = fs::read(objects.construct).with_context(|| {
        format!(
            "read native construct object {}",
            objects.construct.display()
        )
    })?;
    let host_call_object_bytes = fs::read(objects.host_call).with_context(|| {
        format!(
            "read native host-call object {}",
            objects.host_call.display()
        )
    })?;

    let mut module_graph = ModuleGraphInput::default();
    let node_module = initial_node_module_definition("module", &["isBuiltin".to_owned()])?;
    module_graph.roots.insert(node_module.specifier.clone());
    module_graph.runtime_imports.push(ModuleReference {
        from: "application".to_owned(),
        specifier: node_module.specifier.clone(),
        imported_names: BTreeSet::from(["isBuiltin".to_owned()]),
    });
    module_graph.modules.push(node_module);
    let native_transition_module = HostModuleDefinition::host(
        "ogma:runtime.native-interpreter-transition",
        "1.0.0",
        BTreeSet::new(),
        BTreeSet::from(["call".to_owned(), "construct".to_owned()]),
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
    );
    module_graph
        .roots
        .insert(native_transition_module.specifier.clone());
    module_graph.modules.push(native_transition_module);
    module_graph.native_module_references.push(ModuleReference {
        from: "application".to_owned(),
        specifier: "ogma:runtime.native-interpreter-transition".to_owned(),
        imported_names: BTreeSet::from(["call".to_owned(), "construct".to_owned()]),
    });
    let native_host_call_module = HostModuleDefinition::host(
        "ogma:runtime.native-host-capability-call",
        "1.0.0",
        BTreeSet::new(),
        BTreeSet::from(["call".to_owned()]),
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
    );
    module_graph
        .roots
        .insert(native_host_call_module.specifier.clone());
    module_graph.modules.push(native_host_call_module);
    module_graph.native_module_references.push(ModuleReference {
        from: "application".to_owned(),
        specifier: "ogma:runtime.native-host-capability-call".to_owned(),
        imported_names: BTreeSet::from(["call".to_owned()]),
    });

    let abi = ogma_embedding::ogma_abi_version();
    let source_revision = Command::new("git")
        .arg("rev-parse")
        .arg("HEAD")
        .current_dir(root)
        .output()
        .context("read source revision for hybrid manifest")?;
    ensure!(
        source_revision.status.success(),
        "git rev-parse HEAD failed"
    );
    let source_revision = String::from_utf8_lossy(&source_revision.stdout)
        .trim()
        .to_owned();

    let allocation_id = format!("ogmb:{allocation_module_id}:{}", allocation_function.id);
    let property_id = format!("ogmb:{property_module_id}:{}", property_function.id);
    let property_write_id = format!(
        "ogmb:{property_write_module_id}:{}",
        property_write_function.id
    );
    let mut portable_artifacts = vec![
        PortableArtifactInput {
            id: allocation_id.clone(),
            module_id: allocation_module_id.to_owned(),
            function_id: allocation_function.id.clone(),
            function_name: allocation_function.name.clone(),
            relative_path: allocation_relative_path.to_owned(),
            bytes: allocation_function.artifact.bytes,
        },
        PortableArtifactInput {
            id: property_id.clone(),
            module_id: property_module_id.to_owned(),
            function_id: property_function.id.clone(),
            function_name: property_function.name.clone(),
            relative_path: property_relative_path.to_owned(),
            bytes: property_function.artifact.bytes,
        },
        PortableArtifactInput {
            id: property_write_id.clone(),
            module_id: property_write_module_id.to_owned(),
            function_id: property_write_function.id.clone(),
            function_name: property_write_function.name.clone(),
            relative_path: property_write_relative_path.to_owned(),
            bytes: property_write_function.artifact.bytes,
        },
    ];
    portable_artifacts.extend(dynamic_portable_artifacts);

    let mut functions = vec![FunctionSelectionInput {
        module_id: allocation_module_id.to_owned(),
        function_id: allocation_function.id.clone(),
        function_name: allocation_function.name.clone(),
        portable_artifact_id: allocation_id,
        native_candidate: Some(NativeEntryCandidate {
            object_id: "ogm65-native-gc".to_owned(),
            symbol: native_gc_codegen::ENTRY_SYMBOL.to_owned(),
            calling_convention: "C".to_owned(),
            signature: "ogma.native.gc-object-probe.v1".to_owned(),
        }),
        native_ineligibility_reasons: Vec::new(),
        profitability: None,
        selection_override: SelectionOverride::ForceNativeCandidate,
        source_uri: "benchmarks/backend-codegen/fixtures/ogm65-native-gc-allocation.json"
            .to_owned(),
        source_sha256: sha256_hex(allocation_source.as_bytes()),
    }];
    functions.push(FunctionSelectionInput {
        module_id: property_module_id.to_owned(),
        function_id: property_function.id.clone(),
        function_name: property_function.name.clone(),
        portable_artifact_id: property_id,
        native_candidate: Some(NativeEntryCandidate {
            object_id: "ogm66-native-property-read".to_owned(),
            symbol: native_gc_codegen::PROPERTY_ENTRY_SYMBOL.to_owned(),
            calling_convention: "C".to_owned(),
            signature: "ogma.native.gc-property-read.v1".to_owned(),
        }),
        native_ineligibility_reasons: Vec::new(),
        profitability: None,
        selection_override: SelectionOverride::ForceNativeCandidate,
        source_uri: "benchmarks/backend-codegen/fixtures/ogm65-native-gc-property-read.json"
            .to_owned(),
        source_sha256: sha256_hex(property_source.as_bytes()),
    });
    functions.push(FunctionSelectionInput {
        module_id: property_write_module_id.to_owned(),
        function_id: property_write_function.id.clone(),
        function_name: property_write_function.name.clone(),
        portable_artifact_id: property_write_id,
        native_candidate: Some(NativeEntryCandidate {
            object_id: "ogm52-native-property-write".to_owned(),
            symbol: native_gc_codegen::PROPERTY_WRITE_ENTRY_SYMBOL.to_owned(),
            calling_convention: "C".to_owned(),
            signature: "ogma.native.gc-property-write.v1".to_owned(),
        }),
        native_ineligibility_reasons: Vec::new(),
        profitability: None,
        selection_override: SelectionOverride::ForceNativeCandidate,
        source_uri: "benchmarks/backend-codegen/fixtures/ogm65-native-gc-property-write.json"
            .to_owned(),
        source_sha256: sha256_hex(property_write_source.as_bytes()),
    });
    functions.extend(dynamic_function_selections);

    let manifest = build_manifest(HybridBuildInput {
        profile_mode: ProfileMode::HybridCandidate,
        module_profile_modes: BTreeMap::new(),
        backend_candidate: Some(backend_candidate),
        compiler_revision: source_revision.clone(),
        required_runtime_revision: source_revision,
        target_triple: target_lexicon::HOST.to_string(),
        runtime_abi: RuntimeAbiRecord {
            major: abi.major,
            minimum_minor: abi.minor,
            patch: abi.patch,
            feature_bits: ogma_embedding::FEATURE_NATIVE_ROOT_FRAMES
                | ogma_embedding::FEATURE_NATIVE_EXECUTION_POLLS
                | ogma_embedding::FEATURE_PROPERTY_READS
                | ogma_embedding::FEATURE_PROPERTY_WRITES
                | ogma_embedding::FEATURE_EXECUTION_CONSTRUCTS
                | ogma_embedding::FEATURE_HOST_CAPABILITY_CALLS,
        },
        feature_flags: BTreeSet::new(),
        runtime_component_profile: None,
        module_graph,
        native_objects: vec![
            NativeObjectInput {
                id: "ogm65-native-gc".to_owned(),
                relative_path: "ogma-native-gc.o".to_owned(),
                bytes: allocation_object_bytes,
            },
            NativeObjectInput {
                id: "ogm66-native-property-read".to_owned(),
                relative_path: "ogma-native-property-read.o".to_owned(),
                bytes: property_object_bytes,
            },
            NativeObjectInput {
                id: "ogm52-native-property-write".to_owned(),
                relative_path: "ogma-native-property-write.o".to_owned(),
                bytes: property_write_object_bytes,
            },
            NativeObjectInput {
                id: "ogm66-native-transition".to_owned(),
                relative_path: "ogma-native-interpreter-transition.o".to_owned(),
                bytes: transition_object_bytes,
            },
            NativeObjectInput {
                id: "ogm66-native-construct".to_owned(),
                relative_path: "ogma-native-interpreter-construct.o".to_owned(),
                bytes: construct_object_bytes,
            },
            NativeObjectInput {
                id: "ogm66-native-host-call".to_owned(),
                relative_path: "ogma-native-host-call.o".to_owned(),
                bytes: host_call_object_bytes,
            },
        ],
        native_module_entries: vec![
            NativeModuleEntryRecord {
                module_id: "ogma:runtime.native-interpreter-transition".to_owned(),
                object_id: "ogm66-native-transition".to_owned(),
                export_name: "call".to_owned(),
                symbol: native_gc_codegen::REENTRANT_CALL_ENTRY_SYMBOL.to_owned(),
                calling_convention: "C".to_owned(),
                signature: "ogma.runtime.native-interpreter-transition.v1".to_owned(),
            },
            NativeModuleEntryRecord {
                module_id: "ogma:runtime.native-interpreter-transition".to_owned(),
                object_id: "ogm66-native-construct".to_owned(),
                export_name: "construct".to_owned(),
                symbol: native_gc_codegen::REENTRANT_CONSTRUCT_ENTRY_SYMBOL.to_owned(),
                calling_convention: "C".to_owned(),
                signature: "ogma.runtime.native-interpreter-construct.v1".to_owned(),
            },
            NativeModuleEntryRecord {
                module_id: "ogma:runtime.native-host-capability-call".to_owned(),
                object_id: "ogm66-native-host-call".to_owned(),
                export_name: "call".to_owned(),
                symbol: native_gc_codegen::REENTRANT_HOST_CALL_ENTRY_SYMBOL.to_owned(),
                calling_convention: "C".to_owned(),
                signature: "ogma.runtime.native-host-capability-call.v1".to_owned(),
            },
        ],
        portable_artifacts,
        functions,
    })?;

    let manifest_path = backend_dir.join("hybrid.ogma-manifest");
    let manifest_bytes = manifest.to_deterministic_json()?;
    fs::write(&manifest_path, &manifest_bytes)
        .with_context(|| format!("write hybrid manifest {}", manifest_path.display()))?;
    manifest.validate_artifacts(backend_dir)?;
    let digest = sha256_hex(&manifest_bytes);
    Ok((manifest_path, digest, manifest.functions.len()))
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

fn property_read_object_inventory(path: &Path) -> Result<(usize, usize, usize, Vec<String>)> {
    object_inventory_with_symbols(
        path,
        BTreeSet::from([
            "ogma_context_get_property".to_owned(),
            "ogma_context_release_value".to_owned(),
            "ogma_native_frame_enter".to_owned(),
            "ogma_native_frame_leave".to_owned(),
            "ogma_native_frame_retain_root".to_owned(),
            "ogma_native_frame_safepoint".to_owned(),
        ]),
        native_gc_codegen::PROPERTY_ENTRY_SYMBOL,
        native_gc_codegen::PROPERTY_METADATA_SYMBOL,
    )
}

fn property_write_object_inventory(path: &Path) -> Result<(usize, usize, usize, Vec<String>)> {
    object_inventory_with_symbols(
        path,
        BTreeSet::from([
            "ogma_context_set_property".to_owned(),
            "ogma_context_release_value".to_owned(),
            "ogma_native_frame_enter".to_owned(),
            "ogma_native_frame_leave".to_owned(),
            "ogma_native_frame_retain_root".to_owned(),
            "ogma_native_frame_safepoint".to_owned(),
        ]),
        native_gc_codegen::PROPERTY_WRITE_ENTRY_SYMBOL,
        native_gc_codegen::PROPERTY_WRITE_METADATA_SYMBOL,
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
            native_gc_codegen::REENTRANT_CALL_PUBLISH_SYMBOL.to_owned(),
        ]),
        native_gc_codegen::REENTRANT_CALL_ENTRY_SYMBOL,
        native_gc_codegen::REENTRANT_CALL_METADATA_SYMBOL,
    )
}

fn reentrant_construct_object_inventory(path: &Path) -> Result<(usize, usize, usize, Vec<String>)> {
    object_inventory_with_symbols(
        path,
        BTreeSet::from([
            "ogma_native_frame_enter".to_owned(),
            "ogma_native_frame_leave".to_owned(),
            "ogma_native_frame_safepoint".to_owned(),
            "ogma_ogm66_context_construct_adapter".to_owned(),
            native_gc_codegen::REENTRANT_CALL_PUBLISH_SYMBOL.to_owned(),
        ]),
        native_gc_codegen::REENTRANT_CONSTRUCT_ENTRY_SYMBOL,
        native_gc_codegen::REENTRANT_CONSTRUCT_METADATA_SYMBOL,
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

struct NativeCandidateObjects<'a> {
    allocation: &'a Path,
    cfg_join: &'a Path,
    property_read: &'a Path,
    property_write: &'a Path,
    transition: &'a Path,
    construct: &'a Path,
    host_call: &'a Path,
    execution: &'a Path,
}

fn link_and_run_host(
    backend: &str,
    objects: NativeCandidateObjects<'_>,
    hybrid_manifest_path: &Path,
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
        .arg(format!("link-arg={}", objects.allocation.display()))
        .arg("-C")
        .arg(format!("link-arg={}", objects.cfg_join.display()))
        .arg("-C")
        .arg(format!("link-arg={}", objects.property_read.display()))
        .arg("-C")
        .arg(format!("link-arg={}", objects.property_write.display()))
        .arg("-C")
        .arg(format!("link-arg={}", objects.transition.display()))
        .arg("-C")
        .arg(format!("link-arg={}", objects.construct.display()))
        .arg("-C")
        .arg(format!("link-arg={}", objects.host_call.display()))
        .arg("-C")
        .arg(format!("link-arg={}", objects.execution.display()));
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
        .arg(hybrid_manifest_path)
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
        stdout.contains("OGM66_NATIVE_PROPERTY_READ_OK"),
        "{backend} linked Runtime host did not execute native property-read proof\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    ensure!(
        stdout.contains("OGM52_NATIVE_PROPERTY_WRITE_OK"),
        "{backend} linked Runtime host did not execute native property-write proof\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    ensure!(
        stdout.contains("OGM65_NATIVE_GC_OK")
            && stdout.contains("OGM66_NATIVE_CONSTRUCT_OK")
            && stdout.contains("OGM66_NATIVE_HOST_CALL_OK")
            && stdout.contains("OGM66_NATIVE_INTERPRETER_OK")
            && stdout.contains("OGM67_NATIVE_EXECUTION_OK")
            && stdout.contains("OGM68_HYBRID_RUNTIME_OK"),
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
    let property_object_path = backend_dir.join("ogma-native-property-read.o");
    let property_repeated_path = backend_dir.join("ogma-native-property-read-repeat.o");
    let property_write_object_path = backend_dir.join("ogma-native-property-write.o");
    let property_write_repeated_path = backend_dir.join("ogma-native-property-write-repeat.o");
    let transition_object_path = backend_dir.join("ogma-native-interpreter-transition.o");
    let transition_repeated_path = backend_dir.join("ogma-native-interpreter-transition-repeat.o");
    let construct_object_path = backend_dir.join("ogma-native-interpreter-construct.o");
    let construct_repeated_path = backend_dir.join("ogma-native-interpreter-construct-repeat.o");
    let host_call_object_path = backend_dir.join("ogma-native-host-call.o");
    let host_call_repeated_path = backend_dir.join("ogma-native-host-call-repeat.o");
    let cfg_function = lower_native_gc_join_fixture()?;
    let property_function = lower_native_gc_property_fixture()?;
    let property_plan = native_gc_codegen::build_codegen_plan(&property_function)?;
    let property_write_function = lower_native_gc_property_write_fixture()?;
    let property_write_plan = native_gc_codegen::build_codegen_plan(&property_write_function)?;
    let transition_function = lower_native_reentrant_call_fixture()?;
    let transition_plan =
        native_gc_codegen::build_reentrant_call_codegen_plan(&transition_function)?;
    let construct_function = lower_native_reentrant_construct_fixture()?;
    let construct_plan =
        native_gc_codegen::build_reentrant_construct_codegen_plan(&construct_function)?;
    let host_call_function = lower_native_reentrant_host_call_fixture()?;
    let host_call_plan =
        native_gc_codegen::build_reentrant_host_call_codegen_plan(&host_call_function)?;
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
            native_gc_codegen::emit_cranelift(&property_function, &property_object_path)
                .context("emit Cranelift OGM-66 static property-read object")?;
            native_gc_codegen::emit_cranelift(&property_function, &property_repeated_path)
                .context("repeat Cranelift OGM-66 static property-read emission")?;
            native_gc_codegen::emit_cranelift(
                &property_write_function,
                &property_write_object_path,
            )
            .context("emit Cranelift OGM-52 static property-write object")?;
            native_gc_codegen::emit_cranelift(
                &property_write_function,
                &property_write_repeated_path,
            )
            .context("repeat Cranelift OGM-52 static property-write emission")?;
            native_gc_codegen::emit_reentrant_call_cranelift(
                &transition_function,
                &transition_object_path,
            )
            .context("emit Cranelift OGM-66 object from verified Core IR js.call")?;
            native_gc_codegen::emit_reentrant_call_cranelift(
                &transition_function,
                &transition_repeated_path,
            )
            .context("repeat Cranelift OGM-66 Core IR call-boundary emission")?;
            native_gc_codegen::emit_reentrant_construct_cranelift(
                &construct_function,
                &construct_object_path,
            )
            .context("emit Cranelift OGM-66 standard Core IR construction object")?;
            native_gc_codegen::emit_reentrant_construct_cranelift(
                &construct_function,
                &construct_repeated_path,
            )
            .context("repeat Cranelift OGM-66 standard construction object emission")?;
            native_gc_codegen::emit_reentrant_host_call_cranelift(
                &host_call_function,
                &host_call_object_path,
            )
            .context("emit Cranelift OGM-66 ABI 1.8 static host-call object")?;
            native_gc_codegen::emit_reentrant_host_call_cranelift(
                &host_call_function,
                &host_call_repeated_path,
            )
            .context("repeat Cranelift OGM-66 static host-call object emission")?;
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
            native_gc_codegen::emit_llvm(&property_function, &property_object_path)
                .context("emit LLVM OGM-66 static property-read object")?;
            native_gc_codegen::emit_llvm(&property_function, &property_repeated_path)
                .context("repeat LLVM OGM-66 static property-read emission")?;
            native_gc_codegen::emit_llvm(&property_write_function, &property_write_object_path)
                .context("emit LLVM OGM-52 static property-write object")?;
            native_gc_codegen::emit_llvm(&property_write_function, &property_write_repeated_path)
                .context("repeat LLVM OGM-52 static property-write emission")?;
            native_gc_codegen::emit_reentrant_call_llvm(
                &transition_function,
                &transition_object_path,
            )
            .context("emit LLVM OGM-66 object from verified Core IR js.call")?;
            native_gc_codegen::emit_reentrant_call_llvm(
                &transition_function,
                &transition_repeated_path,
            )
            .context("repeat LLVM OGM-66 Core IR call-boundary emission")?;
            native_gc_codegen::emit_reentrant_construct_llvm(
                &construct_function,
                &construct_object_path,
            )
            .context("emit LLVM OGM-66 standard Core IR construction object")?;
            native_gc_codegen::emit_reentrant_construct_llvm(
                &construct_function,
                &construct_repeated_path,
            )
            .context("repeat LLVM OGM-66 standard construction object emission")?;
            native_gc_codegen::emit_reentrant_host_call_llvm(
                &host_call_function,
                &host_call_object_path,
            )
            .context("emit LLVM OGM-66 ABI 1.8 static host-call object")?;
            native_gc_codegen::emit_reentrant_host_call_llvm(
                &host_call_function,
                &host_call_repeated_path,
            )
            .context("repeat LLVM OGM-66 static host-call object emission")?;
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
    let property_object_bytes = fs::read(&property_object_path)?;
    let property_repeated_bytes = fs::read(&property_repeated_path)?;
    ensure!(
        property_object_bytes == property_repeated_bytes,
        "{backend} OGM-66 static property-read object emission is not deterministic"
    );
    let property_write_object_bytes = fs::read(&property_write_object_path)?;
    let property_write_repeated_bytes = fs::read(&property_write_repeated_path)?;
    ensure!(
        property_write_object_bytes == property_write_repeated_bytes,
        "{backend} OGM-52 static property-write object emission is not deterministic"
    );
    let transition_object_bytes = fs::read(&transition_object_path)?;
    let transition_repeated_bytes = fs::read(&transition_repeated_path)?;
    ensure!(
        transition_object_bytes == transition_repeated_bytes,
        "{backend} OGM-66 native interpreter transition object emission is not deterministic"
    );
    let construct_object_bytes = fs::read(&construct_object_path)?;
    let construct_repeated_bytes = fs::read(&construct_repeated_path)?;
    ensure!(
        construct_object_bytes == construct_repeated_bytes,
        "{backend} OGM-66 standard construction object emission is not deterministic"
    );
    let host_call_object_bytes = fs::read(&host_call_object_path)?;
    let host_call_repeated_bytes = fs::read(&host_call_repeated_path)?;
    ensure!(
        host_call_object_bytes == host_call_repeated_bytes,
        "{backend} OGM-66 static host-call object emission is not deterministic"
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
    let property_object_crc32 = format!("{:08x}", crc32fast::hash(&property_object_bytes));
    let (property_sections, property_symbols, property_relocations, property_required_symbols) =
        property_read_object_inventory(&property_object_path)?;
    let property_metadata_size = native_gc_codegen::metadata_bytes(&property_plan)?.len();
    let property_write_object_crc32 =
        format!("{:08x}", crc32fast::hash(&property_write_object_bytes));
    let (
        property_write_sections,
        property_write_symbols,
        property_write_relocations,
        property_write_required_symbols,
    ) = property_write_object_inventory(&property_write_object_path)?;
    let property_write_metadata_size =
        native_gc_codegen::metadata_bytes(&property_write_plan)?.len();
    let transition_object_crc32 = format!("{:08x}", crc32fast::hash(&transition_object_bytes));
    let (
        transition_sections,
        transition_symbols,
        transition_relocations,
        transition_required_symbols,
    ) = reentrant_call_object_inventory(&transition_object_path)?;
    let construct_object_crc32 = format!("{:08x}", crc32fast::hash(&construct_object_bytes));
    let (construct_sections, construct_symbols, construct_relocations, construct_required_symbols) =
        reentrant_construct_object_inventory(&construct_object_path)?;
    let host_call_object_crc32 = format!("{:08x}", crc32fast::hash(&host_call_object_bytes));
    let (host_call_sections, host_call_symbols, host_call_relocations, host_call_required_symbols) =
        object_inventory_with_symbols(
            &host_call_object_path,
            BTreeSet::from([
                "ogma_native_frame_enter".to_owned(),
                "ogma_native_frame_leave".to_owned(),
                "ogma_native_frame_safepoint".to_owned(),
                "ogma_ogm66_context_host_call_adapter".to_owned(),
                "ogma_ogm66_publish_completion_root".to_owned(),
            ]),
            native_gc_codegen::REENTRANT_HOST_CALL_ENTRY_SYMBOL,
            native_gc_codegen::REENTRANT_HOST_CALL_METADATA_SYMBOL,
        )?;
    let execution_object_crc32 = format!("{:08x}", crc32fast::hash(&execution_object_bytes));
    let (execution_sections, execution_symbols, execution_relocations, execution_required_symbols) =
        execution_object_inventory(&execution_object_path)?;
    let execution_plan = native_execution_codegen::build_codegen_plan(&execution_function)?;
    let execution_metadata_size = native_execution_codegen::metadata_bytes(&execution_plan).len();
    let host_call_metadata_size =
        native_gc_codegen::reentrant_call_metadata_bytes(&host_call_plan)?.len();
    let host_call_safepoints = host_call_plan
        .ordered_safepoints
        .iter()
        .map(|map| json!({"id": map.id, "live_slots": map.live_slots}))
        .collect::<Vec<_>>();
    let mut host_call_evidence = json!({
        "object_file": host_call_object_path.display().to_string(),
        "object_size_bytes": host_call_object_bytes.len(),
        "object_crc32": host_call_object_crc32,
        "object_sections": host_call_sections,
        "object_symbols": host_call_symbols,
        "object_relocations": host_call_relocations,
        "required_runtime_symbols": host_call_required_symbols,
        "deterministic_reemission": true,
        "metadata_bytes": host_call_metadata_size,
        "function_id": host_call_plan.function_id,
        "operation_id": host_call_plan.operation_id,
        "capability": host_call_plan.capability,
        "capability_identity": host_call_plan.capability_identity,
        "arguments": host_call_plan.arguments,
        "result": host_call_plan.result,
        "result_slot": host_call_plan.result_slot,
        "root_slot_count": host_call_plan.root_slot_count,
        "entry_root_count": host_call_plan.entry.live_slots.len(),
        "live_root_slots": host_call_plan.entry.live_slots,
        "result_root_slots": host_call_plan.after_call.live_slots,
        "safepoints": host_call_safepoints,
        "runtime_execution": "passed"
    });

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

    let (hybrid_manifest_path, hybrid_manifest_sha256, hybrid_function_count) =
        build_hybrid_manifest(
            backend,
            &backend_dir,
            root,
            HybridManifestObjects {
                allocation: &object_path,
                property_read: &property_object_path,
                property_write: &property_write_object_path,
                transition: &transition_object_path,
                construct: &construct_object_path,
                host_call: &host_call_object_path,
            },
        )?;
    let (host, host_stdout) = link_and_run_host(
        backend,
        NativeCandidateObjects {
            allocation: &object_path,
            cfg_join: &cfg_object_path,
            property_read: &property_object_path,
            property_write: &property_write_object_path,
            transition: &transition_object_path,
            construct: &construct_object_path,
            host_call: &host_call_object_path,
            execution: &execution_object_path,
        },
        &hybrid_manifest_path,
        root,
    )?;
    let host_call_marker = host_stdout
        .lines()
        .find_map(|line| line.strip_prefix("OGM66_NATIVE_HOST_CALL_OK "))
        .context("linked host omitted the ABI 1.8 Normal/Throw/Interrupted completion evidence")?;
    let host_call_fields = host_call_marker
        .split_whitespace()
        .filter_map(|field| field.split_once('='))
        .collect::<std::collections::BTreeMap<_, _>>();
    ensure!(host_call_fields.get("capability") == Some(&"native.host.echo"));
    ensure!(host_call_fields.get("normal_result") == Some(&"42"));
    ensure!(host_call_fields.get("throw_result") == Some(&"-7"));
    ensure!(host_call_fields.get("interrupted") == Some(&"cancelled"));
    ensure!(host_call_fields.get("completion_modes") == Some(&"return,throw,interrupted"));
    ensure!(host_call_fields.get("argument_rooted_across_gc") == Some(&"true"));
    ensure!(host_call_fields.get("native_frames_after") == Some(&"0"));
    let forced_host_call_collections = host_call_fields
        .get("forced_collections")
        .and_then(|value| value.parse::<u64>().ok())
        .context("linked host omitted its ABI 1.8 forced-collection count")?;
    ensure!(
        forced_host_call_collections >= 3,
        "linked ABI 1.8 host.call proof must collect in all completion modes"
    );
    host_call_evidence["runtime_completion_modes"] = json!(["return", "throw", "interrupted"]);
    host_call_evidence["runtime_normal_result"] = json!(42);
    host_call_evidence["runtime_throw_result"] = json!(-7);
    host_call_evidence["runtime_interruption"] = json!("cancelled");
    host_call_evidence["forced_collections"] = json!(forced_host_call_collections);
    fs::remove_file(&repeated_path).ok();
    fs::remove_file(&cfg_repeated_path).ok();
    fs::remove_file(&property_repeated_path).ok();
    fs::remove_file(&property_write_repeated_path).ok();
    fs::remove_file(&transition_repeated_path).ok();
    fs::remove_file(&construct_repeated_path).ok();
    fs::remove_file(&host_call_repeated_path).ok();
    fs::remove_file(&execution_repeated_path).ok();
    let property_write_evidence = json!({
        "object_file": property_write_object_path.display().to_string(),
        "object_size_bytes": property_write_object_bytes.len(),
        "object_crc32": property_write_object_crc32,
        "object_sections": property_write_sections,
        "object_symbols": property_write_symbols,
        "object_relocations": property_write_relocations,
        "required_runtime_symbols": property_write_required_symbols,
        "deterministic_reemission": true,
        "metadata_bytes": property_write_metadata_size,
        "function_id": property_write_plan.function_id,
        "operation_id": property_write_plan.operation_id,
        "static_key": property_write_plan.property_key,
        "assigned_value": property_write_plan.property_value,
        "receiver_kind": "object",
        "root_slot_count": property_write_plan.root_slot_count,
        "entry_root_count": property_write_plan.entry.live_slots.len(),
        "entry_live_slots": property_write_plan.entry.live_slots,
        "before_operation_live_slots": property_write_plan.before_operation.live_slots,
        "after_operation_live_slots": property_write_plan.after_operation.live_slots,
        "return_live_slots": property_write_plan.function_return.live_slots,
        "cleanup_live_slots": property_write_plan.cleanup.live_slots,
        "runtime_execution": "passed"
    });
    let property_read_evidence = json!({
        "object_file": property_object_path.display().to_string(),
        "object_size_bytes": property_object_bytes.len(),
        "object_crc32": property_object_crc32,
        "object_sections": property_sections,
        "object_symbols": property_symbols,
        "object_relocations": property_relocations,
        "required_runtime_symbols": property_required_symbols,
        "deterministic_reemission": true,
        "metadata_bytes": property_metadata_size,
        "function_id": property_plan.function_id,
        "operation_id": property_plan.operation_id,
        "static_key": property_plan.property_key,
        "receiver_kind": "object",
        "root_slot_count": property_plan.root_slot_count,
        "entry_root_count": property_plan.entry.live_slots.len(),
        "live_root_slots": property_plan.entry.live_slots,
        "result_root_slots": property_plan.after_operation.live_slots,
        "safepoints": {
            "entry": {
                "id": property_plan.entry.id,
                "live_slots": property_plan.entry.live_slots.clone()
            },
            "before_operation": {
                "id": property_plan.before_operation.id,
                "live_slots": property_plan.before_operation.live_slots.clone()
            },
            "after_operation": {
                "id": property_plan.after_operation.id,
                "live_slots": property_plan.after_operation.live_slots.clone()
            },
            "function_return": {
                "id": property_plan.function_return.id,
                "live_slots": property_plan.function_return.live_slots.clone()
            },
            "cleanup": {
                "id": property_plan.cleanup.id,
                "live_slots": property_plan.cleanup.live_slots.clone()
            }
        },
        "runtime_execution": "passed"
    });
    Ok(json!({
        "backend": backend,
        "target": target_lexicon::HOST.to_string(),
        "ogm68_hybrid_manifest_file": hybrid_manifest_path.display().to_string(),
        "ogm68_hybrid_manifest_sha256": hybrid_manifest_sha256,
        "ogm68_hybrid_manifest_function_count": hybrid_function_count,
        "ogm68_hybrid_manifest_validation": "passed",
        "ogm68_hybrid_runtime_validation": "passed",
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
        "ogm66_property_read": property_read_evidence,
        "ogm52_property_write": property_write_evidence,
        "ogm66_transition_object_file": transition_object_path.display().to_string(),
        "ogm66_transition_object_size_bytes": transition_object_bytes.len(),
        "ogm66_transition_object_crc32": transition_object_crc32,
        "ogm66_transition_object_sections": transition_sections,
        "ogm66_transition_object_symbols": transition_symbols,
        "ogm66_transition_object_relocations": transition_relocations,
        "ogm66_transition_required_runtime_symbols": transition_required_symbols,
        "ogm66_transition_deterministic_reemission": true,
        "ogm66_transition_metadata_bytes": native_gc_codegen::reentrant_call_metadata_bytes(&transition_plan)?.len(),
        "ogm66_transition_function_id": transition_plan.function_id,
        "ogm66_transition_operation_id": transition_plan.operation_id,
        "ogm66_transition_callee": transition_plan.callee,
        "ogm66_transition_this_value": transition_plan.this_value,
        "ogm66_transition_arguments": transition_plan.arguments,
        "ogm66_transition_result": transition_plan.result,
        "ogm66_transition_result_slot": transition_plan.result_slot,
        "ogm66_transition_root_slot_count": transition_plan.root_slot_count,
        "ogm66_transition_entry_root_count": transition_plan.entry.live_slots.len(),
        "ogm66_transition_live_root_slots": transition_plan.entry.live_slots,
        "ogm66_transition_result_root_slots": transition_plan.after_call.live_slots,
        "ogm66_transition_safepoints": transition_plan.ordered_safepoints.iter().map(|map| json!({"id":map.id,"live_slots":map.live_slots})).collect::<Vec<_>>(),
        "ogm66_transition_post_call_collection": true,
        "ogm66_transition_runtime_execution": "passed",
        "ogm66_construct_object_file": construct_object_path.display().to_string(),
        "ogm66_construct_object_size_bytes": construct_object_bytes.len(),
        "ogm66_construct_object_crc32": construct_object_crc32,
        "ogm66_construct_object_sections": construct_sections,
        "ogm66_construct_object_symbols": construct_symbols,
        "ogm66_construct_object_relocations": construct_relocations,
        "ogm66_construct_required_runtime_symbols": construct_required_symbols,
        "ogm66_construct_deterministic_reemission": true,
        "ogm66_construct_metadata_bytes": native_gc_codegen::reentrant_call_metadata_bytes(&construct_plan)?.len(),
        "ogm66_construct_function_id": construct_plan.function_id,
        "ogm66_construct_operation_id": construct_plan.operation_id,
        "ogm66_construct_constructor": construct_plan.callee,
        "ogm66_construct_arguments": construct_plan.arguments,
        "ogm66_construct_result": construct_plan.result,
        "ogm66_construct_result_slot": construct_plan.result_slot,
        "ogm66_construct_root_slot_count": construct_plan.root_slot_count,
        "ogm66_construct_entry_root_count": construct_plan.entry.live_slots.len(),
        "ogm66_construct_live_root_slots": construct_plan.entry.live_slots,
        "ogm66_construct_result_root_slots": construct_plan.after_call.live_slots,
        "ogm66_construct_safepoints": construct_plan.ordered_safepoints.iter().map(|map| json!({"id":map.id,"live_slots":map.live_slots})).collect::<Vec<_>>(),
        "ogm66_construct_runtime_execution": "passed",
        "ogm66_native_host_call": host_call_evidence,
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
        "task": "OGM-68",
        "result": "passed",
        "proof_scope": "generated host-native OGM-65/66/67/68 objects linked into the real Engine -> Runtime -> Context embedding host; shared fuel/cancellation/deadline, mixed native/interpreter execution, dynamic portable fallback and frame unwind proved on x86_64-unknown-linux-gnu only",
        "prerequisite_proofs": ["OGM-65", "OGM-66", "OGM-67"],
        "ogm68_hybrid_proof_scope": "per-function manifest selection binds a native AOT function and its verified OGMB fallback, plus a native OGM-66 interpreter-transition module entry; the real Runtime executes both fallback paths and the linked native/interpreter transition; dynamic addition remains portable",
        "ogm66_transition_proof_scope": "one synchronous explicit-receiver Core IR js.call with callback-scoped boxed handles is lowered through the shared Runtime ABI 1.2 adapter and precise native shadow-root maps; one explicit static ABI 1.8 host.call capability profile is lowered through the Runtime HostFunctionRegistry adapter with precise native shadow-root maps; all other js.call forms and non-opted-in host.call remain portable fallback",
        "ogm66_native_host_call_proof_scope": "one explicit static Core IR host.call capability identity admitted by the ABI 1.8 runtime_abi marker is resolved through the active Context HostFunctionRegistry; callback-scoped boxed arguments remain rooted across forced GC; Normal, Throw and Interrupted completions preserve their distinct semantics; unknown capabilities and unmarked host.call operations remain on portable OGMB fallback",
        "ogm66_construct_proof_scope": "standard synchronous Core IR js.construct with constructor == newTarget, explicit boxed constructor/argument handles, a dedicated constructor shadow-root map and result root is lowered through the public Runtime ABI 1.7 ogma_context_construct adapter; constructor prototype lookup, primitive/object return rules, Throw, non-constructable functions and collection during user constructor execution are checked in the linked Rust host; distinct newTarget, captured closures and other unsupported profiles remain portable",
        "ogm66_property_read_proof_scope": "one static named js.get_property from a proven ObjectRef receiver is lowered through callback-scoped ABI 1.5 Runtime property access; the same Core IR is compiled to portable OGMB and both paths return the same own data property under forced GC",
        "ogm52_property_write_proof_scope": "one static named js.set_property to a proven ObjectRef receiver is lowered through callback-scoped ABI 1.6 Runtime mutation; the same Core IR is compiled to portable OGMB, both paths return the assigned managed object, both native input roots remain live across forced GC and dynamic/computed writes remain portable",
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
