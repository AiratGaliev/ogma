use crate::artifact::{read_artifact, read_unit};
use crate::cli::{
    EXIT_ARTIFACT, EXIT_COMPILE, EXIT_IO, EXIT_SUCCESS, EXIT_USAGE, parse_compile_args,
};
use crate::compiler::compile_file;
use ogma_hybrid_artifacts::{
    FunctionSelectionInput, HybridBuildInput, ModuleGraphInput, PortableArtifactInput, ProfileMode,
    RuntimeAbiRecord, SelectionOverride, build_manifest,
};
use ogma_node_compat::{
    AuthorizedPackage, NodePackageResolver, PackageGraph, ResolverConfig, StdPackageFileSystem,
};
use ogma_packaging::{
    ApplicationArtifactReference, ApplicationManifest, ApplicationManifestInput, PnpmBuildPlan,
    PnpmLockfile, PnpmPlanOptions,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static BUILD_SEQUENCE: AtomicU64 = AtomicU64::new(1);
pub(crate) fn deps_command(args: &[String]) -> u8 {
    if args.is_empty() || args == ["--help"] || args == ["-h"] {
        println!(
            "ogma deps plan [--package-json package.json] [--lockfile pnpm-lock.yaml] \\\n             --target <triple> [--importer .] [--include-dev] [--output plan.json]"
        );
        return if args.is_empty() {
            EXIT_USAGE
        } else {
            EXIT_SUCCESS
        };
    }
    match args[0].as_str() {
        "plan" => deps_plan_command(&args[1..]),
        command => {
            eprintln!("error: unknown deps command {command:?}");
            eprintln!("Run ogma deps --help for usage.");
            EXIT_USAGE
        }
    }
}

fn deps_plan_command(args: &[String]) -> u8 {
    if args == ["--help"] || args == ["-h"] {
        println!(
            "ogma deps plan [--package-json package.json] [--lockfile pnpm-lock.yaml] \\\n             --target <triple> [--importer .] [--include-dev] [--output plan.json]"
        );
        return EXIT_SUCCESS;
    }

    let mut package_json = PathBuf::from("package.json");
    let mut lockfile = PathBuf::from("pnpm-lock.yaml");
    let mut importer = ".".to_owned();
    let mut target = None;
    let mut output = None;
    let mut include_dev_dependencies = false;
    let mut index = 0;

    while index < args.len() {
        let option = args[index].as_str();
        match option {
            "--include-dev" => {
                if include_dev_dependencies {
                    eprintln!("error: --include-dev may be specified only once");
                    return EXIT_USAGE;
                }
                include_dev_dependencies = true;
            }
            "--package-json" | "--lockfile" | "--importer" | "--target" | "--output" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("error: missing value after {option}");
                    return EXIT_USAGE;
                };
                match option {
                    "--package-json" => package_json = PathBuf::from(value),
                    "--lockfile" => lockfile = PathBuf::from(value),
                    "--importer" => importer = value.clone(),
                    "--target" => {
                        if target.replace(value.clone()).is_some() {
                            eprintln!("error: --target may be specified only once");
                            return EXIT_USAGE;
                        }
                    }
                    "--output" => {
                        if output.replace(PathBuf::from(value)).is_some() {
                            eprintln!("error: --output may be specified only once");
                            return EXIT_USAGE;
                        }
                    }
                    _ => unreachable!("all valued options are handled above"),
                }
            }
            option if option.starts_with('-') => {
                eprintln!("error: unknown deps plan option {option:?}");
                return EXIT_USAGE;
            }
            value => {
                eprintln!("error: unexpected positional argument {value:?}");
                return EXIT_USAGE;
            }
        }
        index += 1;
    }

    let Some(target_triple) = target else {
        eprintln!("error: deps plan requires --target; target selection must be explicit");
        return EXIT_USAGE;
    };

    let package_json_contents = match fs::read_to_string(&package_json) {
        Ok(contents) => contents,
        Err(error) => {
            eprintln!(
                "cannot read package manifest {}: {error}",
                package_json.display()
            );
            return EXIT_IO;
        }
    };
    let lockfile_contents = match fs::read_to_string(&lockfile) {
        Ok(contents) => contents,
        Err(error) => {
            eprintln!("cannot read pnpm lockfile {}: {error}", lockfile.display());
            return EXIT_IO;
        }
    };
    let lockfile = match PnpmLockfile::parse(&lockfile_contents) {
        Ok(lockfile) => lockfile,
        Err(error) => {
            eprintln!("{error}");
            return EXIT_ARTIFACT;
        }
    };
    let plan = match lockfile.build_plan(
        &package_json_contents,
        &PnpmPlanOptions {
            importer,
            target_triple,
            include_dev_dependencies,
        },
    ) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("{error}");
            return EXIT_ARTIFACT;
        }
    };
    let serialized = match serde_json::to_vec_pretty(&plan) {
        Ok(serialized) => serialized,
        Err(error) => {
            eprintln!("cannot serialize dependency plan: {error}");
            return EXIT_IO;
        }
    };

    if let Some(output) = output {
        if let Err(error) = fs::write(&output, &serialized) {
            eprintln!("cannot write dependency plan {}: {error}", output.display());
            return EXIT_IO;
        }
        println!(
            "{}",
            json!({
                "command": "deps plan",
                "output": output.display().to_string(),
                "packages": plan.packages.len(),
                "edges": plan.edges.len(),
                "lockfile_sha256": plan.lockfile_sha256,
            })
        );
    } else {
        match String::from_utf8(serialized) {
            Ok(serialized) => println!("{serialized}"),
            Err(error) => {
                eprintln!("dependency plan serialization was not UTF-8: {error}");
                return EXIT_IO;
            }
        }
    }
    EXIT_SUCCESS
}

