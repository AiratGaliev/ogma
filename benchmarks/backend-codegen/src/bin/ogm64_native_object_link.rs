//! Direct object-file -> Rust host linker proof for OGM-64.
//!
//! Both OGM-63 native candidates consume the same verified Core IR function.
//! Each emits a target object and a versioned sidecar manifest. The manifest
//! and object are checked before Cargo invokes rustc and the configured linker.
//! A Cargo-managed Rust executable links the object directly, creates the real Ogma Runtime,
//! and calls the exported native function using its declared C ABI.

#[path = "../core_ir_lowering.rs"]
mod core_ir_lowering;
#[path = "../ogm64_native_object.rs"]
mod ogm64_native_object;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use core_ir_lowering::{LoweringDecision, lower_function};
use ogm64_native_object::{
    LinkRecord, NativeObjectManifest, RuntimeAbiVersion, format_link_failure, rustc_cargo_path,
    rustc_link_arg_path, unsupported_required_symbols,
};
use ogma_core_ir::{FunctionDocument, parse_and_verify};
use serde_json::{Value as JsonValue, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn repository_root() -> Result<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .context("resolve repository root")?;
    Ok(rustc_cargo_path(&root, &target_lexicon::HOST.to_string()))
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
    let output_dir = output_dir.unwrap_or_else(|| env::temp_dir().join("ogma-ogm64-object-link"));
    Ok((output_dir, revision))
}

fn load_function(root: &Path) -> Result<core_ir_lowering::NativeFunction> {
    let fixture_path = root.join("tests/core-ir/fixtures/positive-ssa-branch.json");
    let content = fs::read_to_string(&fixture_path)
        .with_context(|| format!("read {}", fixture_path.display()))?;
    let document: FunctionDocument = parse_and_verify(&content).map_err(|diagnostics| {
        anyhow!("OGM-64 Core IR input failed verification: {diagnostics:?}")
    })?;
    match lower_function(&document)? {
        LoweringDecision::Native { function } => Ok(*function),
        LoweringDecision::PortableFallback { reasons } => {
            bail!("OGM-64 proof fixture unexpectedly requires portable fallback: {reasons:?}")
        }
    }
}

fn runtime_abi() -> RuntimeAbiVersion {
    let abi = ogma_embedding::ogma_abi_version();
    RuntimeAbiVersion {
        major: abi.major,
        minimum_minor: abi.minor,
        patch: abi.patch,
    }
}

fn command_version(program: &str, argument: &str) -> Option<String> {
    let output = Command::new(program).arg(argument).output().ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    combined
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && !line.to_ascii_lowercase().contains("not recognized")
                && !line.to_ascii_lowercase().contains("command not found")
        })
        .map(str::to_owned)
}

fn first_program_version(candidates: &[(&str, &str)]) -> String {
    candidates
        .iter()
        .find_map(|(program, argument)| command_version(program, argument))
        .unwrap_or_else(|| "version unavailable (no supported tool command found)".to_owned())
}

fn program_version(program: &str, argument: &str) -> String {
    command_version(program, argument).unwrap_or_else(|| format!("{program} version unavailable"))
}

fn llvm_config_version() -> String {
    if let Ok(program) = env::var("LLVM_CONFIG") {
        return program_version(&program, "--version");
    }
    let candidates: &[(&str, &str)] = if cfg!(windows) {
        &[
            ("llvm-config.exe", "--version"),
            ("llvm-config-18.exe", "--version"),
        ]
    } else if cfg!(target_os = "macos") {
        &[
            ("llvm-config", "--version"),
            ("llvm-config-18", "--version"),
        ]
    } else {
        &[
            ("llvm-config-18", "--version"),
            ("llvm-config", "--version"),
        ]
    };
    first_program_version(candidates)
}

fn c_compiler_version() -> String {
    if cfg!(windows) {
        first_program_version(&[
            ("cl.exe", "/Bv"),
            ("clang-cl.exe", "--version"),
            ("clang.exe", "--version"),
        ])
    } else {
        first_program_version(&[("cc", "--version"), ("clang", "--version")])
    }
}

