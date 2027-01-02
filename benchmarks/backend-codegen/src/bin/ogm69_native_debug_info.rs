//! OGM-69 native DWARF, address resolution and split-symbol proof.
//!
//! The experiment is intentionally restricted to the already-proven Linux x86_64
//! host target. It does not select a production codegen backend.

#[path = "../core_ir_lowering.rs"]
mod core_ir_lowering;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use core_ir_lowering::{
    LoweringDecision, NativeFunction, compile_cranelift_with_source_locations,
    compile_llvm_with_debug, lower_function,
    ogm69_native_debug_info::{
        DebugCapabilities, NativeAbiVersion, NativeDebugBuild, build_manifest,
        emit_cranelift_dwarf, ranges_from_core_ir, validate_hybrid_native_release_profile,
        write_manifest,
    },
};
use ogma_core_ir::{BindingKind, FunctionDocument, parse_and_verify};
use serde_json::{Value as JsonValue, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const TARGET: &str = "x86_64-unknown-linux-gnu";

fn repository_root() -> Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .context("resolve repository root")
}

fn parse_arguments() -> Result<(PathBuf, String)> {
    let mut output_dir = None;
    let mut revision = env::var("GITHUB_SHA").unwrap_or_else(|_| "local-uncommitted".to_owned());
    let mut args = env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--output-dir" => {
                output_dir = Some(PathBuf::from(
                    args.next().context("--output-dir requires a path")?,
                ));
            }
            "--revision" => {
                revision = args.next().context("--revision requires a commit SHA")?;
            }
            other => bail!("unknown argument: {other}"),
        }
    }
    Ok((
        output_dir.unwrap_or_else(|| env::temp_dir().join("ogma-ogm69-native-debug")),
        revision,
    ))
}

fn load_document(root: &Path) -> Result<FunctionDocument> {
    let path = root.join("tests/core-ir/fixtures/positive-ssa-branch-local.json");
    let content = fs::read_to_string(&path)
        .with_context(|| format!("read Core IR fixture {}", path.display()))?;
    parse_and_verify(&content).map_err(|diagnostics| {
        anyhow!("OGM-69 Core IR fixture failed verification: {diagnostics:?}")
    })
}

fn lower(document: &FunctionDocument) -> Result<NativeFunction> {
    match lower_function(document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            bail!("OGM-69 proof fixture requires portable fallback: {reasons:?}")
        }
    }
}