pub(crate) fn build_command(args: &[String]) -> u8 {
    if args == ["--help"] || args == ["-h"] {
        println!(
            "ogma build <entry.js|entry.mjs|entry.ts|entry.tsx> -o <bundle-dir> \\
             --target <triple> --compiler-revision <full-git-sha> --runtime-revision <full-git-sha> \\
             [--package-json package.json] [--lockfile pnpm-lock.yaml] [--importer .] [--include-dev] [--profile interpreter-only]"
        );
        return EXIT_SUCCESS;
    }

    let parsed = match parse_build_args(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("error: {error}");
            eprintln!("Run ogma build --help for usage.");
            return EXIT_USAGE;
        }
    };

    match build_application(parsed) {
        Ok(summary) => {
            println!(
                "{}",
                json!({
                    "command": "build",
                    "output": summary.output,
                    "profile": "interpreter-only",
                    "target": summary.target_triple,
                    "portable_artifacts": summary.portable_artifact_count,
                    "packages": summary.package_count,
                    "dependencies": summary.dependency_count,
                    "manifest": summary.manifest_path,
                    "hybrid_manifest": summary.hybrid_manifest_path,
                    "entry_artifact": summary.entry_artifact,
                })
            );
            EXIT_SUCCESS
        }
        Err((code, error)) => {
            eprintln!("{error}");
            code
        }
    }
}

struct BuildOptions {
    source: PathBuf,
    output: PathBuf,
    package_json: PathBuf,
    lockfile: PathBuf,
    importer: String,
    target_triple: String,
    compiler_revision: String,
    runtime_revision: String,
    include_dev_dependencies: bool,
}

struct BuildSummary {
    output: PathBuf,
    target_triple: String,
    portable_artifact_count: usize,
    package_count: usize,
    dependency_count: usize,
    manifest_path: PathBuf,
    hybrid_manifest_path: PathBuf,
    entry_artifact: PathBuf,
}

fn parse_build_args(args: &[String]) -> Result<BuildOptions, String> {
    let mut source = None;
    let mut output = None;
    let mut package_json = PathBuf::from("package.json");
    let mut lockfile = PathBuf::from("pnpm-lock.yaml");
    let mut importer = ".".to_owned();
    let mut target = None;
    let mut compiler_revision = None;
    let mut runtime_revision = None;
    let mut include_dev_dependencies = false;
    let mut profile = "interpreter-only".to_owned();
    let mut index = 0;

    while index < args.len() {
        match args[index].as_str() {
            "-o"
            | "--output"
            | "--package-json"
            | "--lockfile"
            | "--importer"
            | "--target"
            | "--compiler-revision"
            | "--runtime-revision"
            | "--profile" => {
                let option = args[index].as_str();
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| format!("missing value after {option}"))?;
                match option {
                    "-o" | "--output" => {
                        if output.replace(PathBuf::from(value)).is_some() {
                            return Err("--output may be specified only once".to_owned());
                        }
                    }
                    "--package-json" => package_json = PathBuf::from(value),
                    "--lockfile" => lockfile = PathBuf::from(value),
                    "--importer" => importer = value.clone(),
                    "--target" => {
                        if target.replace(value.clone()).is_some() {
                            return Err("--target may be specified only once".to_owned());
                        }
                    }
                    "--compiler-revision" => {
                        if compiler_revision.replace(value.clone()).is_some() {
                            return Err("--compiler-revision may be specified only once".to_owned());
                        }
                    }
                    "--runtime-revision" => {
                        if runtime_revision.replace(value.clone()).is_some() {
                            return Err("--runtime-revision may be specified only once".to_owned());
                        }
                    }
                    "--profile" => profile = value.clone(),
                    _ => unreachable!("all value-bearing build options are handled above"),
                }
            }
            "--include-dev" => {
                if include_dev_dependencies {
                    return Err("--include-dev may be specified only once".to_owned());
                }
                include_dev_dependencies = true;
            }
            option if option.starts_with('-') => {
                return Err(format!("unknown build option {option:?}"));
            }
            value => {
                if source.replace(PathBuf::from(value)).is_some() {
                    return Err("ogma build accepts exactly one entry source".to_owned());
                }
            }
        }
        index += 1;
    }

    if profile != "interpreter-only" {
        return Err(
            "only --profile interpreter-only is currently supported; production Native AOT is not enabled"
                .to_owned(),
        );
    }
    let target_triple = target.ok_or_else(|| "--target is required".to_owned())?;
    let compiler_revision =
        compiler_revision.ok_or_else(|| "--compiler-revision is required".to_owned())?;
    let runtime_revision =
        runtime_revision.ok_or_else(|| "--runtime-revision is required".to_owned())?;
    validate_revision_argument("compiler revision", &compiler_revision)?;
    validate_revision_argument("Runtime revision", &runtime_revision)?;

    Ok(BuildOptions {
        source: source.ok_or_else(|| "an entry source is required".to_owned())?,
        output: output.ok_or_else(|| "-o/--output bundle directory is required".to_owned())?,
        package_json,
        lockfile,
        importer,
        target_triple,
        compiler_revision,
        runtime_revision,
        include_dev_dependencies,
    })
}

