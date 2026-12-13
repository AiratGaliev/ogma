//! Direct object-file -> Rust host linker proof for OGM-64.
//!
//! Both OGM-63 native candidates consume the same verified Core IR function.
//! Each emits a target object and a versioned sidecar manifest. The manifest
//! and object are checked before rustc invokes the target linker. A generated
//! Rust executable links the object directly, creates the real Ogma Runtime,
//! and calls the exported native function using its declared C ABI.

#[path = "../core_ir_lowering.rs"]
mod core_ir_lowering;
#[path = "../ogm64_native_object.rs"]
mod ogm64_native_object;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use core_ir_lowering::{LoweringDecision, compile_cranelift, compile_llvm, lower_function};
use ogm64_native_object::{
    LinkRecord, NativeObjectManifest, RuntimeAbiVersion, format_link_failure,
};
use ogma_core_ir::{FunctionDocument, parse_and_verify};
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

fn program_version(program: &str, argument: &str) -> String {
    Command::new(program)
        .arg(argument)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| format!("{program} version unavailable"))
}

fn rustc_version() -> String {
    program_version("rustc", "--version")
}

fn collect_rlib_search_paths(
    directory: &Path,
    depth: usize,
    embedding_candidates: &mut Vec<PathBuf>,
    dependency_directories: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    // Cargo places normal dependency artifacts under deps/ and can place
    // workspace path-crate artifacts under build/<crate>/<hash>/out.
    // Search the profile directory recursively, but avoid huge incremental
    // compiler state and stop before unrelated nested output trees.
    if depth > 6 {
        return Ok(());
    }
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error)
            if depth > 0
                && matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
        {
            return Ok(());
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("read Rust artifact directory {}", directory.display()));
        }
    };

    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_file() {
            if path
                .extension()
                .is_some_and(|extension| extension == "rlib")
            {
                dependency_directories.insert(directory.to_path_buf());
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("libogma_embedding-"))
                {
                    embedding_candidates.push(path);
                }
            }
        } else if file_type.is_dir() {
            let name = entry.file_name();
            if name == "incremental" || name == ".fingerprint" || name == "examples" {
                continue;
            }
            collect_rlib_search_paths(
                &path,
                depth + 1,
                embedding_candidates,
                dependency_directories,
            )?;
        }
    }
    Ok(())
}

fn find_embedding_rlib() -> Result<(Vec<PathBuf>, PathBuf)> {
    let executable = env::current_exe().context("resolve proof runner executable")?;
    let profile_dir = executable
        .parent()
        .context("proof runner executable has no parent directory")?;
    let mut candidates = Vec::new();
    let mut dependency_directories = BTreeSet::new();
    // Cargo's standard profile/deps directory may contain symlinked rlibs.
    // DirEntry::file_type() does not follow those symlinks, so the recursive
    // inventory below cannot reliably discover this search path from files.
    let cargo_deps = profile_dir.join("deps");
    if cargo_deps.is_dir() {
        dependency_directories.insert(cargo_deps);
    }
    collect_rlib_search_paths(profile_dir, 0, &mut candidates, &mut dependency_directories)?;
    candidates.sort();
    let rlib = candidates
        .pop()
        .context("Cargo did not build the ogma-embedding rlib required by the Rust host probe")?;
    ensure!(
        !dependency_directories.is_empty(),
        "Cargo produced no Rust dependency directories below {}",
        profile_dir.display()
    );
    Ok((dependency_directories.into_iter().collect(), rlib))
}
fn rust_host_source(symbol: &str, backend: &str) -> Result<String> {
    let link_name = serde_json::to_string(symbol)?;
    let backend_literal = serde_json::to_string(backend)?;
    Ok(format!(
        r#"use ogma_embedding::{{Engine, EngineConfig}};

unsafe extern "C" {{
    #[link_name = {link_name}]
    fn ogma_native_entry(left: f64, right: f64) -> f64;
}}

fn main() {{
    let abi = ogma_embedding::ogma_abi_version();
    if abi.major != ogma_embedding::ABI_VERSION
        || abi.minor != ogma_embedding::ABI_MINOR
        || abi.patch != ogma_embedding::ABI_PATCH
    {{
        eprintln!("Ogma Runtime ABI descriptor disagrees with the compiled embedding API");
        std::process::exit(10);
    }}

    let engine = Engine::new(EngineConfig::default())
        .unwrap_or_else(|error| panic!("create Ogma Engine: {{error:?}}"));
    let mut runtime = engine
        .create_runtime()
        .unwrap_or_else(|error| panic!("create Ogma Runtime: {{error:?}}"));
    let _context = runtime
        .create_context()
        .unwrap_or_else(|error| panic!("create Ogma Context: {{error:?}}"));

    let equal = unsafe {{ ogma_native_entry(7.0, 7.0) }};
    let different = unsafe {{ ogma_native_entry(3.0, 5.0) }};
    if equal.to_bits() != 7.0_f64.to_bits() {{
        eprintln!("native equality branch returned {{equal:?}}, expected 7.0");
        std::process::exit(11);
    }}
    if different.to_bits() != 5.0_f64.to_bits() {{
        eprintln!("native inequality branch returned {{different:?}}, expected 5.0");
        std::process::exit(12);
    }}
    println!(
        "OGM64_RUST_HOST_OK backend={{}} runtime_abi={{}}.{{}}.{{}} results={{equal}},{{different}}",
        {backend_literal},
        abi.major,
        abi.minor,
        abi.patch
    );
}}
"#
    ))
}