fn run(program: &str, arguments: &[String], cwd: &Path) -> Result<Output> {
    let output = Command::new(program)
        .args(arguments)
        .current_dir(cwd)
        .output()
        .with_context(|| format!("start {program} {}", arguments.join(" ")))?;
    ensure!(
        output.status.success(),
        "{program} {} failed (status {:?})\nstdout:\n{}\nstderr:\n{}",
        arguments.join(" "),
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn output_text(output: Output, label: &str) -> Result<String> {
    String::from_utf8(output.stdout).with_context(|| format!("{label} output is not UTF-8"))
}

fn run_host_and_split_symbols(
    backend: &str,
    object_path: &Path,
    dwarf_sidecar: Option<&Path>,
    function_size: u32,
    output_dir: &Path,
    repository_root: &Path,
) -> Result<(PathBuf, PathBuf, String, u64, u64)> {
    let host_bin = format!("ogma-ogm64-native-host-{backend}");
    let configured_target_dir = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target"));
    let target_dir = if configured_target_dir.is_absolute() {
        configured_target_dir
    } else {
        repository_root.join(configured_target_dir)
    };
    let cargo_manifest = repository_root.join("benchmarks/backend-codegen/Cargo.toml");
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut arguments = vec![
        "rustc".to_owned(),
        "--manifest-path".to_owned(),
        cargo_manifest.display().to_string(),
        "--bin".to_owned(),
        host_bin.clone(),
        "--release".to_owned(),
        "--locked".to_owned(),
        "--".to_owned(),
        // The workspace Release profile strips debug sections by default.
        // Preserve the linked sidecar/LLVM DWARF until this proof extracts
        // the separate post-mortem symbol file and explicitly strips the host.
        "-C".to_owned(),
        "strip=none".to_owned(),
        "-C".to_owned(),
        format!("link-arg={}", object_path.display()),
    ];
    if let Some(sidecar) = dwarf_sidecar {
        arguments.push("-C".to_owned());
        arguments.push(format!("link-arg={}", sidecar.display()));
    }

    let build = Command::new(&cargo)
        .args(&arguments)
        .current_dir(repository_root)
        .env("CARGO_TARGET_DIR", &target_dir)
        .output()
        .with_context(|| format!("link {backend} code and DWARF sidecar into the Rust host"))?;
    ensure!(
        build.status.success(),
        "Cargo host link failed for {backend}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let linked_from_target = target_dir.join("release").join(&host_bin);
    ensure!(
        linked_from_target.is_file(),
        "Cargo did not produce {}",
        linked_from_target.display()
    );
    let linked_path = output_dir.join(format!("ogma-native-{backend}-linked"));
    fs::copy(&linked_from_target, &linked_path)?;
    let execution = run(
        &linked_path.to_string_lossy(),
        &[backend.to_owned()],
        repository_root,
    )?;
    let stdout = output_text(execution, "native host")?;
    ensure!(
        stdout.contains("OGM64_RUST_HOST_OK"),
        "native host did not execute the exported function: {stdout}"
    );

    // Keep the complete post-mortem DWARF externally, strip all symbols/debug
    // sections from the shipped-like executable, then attach a GNU debug link.
    let symbols_path = output_dir.join(format!("ogma-native-{backend}.debug"));
    let stripped_path = output_dir.join(format!("ogma-native-{backend}-stripped"));
    run(
        "objcopy",
        &[
            "--only-keep-debug".to_owned(),
            linked_path.display().to_string(),
            symbols_path.display().to_string(),
        ],
        repository_root,
    )?;
    fs::copy(&linked_path, &stripped_path)?;
    run(
        "strip",
        &[
            "--strip-all".to_owned(),
            stripped_path.display().to_string(),
        ],
        repository_root,
    )?;
    run(
        "objcopy",
        &[
            format!("--add-gnu-debuglink={}", symbols_path.display()),
            stripped_path.display().to_string(),
        ],
        repository_root,
    )?;

    let nm = output_text(
        run(
            "nm",
            &[
                "-n".to_owned(),
                "--defined-only".to_owned(),
                symbols_path.display().to_string(),
            ],
            repository_root,
        )?,
        "nm",
    )?;
    let address = nm
        .lines()
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            (fields.len() >= 3 && fields[2] == "ogma_ogm63_fn0")
                .then(|| u64::from_str_radix(fields[0], 16).ok())
                .flatten()
        })
        .next()
        .context("native exported function symbol is absent from the post-mortem symbol file")?;

    ensure!(
        function_size > 1,
        "native function is too small for an in-function source lookup"
    );
    // The ELF symbol address may point at an unannotated machine prologue.
    // Resolve an address in the middle of this verified function body instead.
    // This fixture's Core IR spans all refer to branch-local.js line 1.
    let source_address = address
        .checked_add(u64::from(function_size / 2))
        .context("native source lookup address overflow")?;
    let resolved = output_text(
        run(
            "addr2line",
            &[
                "-f".to_owned(),
                "-C".to_owned(),
                "-e".to_owned(),
                stripped_path.display().to_string(),
                format!("0x{source_address:x}"),
            ],
            repository_root,
        )?,
        "addr2line",
    )?;
    ensure!(
        resolved.contains("ogma_ogm63_fn0") && resolved.contains("branch-local.js:"),
        "native crash/stack address did not resolve through the stripped executable's debuglink: {resolved}"
    );

    let stripped_execution = run(
        &stripped_path.to_string_lossy(),
        &[backend.to_owned()],
        repository_root,
    )?;
    let stripped_stdout = output_text(stripped_execution, "stripped native host")?;
    ensure!(
        stripped_stdout.contains("OGM64_RUST_HOST_OK"),
        "stripping debug symbols broke native execution: {stripped_stdout}"
    );

    Ok((
        stripped_path,
        symbols_path,
        resolved.trim().to_owned(),
        address,
        source_address,
    ))
}

fn object_function_size(path: &Path, symbol_name: &str) -> Result<u32> {
    use object::{Object as _, ObjectSymbol as _};

    let bytes = fs::read(path).with_context(|| format!("read native object {}", path.display()))?;
    let object = object::File::parse(bytes.as_slice())
        .with_context(|| format!("parse native object {}", path.display()))?;
    let symbol = object
        .symbol_by_name(symbol_name)
        .with_context(|| format!("native object does not define {symbol_name}"))?;
    ensure!(
        symbol.is_definition(),
        "native symbol {symbol_name} is not a definition"
    );
    u32::try_from(symbol.size())
        .context("native function is larger than the OGM-69 debug-range format")
}

fn candidate(
    backend: &str,
    output_dir: &Path,
    revision: &str,
    document: &FunctionDocument,
    function: &NativeFunction,
    repository_root: &Path,
    abi: NativeAbiVersion,
) -> Result<JsonValue> {
    let backend_dir = output_dir.join(backend);
    fs::create_dir_all(&backend_dir)?;
    let code_path = backend_dir.join("ogma-native.o");
    let debug_path = if backend == "cranelift" {
        backend_dir.join("ogma-native.debug.o")
    } else {
        code_path.clone()
    };
    let repeated_code = backend_dir.join("ogma-native-repeat.o");

    let (compile_ns, code_size, source_ranges, generated_ranges) = match backend {
        "cranelift" => {
            let (elapsed, size, ranges) =
                compile_cranelift_with_source_locations(function, &code_path)?;
            let (_repeat_elapsed, repeat_size, repeat_ranges) =
                compile_cranelift_with_source_locations(function, &repeated_code)?;
            ensure!(
                size == repeat_size,
                "Cranelift code-size changed during deterministic re-emission"
            );
            ensure!(
                ranges == repeat_ranges,
                "Cranelift source mapping changed during deterministic re-emission"
            );
            ensure!(
                fs::read(&code_path)? == fs::read(&repeated_code)?,
                "Cranelift object file is not deterministic"
            );
            ensure!(
                object_function_size(&code_path, &function.symbol)? == size,
                "Cranelift debug ranges disagree with the emitted function symbol size"
            );
            let repeat_debug = backend_dir.join("ogma-native-repeat.debug.o");
            let (emitted_ranges, emitted_generated_ranges) = emit_cranelift_dwarf(
                &debug_path,
                function,
                document,
                &ranges,
                size,
                repository_root,
            )?;
            let (repeated_emitted_ranges, repeated_generated_ranges) = emit_cranelift_dwarf(
                &repeat_debug,
                function,
                document,
                &repeat_ranges,
                repeat_size,
                repository_root,
            )?;
            ensure!(
                !emitted_ranges.is_empty(),
                "Cranelift DWARF emitter produced no source ranges"
            );
            ensure!(
                emitted_ranges == repeated_emitted_ranges
                    && emitted_generated_ranges == repeated_generated_ranges
                    && fs::read(&debug_path)? == fs::read(&repeat_debug)?,
                "Cranelift DWARF object or source map is not deterministic"
            );
            fs::remove_file(&repeated_code).ok();
            fs::remove_file(&repeat_debug).ok();
            (elapsed, size, emitted_ranges, emitted_generated_ranges)
        }
        "llvm" => {
            let elapsed = compile_llvm_with_debug(function, document, repository_root, &code_path)?;
            let _repeat_elapsed =
                compile_llvm_with_debug(function, document, repository_root, &repeated_code)?;
            ensure!(
                fs::read(&code_path)? == fs::read(&repeated_code)?,
                "LLVM object file with DWARF is not deterministic"
            );
            let size = object_function_size(&code_path, &function.symbol)?;
            fs::remove_file(&repeated_code).ok();
            let (user_ranges, generated_ranges) =
                ranges_from_core_ir(function, document, repository_root)?;
            (elapsed, size, user_ranges, generated_ranges)
        }
        other => bail!("unknown OGM-69 backend {other}"),
    };

    let cfi_dump = output_text(
        run(
            "readelf",
            &[
                "--debug-dump=frames".to_owned(),
                code_path.display().to_string(),
            ],
            repository_root,
        )?,
        "readelf frame information",
    )?;
    let has_cie = cfi_dump.contains(" CIE");
    let has_fde = cfi_dump.contains(" FDE");
    let has_cfa_rule = cfi_dump.contains("DW_CFA_def_cfa");
    let has_return_address_rule = cfi_dump.contains("DW_CFA_offset");
    let cfi_frame_records = has_cie && has_fde && has_cfa_rule && has_return_address_rule;
    if backend == "llvm" {
        ensure!(
            cfi_frame_records,
            "LLVM DWARF object must contain CIE/FDE, CFA and return-address rules; frames:\n{cfi_dump}"
        );
    }
    let local_variable_names = if backend == "llvm" {
        let expected = function
            .stack_bindings
            .iter()
            .filter(|binding| binding.kind == BindingKind::Let)
            .filter_map(|native| {
                document
                    .function
                    .environment
                    .bindings
                    .iter()
                    .find(|binding| binding.id == native.id)
                    .map(|binding| binding.name.clone())
            })
            .collect::<Vec<_>>();
        ensure!(
            !expected.is_empty(),
            "OGM-69 LLVM debug fixture must contain a native Let stack binding"
        );
        let info_dump = output_text(
            run(
                "readelf",
                &[
                    "--debug-dump=info".to_owned(),
                    code_path.display().to_string(),
                ],
                repository_root,
            )?,
            "readelf DWARF info",
        )?;
        ensure!(
            info_dump.contains("DW_TAG_variable") && info_dump.contains("DW_AT_location"),
            "LLVM DWARF object is missing a located local variable: {info_dump}"
        );
        for name in &expected {
            ensure!(
                info_dump.contains(name),
                "LLVM DWARF object is missing local variable {name}: {info_dump}"
            );
        }
        expected
    } else {
        Vec::new()
    };
    let local_variable_locations = !local_variable_names.is_empty();
    let (stripped, symbols, resolved_source, symbol_address, source_address) =
        run_host_and_split_symbols(
            backend,
            &code_path,
            (backend == "cranelift").then_some(debug_path.as_path()),
            code_size,
            &backend_dir,
            repository_root,
        )?;
    let capabilities = if backend == "llvm" {
        DebugCapabilities {
            line_tables: true,
            function_symbols: true,
            lexical_scopes: false,
            parameter_locations: true,
            local_variable_locations,
            inline_frames: false,
            tail_call_frames: false,
            unwind_and_exception_metadata: false,
            separate_postmortem_symbols: true,
        }
    } else {
        DebugCapabilities {
            line_tables: true,
            function_symbols: true,
            lexical_scopes: false,
            parameter_locations: false,
            local_variable_locations: false,
            inline_frames: false,
            tail_call_frames: false,
            unwind_and_exception_metadata: false,
            separate_postmortem_symbols: true,
        }
    };
    let compiler = if backend == "llvm" {
        format!(
            "LLVM {}; Inkwell 0.11.0",
            String::from_utf8_lossy(
                &run("llvm-config-18", &["--version".to_owned()], repository_root)?.stdout
            )
            .trim()
        )
    } else {
        "Cranelift codegen/object 0.137.2".to_owned()
    };
    let manifest = build_manifest(NativeDebugBuild {
        backend,
        revision,
        compiler: &compiler,
        abi,
        code_path: &code_path,
        debug_path: &debug_path,
        executable_path: &stripped,
        symbols_path: &symbols,
        function,
        document,
        source_ranges,
        generated_ranges,
        repository_root,
        capabilities: capabilities.clone(),
    })?;
    manifest.validate(&code_path, &debug_path, &stripped, &symbols)?;
    let manifest_path = backend_dir.join("ogma-native-debug.ogma-manifest");
    write_manifest(&manifest_path, &manifest)?;

    Ok(json!({
        "backend": backend,
        "compiler": compiler,
        "target": TARGET,
        "function_symbol": function.symbol,
        "code_size_bytes": code_size,
        "code_object": code_path.display().to_string(),
        "debug_object": debug_path.display().to_string(),
        "manifest": manifest_path.display().to_string(),
        "stripped_executable": stripped.display().to_string(),
        "postmortem_symbols": symbols.display().to_string(),
        "symbol_address": format!("0x{symbol_address:x}"),
        "source_address": format!("0x{source_address:x}"),
        "resolved_source": resolved_source,
        "deterministic_reemission": true,
        "parameter_locations": capabilities.parameter_locations,
        "local_variable_locations": capabilities.local_variable_locations,
        "local_variable_names": local_variable_names,
        "inline_frames": capabilities.inline_frames,
        "cfi_frame_records": cfi_frame_records,
        "cfi_components": {
            "cie": has_cie,
            "fde": has_fde,
            "canonical_frame_address_rule": has_cfa_rule,
            "return_address_rule": has_return_address_rule
        },
        "exception_unwind_metadata": capabilities.unwind_and_exception_metadata,
        "source_ranges": manifest.source_ranges.len(),
        "generated_ranges": manifest.generated_ranges.len(),
        "resolved_runtime_call": true,
        "compile_time_ns": compile_ns,
    }))
}

fn main() -> Result<()> {
    let (output_dir, revision) = parse_arguments()?;
    fs::create_dir_all(&output_dir)?;
    let root = repository_root()?;
    ensure!(
        target_lexicon::HOST.to_string() == TARGET,
        "OGM-69 proof supports only {TARGET}, got {}",
        target_lexicon::HOST
    );
    // Fail closed unless the repository's actual Hybrid Native Release profile
    // disables interactive debugger tooling and routes AOT symbols externally.
    let release_profile = validate_hybrid_native_release_profile(&root)?;
    let document = load_document(&root)?;
    let function = lower(&document)?;
    ensure!(
        function.parameters.len() == 2
            && function
                .parameters
                .iter()
                .all(|parameter| parameter.value_type == core_ir_lowering::NativeType::F64)
            && function.return_type == core_ir_lowering::NativeType::F64,
        "OGM-69 proof fixture must expose C ABI f64(f64, f64)"
    );
    ensure!(
        function.symbol == "ogma_ogm63_fn0",
        "unexpected exported native symbol"
    );

    let version = ogma_embedding::ogma_abi_version();
    let abi = NativeAbiVersion {
        major: version.major,
        minor: version.minor,
        patch: version.patch,
    };
    let candidates = ["cranelift", "llvm"]
        .into_iter()
        .map(|backend| {
            candidate(
                backend,
                &output_dir,
                &revision,
                &document,
                &function,
                &root,
                abi,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    let report = json!({
        "task": "OGM-69",
        "result": "passed",
        "target": TARGET,
        "proof_scope": "host-native x86_64 Linux DWARF and post-mortem symbol proof; no production backend selected",
        "production_backend_selected": false,
        "release_profile": release_profile,
        "source_revision": revision,
        "core_ir_contract": "ogma.core-ir/1.0.0",
        "native_abi": { "major": abi.major, "minor": abi.minor, "patch": abi.patch },
        "native_candidates": candidates,
    });
    let report_path = output_dir.join("ogm69-native-debug-report.json");
    fs::write(&report_path, serde_json::to_vec_pretty(&report)?)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogma_core_ir::Source;

    #[test]
    fn debug_fixture_lowers_a_source_mapped_native_let_binding() {
        let root = repository_root().expect("repository root");
        let document = load_document(&root).expect("verified Core IR debug fixture");
        let function = lower(&document).expect("native-lowerable debug fixture");
        assert!(
            function.stack_bindings.iter().any(|binding| {
                binding.id == "bind_temporary" && binding.kind == BindingKind::Let
            }),
            "debug fixture must expose the temporary Let as a native stack slot"
        );
        assert!(
            function.source_map.iter().any(|entry| {
                matches!(
                    &entry.source,
                    Source::User { bindings, .. }
                        if bindings.iter().any(|binding| binding == "bind_temporary")
                )
            }),
            "native local binding must retain a user source location"
        );
    }
}