fn validate_revision_argument(name: &str, revision: &str) -> Result<(), String> {
    if revision.len() != 40 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "{name} must be a full 40-character hexadecimal Git commit SHA"
        ));
    }
    Ok(())
}

fn build_application(options: BuildOptions) -> Result<BuildSummary, (u8, String)> {
    let package_json_contents = fs::read_to_string(&options.package_json).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot read package manifest {}: {error}",
                options.package_json.display()
            ),
        )
    })?;
    let lockfile_contents = fs::read_to_string(&options.lockfile).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot read pnpm lockfile {}: {error}",
                options.lockfile.display()
            ),
        )
    })?;
    let lockfile = PnpmLockfile::parse(&lockfile_contents)
        .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?;
    let dependency_plan = lockfile
        .build_plan(
            &package_json_contents,
            &PnpmPlanOptions {
                importer: options.importer.clone(),
                target_triple: options.target_triple.clone(),
                include_dev_dependencies: options.include_dev_dependencies,
            },
        )
        .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?;

    let output = absolute_build_output(&options.output)?;
    if output.exists() {
        return Err((
            EXIT_IO,
            format!(
                "build output {} already exists; refusing to overwrite it",
                output.display()
            ),
        ));
    }
    let parent = output
        .parent()
        .ok_or_else(|| (EXIT_IO, "bundle output has no parent directory".to_owned()))?;
    fs::create_dir_all(parent).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot create bundle parent {}: {error}", parent.display()),
        )
    })?;
    let parent = fs::canonicalize(parent)
        .map_err(|error| (EXIT_IO, format!("cannot resolve bundle parent: {error}")))?;
    let name = output
        .file_name()
        .ok_or_else(|| (EXIT_IO, "bundle output must name a directory".to_owned()))?;
    let output = parent.join(name);
    if output.exists() {
        return Err((
            EXIT_IO,
            format!("build output {} already exists", output.display()),
        ));
    }

    let sequence = BUILD_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let staging = parent.join(format!(".ogma-build-{}-{sequence}.tmp", std::process::id()));
    let compile_directory = staging.join("compile");
    let package_directory = staging.join("package");
    fs::create_dir(&staging).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot create build staging directory {}: {error}",
                staging.display()
            ),
        )
    })?;

    let result = build_application_staged(
        &options,
        &package_json_contents,
        &dependency_plan,
        &compile_directory,
        &package_directory,
        &output,
    );
    match result {
        Ok(summary) => {
            fs::remove_dir_all(&staging).map_err(|error| {
                (
                    EXIT_IO,
                    format!(
                        "cannot clean build staging directory {}: {error}",
                        staging.display()
                    ),
                )
            })?;
            Ok(summary)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            Err(error)
        }
    }
}

fn absolute_build_output(path: &Path) -> Result<PathBuf, (u8, String)> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let name = path
        .file_name()
        .ok_or_else(|| (EXIT_USAGE, "bundle output must name a directory".to_owned()))?;
    Ok(parent.join(name))
}