fn system_linker_version() -> String {
    if cfg!(windows) {
        first_program_version(&[("link.exe", "/?"), ("lld-link.exe", "--version")])
    } else if cfg!(target_os = "macos") {
        first_program_version(&[("ld", "-v"), ("ld64.lld", "--version")])
    } else {
        first_program_version(&[("ld", "--version"), ("ld.lld", "--version")])
    }
}

fn rustc_version() -> String {
    program_version("rustc", "--version")
}

fn compile_and_run_rust_host(
    backend: &str,
    target_triple: &str,
    object_path: &Path,
    object_crc32: &str,
    output_dir: &Path,
    repository_root: &Path,
    rustc_version: &str,
) -> Result<(LinkRecord, String, PathBuf)> {
    let backend_dir = output_dir.join(backend);
    let host_source = repository_root.join("benchmarks/backend-codegen/src/ogma_native_host.rs");
    let copied_source = backend_dir.join("ogma_native_host.rs");
    fs::copy(&host_source, &copied_source)
        .with_context(|| format!("copy Cargo host source {}", host_source.display()))?;

    let (binary_name, wrapper_name) = match backend {
        "cranelift" => (
            "ogma-ogm64-native-host-cranelift",
            "ogma_native_host_cranelift.rs",
        ),
        "llvm" => ("ogma-ogm64-native-host-llvm", "ogma_native_host_llvm.rs"),
        other => bail!("unknown native backend candidate {other}"),
    };
    let manifest_path = repository_root.join("benchmarks/backend-codegen/Cargo.toml");
    let wrapper_path = repository_root
        .join("benchmarks/backend-codegen/src/bin")
        .join(wrapper_name);
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let arguments = vec![
        "rustc".to_owned(),
        "--manifest-path".to_owned(),
        manifest_path.display().to_string(),
        "--bin".to_owned(),
        binary_name.to_owned(),
        "--release".to_owned(),
        "--locked".to_owned(),
        "--".to_owned(),
        "-C".to_owned(),
        format!(
            "link-arg={}",
            rustc_link_arg_path(object_path, target_triple)
        ),
    ];
    let output = Command::new(&cargo)
        .args(&arguments)
        .current_dir(repository_root)
        .output()
        .with_context(|| format!("invoke cargo rustc to link {backend} native object"))?;
    if !output.status.success() {
        let diagnostic = format_link_failure(
            backend,
            target_triple,
            object_crc32,
            rustc_version,
            &format!("{} {}", cargo, arguments.join(" ")),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        );
        bail!("{diagnostic}");
    }

    let configured_target_dir = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repository_root.join("target"));
    let target_dir = if configured_target_dir.is_absolute() {
        configured_target_dir
    } else {
        repository_root.join(configured_target_dir)
    };
    let executable_path = target_dir.join("release").join(if cfg!(windows) {
        format!("{binary_name}.exe")
    } else {
        binary_name.to_owned()
    });
    ensure!(
        executable_path.is_file(),
        "cargo rustc succeeded but host executable is missing: {} (wrapper {})",
        executable_path.display(),
        wrapper_path.display()
    );
    let artifact_executable_path = backend_dir.join(
        executable_path
            .file_name()
            .context("Cargo host executable has no filename")?,
    );
    fs::copy(&executable_path, &artifact_executable_path).with_context(|| {
        format!(
            "copy linked Rust host executable {} to evidence directory {}",
            executable_path.display(),
            artifact_executable_path.display()
        )
    })?;

    let execution = Command::new(&artifact_executable_path)
        .arg(backend)
        .output()
        .with_context(|| {
            format!(
                "execute Cargo-linked Rust host {}",
                artifact_executable_path.display()
            )
        })?;
    let stdout = String::from_utf8_lossy(&execution.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&execution.stderr).trim().to_owned();
    ensure!(
        execution.status.success(),
        "linked Rust host execution failed for {backend} ({target_triple})\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    ensure!(
        stdout.contains("OGM64_RUST_HOST_OK"),
        "linked Rust host did not report its runtime/native-call acceptance marker: {stdout}"
    );

    let driver_version = format!(
        "{}; {}",
        program_version(&cargo, "--version"),
        rustc_version
    );
    let linker_env = format!(
        "CARGO_TARGET_{}_LINKER",
        target_triple.replace('-', "_").to_ascii_uppercase()
    );
    let target_linker_configuration = format!(
        "{}={}; RUSTFLAGS={}; CARGO_ENCODED_RUSTFLAGS={}",
        linker_env,
        env::var(&linker_env).unwrap_or_else(|_| "<rustc target default>".to_owned()),
        env::var("RUSTFLAGS").unwrap_or_else(|_| "<unset>".to_owned()),
        env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_else(|_| "<unset>".to_owned())
    );
    let working_directory = repository_root.display().to_string();
    let cc_toolchain_version = c_compiler_version();
    let system_linker_version = system_linker_version();
    let link_record = LinkRecord {
        driver: "cargo rustc -> rustc with its configured target linker".to_owned(),
        driver_version,
        working_directory,
        target_linker_configuration,
        cc_toolchain_version,
        system_linker_version,
        arguments: arguments.clone(),
        output_executable: executable_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(binary_name)
            .to_owned(),
        execution_status:
            "passed; instantiated Engine/Runtime/Context and called exported C ABI function twice"
                .to_owned(),
    };
    Ok((link_record, stdout, artifact_executable_path))
}