#[allow(clippy::too_many_arguments)]
fn compile_and_run_rust_host(
    backend: &str,
    target_triple: &str,
    object_path: &Path,
    object_crc32: &str,
    symbol: &str,
    output_dir: &Path,
    rustc: &str,
    rustc_version: &str,
    rust_host_dependency_directories: &[PathBuf],
    embedding_rlib: &Path,
) -> Result<(LinkRecord, String)> {
    let backend_dir = output_dir.join(backend);
    let source_path = backend_dir.join("ogma_native_host.rs");
    let executable_path = backend_dir.join(if cfg!(windows) {
        "ogma-native-host.exe"
    } else {
        "ogma-native-host"
    });
    fs::write(&source_path, rust_host_source(symbol, backend)?)
        .with_context(|| format!("write Rust host source {}", source_path.display()))?;

    let mut arguments = vec![
        "--edition=2024".to_owned(),
        "--crate-name".to_owned(),
        format!("ogma_native_host_{backend}"),
        source_path.display().to_string(),
    ];
    for directory in rust_host_dependency_directories {
        arguments.push("-L".to_owned());
        arguments.push(format!("dependency={}", directory.display()));
    }
    arguments.extend([
        "--extern".to_owned(),
        format!("ogma_embedding={}", embedding_rlib.display()),
        "-C".to_owned(),
        format!("link-arg={}", object_path.display()),
        "-o".to_owned(),
        executable_path.display().to_string(),
    ]);
    let output = Command::new(rustc)
        .args(&arguments)
        .output()
        .with_context(|| format!("invoke rustc to link {backend} native object"))?;
    if !output.status.success() {
        let diagnostic = format_link_failure(
            backend,
            target_triple,
            object_crc32,
            rustc_version,
            &format!("rustc {}", arguments.join(" ")),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        );
        bail!("{diagnostic}");
    }

    let execution = Command::new(&executable_path)
        .output()
        .with_context(|| format!("execute linked Rust host {}", executable_path.display()))?;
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

    let link_record = LinkRecord {
        driver: "rustc with its configured target linker".to_owned(),
        driver_version: format!(
            "{rustc_version}; {}",
            program_version("cc", "--version")
                .lines()
                .next()
                .unwrap_or("linker driver version unavailable")
        ),
        arguments: arguments.clone(),
        output_executable: executable_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("ogma-native-host")
            .to_owned(),
        execution_status:
            "passed; instantiated Engine/Runtime/Context and called exported C ABI function twice"
                .to_owned(),
    };
    Ok((link_record, stdout))
}

#[allow(clippy::too_many_arguments)]
fn emit_candidate(
    backend: &str,
    output_dir: &Path,
    function: &core_ir_lowering::NativeFunction,
    source_revision: &str,
    target_triple: &str,
    runtime_abi: RuntimeAbiVersion,
    rustc: &str,
    rustc_version: &str,
    dependency_directories: &[PathBuf],
    embedding_rlib: &Path,
) -> Result<JsonValue> {
    let backend_dir = output_dir.join(backend);
    fs::create_dir_all(&backend_dir)
        .with_context(|| format!("create output directory {}", backend_dir.display()))?;
    let object_path = backend_dir.join("ogma-native.o");
    let repeated_path = backend_dir.join("ogma-native-repeat.o");

    match backend {
        "cranelift" => {
            compile_cranelift(function, &object_path)
                .context("emit Cranelift PIC native object")?;
            compile_cranelift(function, &repeated_path)
                .context("repeat Cranelift native object emission")?;
        }
        "llvm" => {
            compile_llvm(function, &object_path).context("emit LLVM PIC native object")?;
            compile_llvm(function, &repeated_path).context("repeat LLVM native object emission")?;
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
        "llvm" => format!(
            "LLVM {}; Inkwell 0.11.0",
            program_version("llvm-config-18", "--version")
        ),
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
        "host CPU feature autodetection; no portable CPU baseline is claimed",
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
    ensure!(
        manifest.object_file.inventory.required_symbols.is_empty(),
        "the narrow numeric branch proof unexpectedly introduced external object dependencies: {:?}",
        manifest.object_file.inventory.required_symbols
    );
    // Persist the validated object contract before the linker runs, so a
    // failed link still leaves a complete artifact inventory for diagnosis.
    fs::write(&manifest_path, manifest.to_pretty_json()?)
        .with_context(|| format!("write pre-link manifest {}", manifest_path.display()))?;

    let (link, host_stdout) = compile_and_run_rust_host(
        backend,
        target_triple,
        &object_path,
        &crc32,
        &function.symbol,
        output_dir,
        rustc,
        rustc_version,
        dependency_directories,
        embedding_rlib,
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
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let rustc_version = rustc_version();
    let (dependency_directories, embedding_rlib) = find_embedding_rlib()?;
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
                &rustc,
                &rustc_version,
                &dependency_directories,
                &embedding_rlib,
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