fn build_application_staged(
    options: &BuildOptions,
    package_json_contents: &str,
    dependency_plan: &ogma_packaging::PnpmBuildPlan,
    compile_directory: &Path,
    package_directory: &Path,
    final_output: &Path,
) -> Result<BuildSummary, (u8, String)> {
    fs::create_dir_all(compile_directory).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot create compilation staging directory: {error}"),
        )
    })?;
    fs::create_dir_all(package_directory).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot create application package staging directory: {error}"),
        )
    })?;
    let compiled_artifact = compile_directory.join("app.ogmb");
    let node_package_resolver = create_node_package_resolver(
        dependency_plan,
        options.package_json.parent().unwrap_or(Path::new(".")),
    )?;
    let mut compile_args = vec![
        options.source.to_string_lossy().to_string(),
        "-o".to_owned(),
        compiled_artifact.to_string_lossy().to_string(),
    ];
    if options.source.extension().and_then(|value| value.to_str()) == Some("js")
        && dependency_plan.application.package_type == "module"
    {
        compile_args.push("--module".to_owned());
    }
    let mut compile_options =
        parse_compile_args(&compile_args).map_err(|error| (EXIT_USAGE, error))?;
    compile_options.node_package_resolver = node_package_resolver;
    compile_file(compile_options).map_err(|error| (EXIT_COMPILE, error))?;
    let root_bytes = read_artifact(&compiled_artifact).map_err(|error| (EXIT_ARTIFACT, error))?;
    let unit = read_unit(&compiled_artifact, &root_bytes)
        .map_err(|error| (EXIT_ARTIFACT, error))?
        .ok_or_else(|| {
            (
                EXIT_ARTIFACT,
                "compiler did not emit a verified compilation-unit manifest".to_owned(),
            )
        })?;

    let mut portable_artifacts = Vec::new();
    let mut functions = Vec::new();
    let root_module_id = unit.manifest.source.id.clone();
    append_portable_module(
        PortableModuleBuildInput {
            package_directory,
            module_id: &root_module_id,
            source_uri: &unit.manifest.source.path,
            source_sha256: &unit.manifest.source.sha256,
            entries: &unit.manifest.functions,
            bytes: &unit.artifacts,
            is_entry_module: true,
        },
        &mut portable_artifacts,
        &mut functions,
    )?;
    if unit.manifest.dependencies.len() != unit.dependencies.len() {
        return Err((
            EXIT_ARTIFACT,
            "compiler dependency manifest and verified dependency artifacts disagree".to_owned(),
        ));
    }
    for (dependency_data, dependency) in unit.manifest.dependencies.iter().zip(&unit.dependencies) {
        if dependency_data.descriptor.id != dependency.descriptor.id
            || dependency_data.functions.len() != dependency.artifacts.len()
        {
            return Err((
                EXIT_ARTIFACT,
                format!(
                    "verified dependency module {:?} does not match its manifest",
                    dependency.descriptor.id
                ),
            ));
        }
        append_portable_module(
            PortableModuleBuildInput {
                package_directory,
                module_id: &dependency.descriptor.id,
                source_uri: &dependency_data.source.path,
                source_sha256: &dependency_data.source.sha256,
                entries: &dependency_data.functions,
                bytes: &dependency.artifacts,
                is_entry_module: false,
            },
            &mut portable_artifacts,
            &mut functions,
        )?;
    }

    write_runtime_compilation_unit(package_directory, &root_bytes, &unit)?;
    let runtime_sidecars = collect_runtime_sidecar_references(package_directory)?;

    let abi = ogma_embedding::OgmaAbiVersion::current();
    let hybrid_manifest = build_manifest(HybridBuildInput {
        profile_mode: ProfileMode::InterpreterOnly,
        module_profile_modes: BTreeMap::new(),
        backend_candidate: None,
        compiler_revision: options.compiler_revision.clone(),
        required_runtime_revision: options.runtime_revision.clone(),
        target_triple: options.target_triple.clone(),
        runtime_abi: RuntimeAbiRecord {
            major: abi.major,
            minimum_minor: abi.minor,
            patch: abi.patch,
            feature_bits: abi.features,
        },
        feature_flags: BTreeSet::new(),
        runtime_component_profile: None,
        module_graph: ModuleGraphInput::default(),
        native_objects: Vec::new(),
        native_module_entries: Vec::new(),
        portable_artifacts,
        functions,
    })
    .map_err(|error| {
        (
            EXIT_ARTIFACT,
            format!("cannot produce application hybrid manifest: {error:#}"),
        )
    })?;

    let manifest_bytes = hybrid_manifest.to_deterministic_json().map_err(|error| {
        (
            EXIT_ARTIFACT,
            format!("cannot serialize validated application manifest: {error:#}"),
        )
    })?;
    hybrid_manifest
        .validate_artifacts(package_directory)
        .map_err(|error| {
            (
                EXIT_ARTIFACT,
                format!("application bundle artifact validation failed: {error:#}"),
            )
        })?;
    fs::write(
        package_directory.join("manifest.ogma.json"),
        &manifest_bytes,
    )
    .map_err(|error| {
        (
            EXIT_IO,
            format!("cannot write application hybrid manifest: {error}"),
        )
    })?;
    fs::write(
        package_directory.join("package.json"),
        package_json_contents,
    )
    .map_err(|error| {
        (
            EXIT_IO,
            format!("cannot copy application package.json: {error}"),
        )
    })?;
    let plan_bytes = serde_json::to_vec_pretty(dependency_plan).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot serialize pnpm dependency plan: {error}"),
        )
    })?;
    fs::write(package_directory.join("pnpm-build-plan.json"), &plan_bytes).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot write pnpm dependency plan: {error}"),
        )
    })?;

    let runner_path = "app.ogmb";
    let windows_launcher = format!(
        "@echo off\r\nsetlocal\r\nset \"OGMA_DIR=%~dp0\"\r\nogma run \"%OGMA_DIR%{runner_path}\"\r\n"
    );
    fs::write(package_directory.join("run.cmd"), &windows_launcher).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot write Windows application launcher: {error}"),
        )
    })?;
    let unix_launcher = format!(
        "#!/bin/sh\nset -eu\nSCRIPT_DIR=$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\nexec ogma run \"$SCRIPT_DIR/{runner_path}\"\n"
    );
    let unix_path = package_directory.join("run.sh");
    fs::write(&unix_path, &unix_launcher).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot write Unix application launcher: {error}"),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&unix_path, fs::Permissions::from_mode(0o755)).map_err(|error| {
            (
                EXIT_IO,
                format!("cannot make Unix application launcher executable: {error}"),
            )
        })?;
    }

    let entrypoint_reference = ApplicationArtifactReference::from_bytes(runner_path, &root_bytes)
        .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?;
    let portable_references = hybrid_manifest
        .portable_artifacts
        .iter()
        .map(|artifact| {
            let bytes =
                fs::read(package_directory.join(&artifact.relative_path)).map_err(|error| {
                    (
                        EXIT_IO,
                        format!(
                            "cannot read portable artifact {:?}: {error}",
                            artifact.relative_path
                        ),
                    )
                })?;
            ApplicationArtifactReference::from_bytes(&artifact.relative_path, &bytes)
                .map_err(|error| (EXIT_ARTIFACT, error.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let application_manifest = ApplicationManifest::create(ApplicationManifestInput {
        plan: dependency_plan,
        compiler_revision: &options.compiler_revision,
        required_runtime_revision: &options.runtime_revision,
        hybrid_manifest_bytes: &manifest_bytes,
        dependency_plan_bytes: &plan_bytes,
        package_manifest_bytes: package_json_contents.as_bytes(),
        entrypoint: entrypoint_reference,
        runtime_sidecars,
        portable_artifacts: portable_references,
        launchers: vec![
            ApplicationArtifactReference::from_bytes("run.cmd", windows_launcher.as_bytes())
                .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?,
            ApplicationArtifactReference::from_bytes("run.sh", unix_launcher.as_bytes())
                .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?,
        ],
    })
    .map_err(|error| {
        (
            EXIT_ARTIFACT,
            format!("cannot create application bundle manifest: {error}"),
        )
    })?;
    application_manifest
        .validate_bundle(package_directory)
        .map_err(|error| {
            (
                EXIT_ARTIFACT,
                format!("application bundle manifest validation failed: {error}"),
            )
        })?;
    let application_manifest_bytes = application_manifest
        .to_deterministic_json()
        .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?;
    fs::write(
        package_directory.join("application.ogma.json"),
        application_manifest_bytes,
    )
    .map_err(|error| {
        (
            EXIT_IO,
            format!("cannot write application bundle manifest: {error}"),
        )
    })?;

    fs::rename(package_directory, final_output).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot publish application bundle {}: {error}",
                final_output.display()
            ),
        )
    })?;
    Ok(BuildSummary {
        output: final_output.to_path_buf(),
        target_triple: dependency_plan.target_triple.clone(),
        portable_artifact_count: hybrid_manifest.portable_artifacts.len(),
        package_count: dependency_plan.packages.len(),
        dependency_count: dependency_plan.edges.len(),
        manifest_path: final_output.join("application.ogma.json"),
        hybrid_manifest_path: final_output.join("manifest.ogma.json"),
        entry_artifact: final_output.join(runner_path),
    })
}