#[allow(clippy::too_many_arguments)]
fn emit_candidate(
    backend: &str,
    output_dir: &Path,
    function: &core_ir_lowering::NativeFunction,
    source_revision: &str,
    target_triple: &str,
    runtime_abi: RuntimeAbiVersion,
    repository_root: &Path,
    rustc_version: &str,
) -> Result<JsonValue> {
    let backend_dir = output_dir.join(backend);
    fs::create_dir_all(&backend_dir)
        .with_context(|| format!("create output directory {}", backend_dir.display()))?;
    let object_extension = if cfg!(windows) { "obj" } else { "o" };
    let object_path = backend_dir.join(format!("ogma-native.{object_extension}"));
    let repeated_path = backend_dir.join(format!("ogma-native-repeat.{object_extension}"));

    match backend {
        "cranelift" => {
            core_ir_lowering::compile_cranelift_with_x86_64_baseline(function, &object_path)
                .context("emit Cranelift PIC native object for x86-64 baseline")?;
            core_ir_lowering::compile_cranelift_with_x86_64_baseline(function, &repeated_path)
                .context("repeat Cranelift x86-64 baseline object emission")?;
        }
        "llvm" => {
            core_ir_lowering::compile_llvm_with_x86_64_baseline(function, &object_path)
                .context("emit LLVM PIC native object for x86-64 baseline")?;
            core_ir_lowering::compile_llvm_with_x86_64_baseline(function, &repeated_path)
                .context("repeat LLVM x86-64 baseline object emission")?;
        }
        other => bail!("unknown native backend candidate {other}"),
    }

    let object_bytes = fs::read(&object_path)
        .with_context(|| format!("read native object {}", object_path.display()))?;
    let repeated_bytes = fs::read(&repeated_path)
        .with_context(|| format!("read repeated native object {}", repeated_path.display()))?;
    ensure!(
        object_bytes == repeated_bytes,
        "{backend} object emission is not deterministic for identical source, target and toolchain inputs"
    );

    let backend_toolchain = match backend {
        "cranelift" => "cranelift-codegen 0.137.2; cranelift-object 0.137.2".to_owned(),
        "llvm" => format!("LLVM {}; Inkwell 0.11.0", llvm_config_version()),
        _ => unreachable!(),
    };
    let crc32 = format!("{:08x}", crc32fast::hash(&object_bytes));
    let manifest_path = backend_dir.join("ogma-native.ogma-manifest");
    let object_file_name = object_path
        .file_name()
        .and_then(|name| name.to_str())
        .context("native object filename is not UTF-8")?;
    let mut manifest = NativeObjectManifest::from_object(
        backend,
        &backend_toolchain,
        target_triple,
        "x86-64; SSE2 architectural baseline; host AVX extensions disabled",
        runtime_abi,
        &function.id,
        &function.symbol,
        source_revision,
        rustc_version,
        true,
        &crc32,
        object_file_name,
        &object_bytes,
    )?;

    // Re-parse and validate target, object inventory, external symbols, calling
    // convention, Runtime ABI and deterministic-emission evidence before link.
    manifest.validate(&object_bytes, target_triple, runtime_abi)?;
    let unsupported_symbols = unsupported_required_symbols(
        target_triple,
        &manifest.object_file.inventory.required_symbols,
    );
    ensure!(
        unsupported_symbols.is_empty(),
        "the narrow numeric branch proof unexpectedly introduced unsupported external object dependencies: {:?}",
        unsupported_symbols
    );
    // Persist the validated object contract before the linker runs, so a
    // failed link still leaves a complete artifact inventory for diagnosis.
    fs::write(&manifest_path, manifest.to_pretty_json()?)
        .with_context(|| format!("write pre-link manifest {}", manifest_path.display()))?;

    let (link, host_stdout, host_executable_path) = compile_and_run_rust_host(
        backend,
        target_triple,
        &object_path,
        &crc32,
        output_dir,
        repository_root,
        rustc_version,
    )?;
    manifest.link = Some(link);
    fs::write(&manifest_path, manifest.to_pretty_json()?)
        .with_context(|| format!("write {}", manifest_path.display()))?;

    fs::remove_file(&repeated_path).ok();
    Ok(json!({
        "backend": backend,
        "toolchain": backend_toolchain,
        "target": target_triple,
        "object_file": object_path.display().to_string(),
        "manifest_file": manifest_path.display().to_string(),
        "host_executable": host_executable_path.display().to_string(),
        "object_size_bytes": object_bytes.len(),
        "object_crc32": crc32,
        "deterministic_reemission": true,
        "exported_symbol": function.symbol,
        "calling_convention": "C",
        "signature": "extern C fn(f64, f64) -> f64",
        "sections": manifest.object_file.inventory.sections.len(),
        "symbols": manifest.object_file.inventory.symbols.len(),
        "relocations": manifest.object_file.inventory.relocations.len(),
        "required_host_runtime_symbols": manifest.object_file.inventory.required_symbols,
        "link_and_execution": "passed",
        "host_stdout": host_stdout
    }))
}