fn write_runtime_compilation_unit(
    package_directory: &Path,
    root_bytes: &[u8],
    unit: &crate::artifact::LoadedUnit,
) -> Result<(), (u8, String)> {
    if unit.artifacts.len() != unit.manifest.functions.len()
        || unit.artifacts.first().map(Vec::as_slice) != Some(root_bytes)
    {
        return Err((
            EXIT_ARTIFACT,
            "verified compilation-unit function artifacts do not match their manifest".to_owned(),
        ));
    }

    let root_path = package_directory.join("app.ogmb");
    fs::write(&root_path, root_bytes).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot write application entry artifact: {error}"),
        )
    })?;

    let sidecar = package_directory.join("app.ogmb.d");
    fs::create_dir_all(&sidecar).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot create application compilation-unit sidecar: {error}"),
        )
    })?;
    let mut written_paths = BTreeSet::new();

    for (entry, bytes) in unit.manifest.functions.iter().zip(&unit.artifacts) {
        if entry.file.is_none() {
            continue;
        }
        write_sidecar_artifact(
            &sidecar,
            entry.file.as_deref().expect("helper path"),
            bytes,
            &mut written_paths,
        )?;
    }

    if unit.manifest.dependencies.len() != unit.dependencies.len() {
        return Err((
            EXIT_ARTIFACT,
            "compilation-unit dependency manifest and verified dependency artifacts disagree"
                .to_owned(),
        ));
    }
    for (manifest_dependency, loaded_dependency) in
        unit.manifest.dependencies.iter().zip(&unit.dependencies)
    {
        if manifest_dependency.functions.len() != loaded_dependency.artifacts.len() {
            return Err((
                EXIT_ARTIFACT,
                format!(
                    "dependency module {:?} does not match its verified artifacts",
                    manifest_dependency.descriptor.id
                ),
            ));
        }
        for (entry, bytes) in manifest_dependency
            .functions
            .iter()
            .zip(&loaded_dependency.artifacts)
        {
            let relative_path = entry.file.as_deref().ok_or_else(|| {
                (
                    EXIT_ARTIFACT,
                    format!(
                        "dependency function {:?} has no sidecar artifact path",
                        entry.id
                    ),
                )
            })?;
            write_sidecar_artifact(&sidecar, relative_path, bytes, &mut written_paths)?;
        }
    }

    let manifest_bytes = serde_json::to_vec(&unit.manifest).map_err(|error| {
        (
            EXIT_ARTIFACT,
            format!("cannot serialize verified compilation-unit manifest: {error}"),
        )
    })?;
    fs::write(sidecar.join("unit.json"), manifest_bytes).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot write application compilation-unit manifest: {error}"),
        )
    })?;
    Ok(())
}