fn main() -> Result<()> {
    let (output_dir, source_revision) = parse_arguments()?;
    fs::create_dir_all(&output_dir)
        .with_context(|| format!("create OGM-64 output directory {}", output_dir.display()))?;
    let root = repository_root()?;
    let function = load_function(&root)?;
    ensure!(
        function.parameters.len() == 2
            && function
                .parameters
                .iter()
                .all(|parameter| parameter.value_type == core_ir_lowering::NativeType::F64)
            && function.return_type == core_ir_lowering::NativeType::F64,
        "OGM-64 link fixture must lower to the declared C ABI f64(f64, f64) signature"
    );

    let runtime_abi = runtime_abi();
    let target_triple = target_lexicon::HOST.to_string();
    let rustc_version = rustc_version();
    ensure!(
        function.symbol == "ogma_ogm63_fn0",
        "OGM-64 Cargo host targets currently link the OGM-63 fixture symbol ogma_ogm63_fn0, got {}",
        function.symbol
    );
    let candidates = ["cranelift", "llvm"]
        .into_iter()
        .map(|backend| {
            emit_candidate(
                backend,
                &output_dir,
                &function,
                &source_revision,
                &target_triple,
                runtime_abi,
                &root,
                &rustc_version,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    let report = json!({
        "task": "OGM-64",
        "result": "passed",
        "proof_scope": "host-native target only; no product target-support claim",
        "production_backend_selected": false,
        "source_revision": source_revision,
        "core_ir_contract": "ogma.core-ir/1.0.0",
        "runtime_abi": {
            "major": runtime_abi.major,
            "minor": runtime_abi.minimum_minor,
            "patch": runtime_abi.patch
        },
        "target": target_triple,
        "target_cpu_baseline": "x86-64; SSE2 architectural baseline; host AVX extensions disabled",
        "rustc": rustc_version,
        "runtime_host": "ogma-embedding Engine -> Runtime -> Context",
        "native_candidates": candidates
    });
    let report_path = output_dir.join("ogm64-native-object-link-report.json");
    fs::write(&report_path, serde_json::to_vec_pretty(&report)?)
        .with_context(|| format!("write {}", report_path.display()))?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