fn write_sidecar_artifact(
    sidecar: &Path,
    relative_path: &str,
    bytes: &[u8],
    written_paths: &mut BTreeSet<PathBuf>,
) -> Result<(), (u8, String)> {
    let relative = Path::new(relative_path);
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("ogmb")
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err((
            EXIT_ARTIFACT,
            format!("unsafe compilation-unit sidecar path {relative_path:?}"),
        ));
    }
    let normalized = relative.to_path_buf();
    if !written_paths.insert(normalized.clone()) {
        return Err((
            EXIT_ARTIFACT,
            format!("duplicate compilation-unit sidecar path {relative_path:?}"),
        ));
    }
    let destination = sidecar.join(&normalized);
    let parent = destination.parent().expect("sidecar artifact has a parent");
    fs::create_dir_all(parent).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot create sidecar artifact directory: {error}"),
        )
    })?;
    fs::write(&destination, bytes).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot write sidecar artifact {}: {error}",
                destination.display()
            ),
        )
    })
}

struct PortableModuleBuildInput<'a> {
    package_directory: &'a Path,
    module_id: &'a str,
    source_uri: &'a str,
    source_sha256: &'a str,
    entries: &'a [crate::artifact::ArtifactEntry],
    bytes: &'a [Vec<u8>],
    is_entry_module: bool,
}

fn append_portable_module(
    input: PortableModuleBuildInput<'_>,
    portable_artifacts: &mut Vec<PortableArtifactInput>,
    functions: &mut Vec<FunctionSelectionInput>,
) -> Result<(), (u8, String)> {
    let PortableModuleBuildInput {
        package_directory,
        module_id,
        source_uri,
        source_sha256,
        entries,
        bytes,
        is_entry_module,
    } = input;
    if entries.len() != bytes.len() {
        return Err((
            EXIT_ARTIFACT,
            format!("function/artifact count mismatch for module {module_id:?}"),
        ));
    }
    if entries.is_empty() {
        return Err((
            EXIT_ARTIFACT,
            format!("compiled module {module_id:?} has no portable functions"),
        ));
    }

    let entry_function_count = entries.iter().filter(|entry| entry.file.is_none()).count();
    if (is_entry_module && entry_function_count != 1)
        || (!is_entry_module && entry_function_count != 0)
    {
        return Err((
            EXIT_ARTIFACT,
            format!(
                "module {module_id:?} has an invalid root function artifact count {entry_function_count}"
            ),
        ));
    }

    for (entry, bytes) in entries.iter().zip(bytes) {
        let identity = format!("{module_id}::{}", entry.id);
        let artifact_id = format!("ogmb-{}", crate::artifact::sha256(identity.as_bytes()));
        let relative_path = format!("artifacts/{artifact_id}.ogmb");
        let artifact_path = package_directory.join(&relative_path);
        fs::create_dir_all(artifact_path.parent().expect("artifact path has a parent")).map_err(
            |error| {
                (
                    EXIT_IO,
                    format!("cannot create portable artifact directory: {error}"),
                )
            },
        )?;
        fs::write(&artifact_path, bytes).map_err(|error| {
            (
                EXIT_IO,
                format!(
                    "cannot write portable artifact {}: {error}",
                    artifact_path.display()
                ),
            )
        })?;
        portable_artifacts.push(PortableArtifactInput {
            id: artifact_id.clone(),
            module_id: module_id.to_owned(),
            function_id: entry.id.clone(),
            function_name: entry.name.clone(),
            relative_path,
            bytes: bytes.clone(),
        });
        functions.push(FunctionSelectionInput {
            module_id: module_id.to_owned(),
            function_id: entry.id.clone(),
            function_name: entry.name.clone(),
            portable_artifact_id: artifact_id,
            native_candidate: None,
            native_ineligibility_reasons: Vec::new(),
            profitability: None,
            selection_override: SelectionOverride::Auto,
            source_uri: source_uri.to_owned(),
            source_sha256: source_sha256.to_owned(),
        });
    }
    Ok(())
}

fn collect_runtime_sidecar_references(
    package_directory: &Path,
) -> Result<Vec<ApplicationArtifactReference>, (u8, String)> {
    fn visit(
        package_directory: &Path,
        directory: &Path,
        references: &mut Vec<ApplicationArtifactReference>,
    ) -> Result<(), (u8, String)> {
        let mut entries = fs::read_dir(directory)
            .map_err(|error| {
                (
                    EXIT_IO,
                    format!(
                        "cannot read Runtime sidecar directory {}: {error}",
                        directory.display()
                    ),
                )
            })?
            .map(|entry| {
                entry.map(|entry| entry.path()).map_err(|error| {
                    (
                        EXIT_IO,
                        format!("cannot read Runtime sidecar directory entry: {error}"),
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort();

        for path in entries {
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                (
                    EXIT_IO,
                    format!("cannot inspect Runtime sidecar {}: {error}", path.display()),
                )
            })?;
            if metadata.file_type().is_symlink() {
                return Err((
                    EXIT_ARTIFACT,
                    format!("Runtime sidecar {} cannot be a symlink", path.display()),
                ));
            }
            if metadata.is_dir() {
                visit(package_directory, &path, references)?;
                continue;
            }
            if !metadata.is_file() {
                return Err((
                    EXIT_ARTIFACT,
                    format!("Runtime sidecar {} is not a regular file", path.display()),
                ));
            }

            let relative = path.strip_prefix(package_directory).map_err(|error| {
                (
                    EXIT_ARTIFACT,
                    format!("Runtime sidecar path escapes the bundle root: {error}"),
                )
            })?;
            let relative = relative
                .components()
                .map(|component| match component {
                    std::path::Component::Normal(value) => {
                        value.to_str().map(str::to_owned).ok_or_else(|| {
                            (
                                EXIT_ARTIFACT,
                                "Runtime sidecar path is not valid UTF-8".to_owned(),
                            )
                        })
                    }
                    _ => Err((
                        EXIT_ARTIFACT,
                        "Runtime sidecar path contains a non-normal component".to_owned(),
                    )),
                })
                .collect::<Result<Vec<_>, _>>()?
                .join("/");
            let bytes = fs::read(&path).map_err(|error| {
                (
                    EXIT_IO,
                    format!("cannot read Runtime sidecar {}: {error}", path.display()),
                )
            })?;
            references.push(
                ApplicationArtifactReference::from_bytes(relative, &bytes)
                    .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?,
            );
        }
        Ok(())
    }

    let sidecar = package_directory.join("app.ogmb.d");
    let mut references = Vec::new();
    visit(package_directory, &sidecar, &mut references)?;
    references.sort_by(|left, right| left.path.cmp(&right.path));
    if !references
        .iter()
        .any(|reference| reference.path == "app.ogmb.d/unit.json")
    {
        return Err((
            EXIT_ARTIFACT,
            "Runtime compilation-unit sidecar is missing unit.json".to_owned(),
        ));
    }
    Ok(references)
}

fn create_node_package_resolver(
    plan: &PnpmBuildPlan,
    package_root: &Path,
) -> Result<Option<NodePackageResolver>, (u8, String)> {
    if plan.packages.is_empty() {
        return Ok(None);
    }
    let node_modules = package_root.join("node_modules");
    if !node_modules.is_dir() {
        return Ok(None);
    }

    let mut root_package_ids = BTreeSet::new();
    let mut root_names = BTreeMap::new();
    for dependency in &plan.roots {
        root_package_ids.insert(dependency.package_id.clone());
        root_names.insert(dependency.package_id.as_str(), dependency.name.as_str());
    }

    let mut identities = BTreeSet::new();
    let mut authorized = Vec::with_capacity(plan.packages.len());
    for package in &plan.packages {
        if !identities.insert((package.name.as_str(), package.version.as_str())) {
            return Err((
                EXIT_ARTIFACT,
                format!(
                    "pnpm graph contains multiple peer contexts for {}@{}; the current OGM-59 PackageId contract cannot represent them without ambiguity",
                    package.name, package.version
                ),
            ));
        }
        let root = root_package_ids.contains(&package.id);
        if root {
            let expected_name = root_names
                .get(package.id.as_str())
                .copied()
                .unwrap_or_default();
            if expected_name != package.name {
                return Err((
                    EXIT_ARTIFACT,
                    format!(
                        "pnpm dependency alias {expected_name:?} resolves to {}; OGM-59 isolated PackageGraph does not yet support root link aliases",
                        package.name
                    ),
                ));
            }
        }
        let authorization = if root {
            AuthorizedPackage::root(package.name.clone(), package.version.clone())
        } else {
            AuthorizedPackage::transitive(package.name.clone(), package.version.clone())
        }
        .map_err(|error| {
            (
                EXIT_ARTIFACT,
                format!(
                    "pnpm package identity {}@{} cannot be authorized: {error}",
                    package.name, package.version
                ),
            )
        })?;
        authorized.push(authorization);
    }

    let graph = PackageGraph::from_pnpm(
        Box::new(StdPackageFileSystem),
        &node_modules,
        authorized,
    )
    .map_err(|error| {
        (
            EXIT_ARTIFACT,
            format!(
                "cannot validate installed node_modules against the pnpm lockfile package graph: {error}"
            ),
        )
    })?;
    let resolver = NodePackageResolver::new(graph, ResolverConfig::default()).map_err(|error| {
        (
            EXIT_ARTIFACT,
            format!("cannot initialize the OGM-59 Node package resolver: {error}"),
        )
    })?;
    Ok(Some(resolver))
}

#[cfg(test)]
mod node_package_graph_tests {
    use super::*;
    use ogma_node_compat::{ModuleFormat, ResolutionMode};

    #[test]
    fn build_resolves_lockfile_authorized_root_and_transitive_esm_packages() {
        let package_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/node-compat/pnpm-fixture")
            .canonicalize()
            .expect("resolve pnpm fixture root");
        let node_modules = package_root.join("node_modules");
        if !node_modules.is_dir() {
            // The CI Fast workflow materializes this fixture with pnpm 12.18.0.
            // A plain cargo test without that explicit install still validates
            // the rest of the packaging pipeline and may skip this environment test.
            return;
        }

        let package_json = fs::read_to_string(package_root.join("package.json"))
            .expect("read pnpm fixture package.json");
        let lockfile_text = fs::read_to_string(package_root.join("pnpm-lock.yaml"))
            .expect("read pnpm fixture lockfile");
        let lockfile = PnpmLockfile::parse(&lockfile_text).expect("parse pnpm fixture lockfile");
        let plan = lockfile
            .build_plan(
                &package_json,
                &PnpmPlanOptions::release("x86_64-unknown-linux-gnu"),
            )
            .expect("build package plan");
        let resolver = create_node_package_resolver(&plan, &package_root)
            .expect("build authorized OGM-59 package graph")
            .expect("node_modules exists");

        let entry = package_root.join(format!(
            ".ogma-package-resolution-test-{}.mjs",
            std::process::id()
        ));
        fs::write(&entry, "export {};\n").expect("write temporary entry module");

        let root_package = resolver
            .resolve(&entry, "strip-ansi", ResolutionMode::Import)
            .expect("resolve declared root ESM dependency");
        assert_eq!(root_package.format(), ModuleFormat::EcmaScript);
        assert_eq!(
            root_package.package().map(|package| package.name.as_str()),
            Some("strip-ansi")
        );
        let root_source = root_package.filename().expect("root package filename");

        let transitive_package = resolver
            .resolve(root_source, "ansi-regex", ResolutionMode::Import)
            .expect("resolve nested pnpm dependency from its package owner");
        assert_eq!(transitive_package.format(), ModuleFormat::EcmaScript);
        assert_eq!(
            transitive_package
                .package()
                .map(|package| package.name.as_str()),
            Some("ansi-regex")
        );
        assert!(
            transitive_package
                .filename()
                .expect("transitive package filename")
                .starts_with(node_modules.join(".pnpm")),
            "transitive module must resolve through the pnpm virtual store"
        );

        let undeclared_root = resolver
            .resolve(&entry, "ansi-regex", ResolutionMode::Import)
            .expect_err("transitive-only packages cannot be imported directly by the app");
        assert_eq!(undeclared_root.code(), "ERR_MODULE_NOT_FOUND");
        let _ = fs::remove_file(entry);
    }
}
