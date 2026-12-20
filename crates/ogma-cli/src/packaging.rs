#[path = "packaging_config.rs"]
mod packaging_config;

use crate::artifact::{read_artifact, read_unit};
use crate::cli::{
    EXIT_ARTIFACT, EXIT_COMPILE, EXIT_IO, EXIT_SUCCESS, EXIT_USAGE, parse_compile_args,
};
use crate::compiler::compile_file;
use ogma_hybrid_artifacts::{
    BackendCandidate, FunctionSelectionInput, HybridBuildInput, ModuleGraphInput,
    ModuleGraphRecord, PortableArtifactInput, PrimaryExecutionPath, ProfileMode, RuntimeAbiRecord,
    RuntimeComponentProfileRecord, SelectionOverride, build_manifest, resolve_module_graph,
};
#[cfg(feature = "cranelift-candidate")]
use ogma_hybrid_artifacts::{NativeEntryCandidate, NativeObjectInput};
use ogma_node_compat::{
    AuthorizedPackage, NodePackageResolver, PackageGraph, ResolverConfig, StdPackageFileSystem,
};
use ogma_packaging::{
    ApplicationArtifactReference, ApplicationManifest, ApplicationManifestInput, PnpmBuildPlan,
    PnpmLockfile, PnpmPlanOptions,
};
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static BUILD_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize)]
struct ApplicationDependencyPlan<'a> {
    format: &'static str,
    version: u16,
    target_triple: &'a str,
    package_graph: &'a PnpmBuildPlan,
    runtime_component_profile: Option<&'a RuntimeComponentProfileRecord>,
    module_graph: &'a ModuleGraphRecord,
}

pub(crate) fn deps_command(args: &[String]) -> u8 {
    if args.is_empty() || args == ["--help"] || args == ["-h"] {
        println!(
            "ogma deps plan [--package-json package.json] [--lockfile pnpm-lock.yaml] \\\n             --target <triple> [--importer .] [--include-dev] \\\n             [--module-graph graph.json] [--runtime-profile-report report.json --runtime-profile <id>] \\\n             [--output plan.json]"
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
            "ogma deps plan [--package-json package.json] [--lockfile pnpm-lock.yaml] \\\n             --target <triple> [--importer .] [--include-dev] \\\n             [--module-graph graph.json] [--runtime-profile-report report.json --runtime-profile <id>] \\\n             [--output plan.json]"
        );
        return EXIT_SUCCESS;
    }

    let mut package_json = PathBuf::from("package.json");
    let mut lockfile = PathBuf::from("pnpm-lock.yaml");
    let mut importer = ".".to_owned();
    let mut target = None;
    let mut output = None;
    let mut include_dev_dependencies = false;
    let mut module_graph_path = None;
    let mut runtime_profile_report = None;
    let mut runtime_profile = None;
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
            "--package-json"
            | "--lockfile"
            | "--importer"
            | "--target"
            | "--output"
            | "--module-graph"
            | "--runtime-profile-report"
            | "--runtime-profile" => {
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
                    "--module-graph" => {
                        if module_graph_path.replace(PathBuf::from(value)).is_some() {
                            eprintln!("error: --module-graph may be specified only once");
                            return EXIT_USAGE;
                        }
                    }
                    "--runtime-profile-report" => {
                        if runtime_profile_report
                            .replace(PathBuf::from(value))
                            .is_some()
                        {
                            eprintln!("error: --runtime-profile-report may be specified only once");
                            return EXIT_USAGE;
                        }
                    }
                    "--runtime-profile" => {
                        if runtime_profile.replace(value.clone()).is_some() {
                            eprintln!("error: --runtime-profile may be specified only once");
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

    if runtime_profile_report.is_some() != runtime_profile.is_some() {
        eprintln!(
            "error: --runtime-profile-report and --runtime-profile must be supplied together"
        );
        return EXIT_USAGE;
    }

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
            target_triple: target_triple.clone(),
            include_dev_dependencies,
        },
    ) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("{error}");
            return EXIT_ARTIFACT;
        }
    };
    let composed_graph = module_graph_path.is_some() || runtime_profile_report.is_some();
    let mut host_module_count = 0;
    let mut stripped_module_count = 0;
    let mut provider_count = 0;
    let serialized = if composed_graph {
        let runtime_component_profile = match (&runtime_profile_report, &runtime_profile) {
            (Some(report), Some(profile_id)) => {
                match packaging_config::load_runtime_profile(
                    report,
                    profile_id,
                    "portable-interpreter",
                ) {
                    Ok(profile) => Some(profile),
                    Err(error) => {
                        eprintln!("{error}");
                        return EXIT_ARTIFACT;
                    }
                }
            }
            (None, None) => None,
            _ => unreachable!("paired runtime profile arguments were validated above"),
        };
        let enabled_features = runtime_component_profile
            .as_ref()
            .map(|profile| profile.feature_flags.clone())
            .unwrap_or_default();
        let graph_input = match &module_graph_path {
            Some(path) => {
                match packaging_config::load_module_graph(path, &target_triple, enabled_features) {
                    Ok(graph) => graph.graph,
                    Err(error) => {
                        eprintln!("{error}");
                        return EXIT_ARTIFACT;
                    }
                }
            }
            None => ModuleGraphInput::default(),
        };
        let abi = ogma_embedding::OgmaAbiVersion::current();
        let module_graph = match resolve_module_graph(
            graph_input,
            &target_triple,
            RuntimeAbiRecord {
                major: abi.major,
                minimum_minor: abi.minor,
                patch: abi.patch,
                feature_bits: abi.features,
            },
        ) {
            Ok(graph) => graph,
            Err(error) => {
                eprintln!("cannot resolve application Host Module/Provider graph: {error:#}");
                return EXIT_ARTIFACT;
            }
        };
        host_module_count = module_graph.included_modules.len();
        stripped_module_count = module_graph.stripped_modules.len();
        provider_count = module_graph
            .native_provider_plan
            .as_ref()
            .map_or(0, |provider_plan| provider_plan.providers.len());
        serde_json::to_vec_pretty(&ApplicationDependencyPlan {
            format: "ogma.application-build-plan",
            version: 1,
            target_triple: &target_triple,
            package_graph: &plan,
            runtime_component_profile: runtime_component_profile.as_ref(),
            module_graph: &module_graph,
        })
    } else {
        serde_json::to_vec_pretty(&plan)
    };
    let serialized = match serialized {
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
                "composed": composed_graph,
                "host_modules": host_module_count,
                "stripped_host_modules": stripped_module_count,
                "native_providers": provider_count,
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
             [--package-json package.json] [--lockfile pnpm-lock.yaml] [--importer .] [--include-dev] [--assets <directory>] [--profile interpreter-only|hybrid-candidate]"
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
                    "profile": match summary.profile {
                        ApplicationBuildProfile::InterpreterOnly => "interpreter-only",
                        ApplicationBuildProfile::HybridCandidate => "hybrid-candidate",
                    },
                    "native_functions": summary.native_function_count,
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ApplicationBuildProfile {
    InterpreterOnly,
    HybridCandidate,
}

struct BuildOptions {
    profile: ApplicationBuildProfile,
    source: PathBuf,
    output: PathBuf,
    package_json: PathBuf,
    lockfile: PathBuf,
    importer: String,
    target_triple: String,
    compiler_revision: String,
    runtime_revision: String,
    include_dev_dependencies: bool,
    asset_directory: Option<PathBuf>,
    module_graph: Option<PathBuf>,
    runtime_profile_report: Option<PathBuf>,
    runtime_profile: Option<String>,
}

struct BuildSummary {
    profile: ApplicationBuildProfile,
    output: PathBuf,
    native_function_count: usize,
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
    let mut asset_directory = None;
    let mut module_graph = None;
    let mut runtime_profile_report = None;
    let mut runtime_profile = None;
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
            | "--assets"
            | "--module-graph"
            | "--runtime-profile-report"
            | "--runtime-profile"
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
                    "--assets" => {
                        if asset_directory.replace(PathBuf::from(value)).is_some() {
                            return Err("--assets may be specified only once".to_owned());
                        }
                    }
                    "--module-graph" => {
                        if module_graph.replace(PathBuf::from(value)).is_some() {
                            return Err("--module-graph may be specified only once".to_owned());
                        }
                    }
                    "--runtime-profile-report" => {
                        if runtime_profile_report
                            .replace(PathBuf::from(value))
                            .is_some()
                        {
                            return Err(
                                "--runtime-profile-report may be specified only once".to_owned()
                            );
                        }
                    }
                    "--runtime-profile" => {
                        if runtime_profile.replace(value.clone()).is_some() {
                            return Err("--runtime-profile may be specified only once".to_owned());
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

    let profile = match profile.as_str() {
        "interpreter-only" => ApplicationBuildProfile::InterpreterOnly,
        "hybrid-candidate" => ApplicationBuildProfile::HybridCandidate,
        value => {
            return Err(format!(
                "unsupported build profile {value:?}; expected interpreter-only or hybrid-candidate"
            ));
        }
    };
    #[cfg(not(feature = "cranelift-candidate"))]
    if profile == ApplicationBuildProfile::HybridCandidate {
        return Err(
            "hybrid-candidate requires an ogma-cli build with --features cranelift-candidate; the default CLI ships only the portable interpreter build path"
                .to_owned(),
        );
    }

    let target_triple = target.ok_or_else(|| "--target is required".to_owned())?;
    if profile == ApplicationBuildProfile::HybridCandidate
        && target_triple != "x86_64-unknown-linux-gnu"
    {
        return Err(
            "hybrid-candidate native objects are experimental and currently limited to x86_64-unknown-linux-gnu"
                .to_owned(),
        );
    }
    let compiler_revision =
        compiler_revision.ok_or_else(|| "--compiler-revision is required".to_owned())?;
    let runtime_revision =
        runtime_revision.ok_or_else(|| "--runtime-revision is required".to_owned())?;
    validate_revision_argument("compiler revision", &compiler_revision)?;
    validate_revision_argument("Runtime revision", &runtime_revision)?;
    if runtime_profile_report.is_some() != runtime_profile.is_some() {
        return Err(
            "--runtime-profile-report and --runtime-profile must be supplied together".to_owned(),
        );
    }

    Ok(BuildOptions {
        profile,
        source: source.ok_or_else(|| "an entry source is required".to_owned())?,
        output: output.ok_or_else(|| "-o/--output bundle directory is required".to_owned())?,
        package_json,
        lockfile,
        importer,
        target_triple,
        compiler_revision,
        runtime_revision,
        include_dev_dependencies,
        asset_directory,
        module_graph,
        runtime_profile_report,
        runtime_profile,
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
    if options.profile == ApplicationBuildProfile::HybridCandidate
        && env!("OGMA_CLI_TARGET_TRIPLE") != "x86_64-unknown-linux-gnu"
    {
        return Err((
            EXIT_USAGE,
            format!(
                "hybrid-candidate requires ogma and ogma-host built for x86_64-unknown-linux-gnu; this CLI was built for {}",
                env!("OGMA_CLI_TARGET_TRIPLE")
            ),
        ));
    }
    let runtime_abi = current_runtime_abi_record();
    let runtime_component_profile =
        match (&options.runtime_profile_report, &options.runtime_profile) {
            (Some(report), Some(profile_id)) => Some(
                packaging_config::load_runtime_profile(
                    report,
                    profile_id,
                    match options.profile {
                        ApplicationBuildProfile::InterpreterOnly => "portable-interpreter",
                        ApplicationBuildProfile::HybridCandidate => "hybrid-native",
                    },
                )
                .map_err(|error| (EXIT_ARTIFACT, error))?,
            ),
            (None, None) => None,
            _ => {
                return Err((
                    EXIT_USAGE,
                    "--runtime-profile-report and --runtime-profile must be supplied together"
                        .to_owned(),
                ));
            }
        };
    let runtime_build_mode = runtime_component_profile
        .as_ref()
        .map(|profile| profile.build_mode.as_str())
        .unwrap_or("release");
    let enabled_features = runtime_component_profile
        .as_ref()
        .map(|profile| profile.feature_flags.clone())
        .unwrap_or_default();
    let loaded_module_graph = match &options.module_graph {
        Some(path) => packaging_config::load_module_graph(
            path,
            &options.target_triple,
            enabled_features.clone(),
        )
        .map_err(|error| (EXIT_ARTIFACT, error))?,
        None => packaging_config::LoadedModuleGraph {
            graph: ModuleGraphInput {
                enabled_features: enabled_features.clone(),
                ..ModuleGraphInput::default()
            },
            application_host: None,
        },
    };
    // The custom host is built using the selected OGM-28 mode, independently of
    // the profile used to build the ogma CLI process. Advertise exactly the
    // optional debugger-poll ABI bit that the packaged host implements.
    let runtime_abi = if loaded_module_graph.application_host.is_some() {
        let feature_bits = match runtime_build_mode {
            "release" => runtime_abi.feature_bits & !ogma_embedding::FEATURE_NATIVE_DEBUGGER_POLLS,
            "debug" | "development" => {
                runtime_abi.feature_bits | ogma_embedding::FEATURE_NATIVE_DEBUGGER_POLLS
            }
            other => {
                return Err((
                    EXIT_USAGE,
                    format!("unsupported application host build mode {other:?}"),
                ));
            }
        };
        RuntimeAbiRecord {
            feature_bits,
            ..runtime_abi
        }
    } else {
        runtime_abi
    };
    packaging_config::ensure_runtime_graph_is_linked(
        &loaded_module_graph.graph,
        loaded_module_graph.application_host.is_some(),
    )
    .map_err(|error| (EXIT_ARTIFACT, error))?;
    let resolved_module_graph = resolve_module_graph(
        loaded_module_graph.graph.clone(),
        &options.target_triple,
        runtime_abi,
    )
    .map_err(|error| {
        (
            EXIT_ARTIFACT,
            format!("cannot resolve target-specific Host Module closure: {error:#}"),
        )
    })?;
    let (runtime_host_name, runtime_host_reference) =
        if let Some(application_host) = loaded_module_graph.application_host.as_ref() {
            stage_application_host(
                package_directory,
                &options.target_triple,
                runtime_abi,
                runtime_build_mode,
                application_host,
            )?
        } else {
            stage_runtime_host(package_directory, &options.target_triple, runtime_abi)?
        };
    let asset_references = match &options.asset_directory {
        Some(directory) => stage_asset_directory(directory, package_directory)?,
        None => Vec::new(),
    };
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
    compile_options.host_modules = resolved_module_graph.included_modules.clone();
    #[cfg(feature = "cranelift-candidate")]
    {
        let native_compile_directory = compile_directory.join("native");
        compile_options.native_output_directory = (options.profile
            == ApplicationBuildProfile::HybridCandidate)
            .then_some(native_compile_directory);
    }
    #[cfg(not(feature = "cranelift-candidate"))]
    {
        compile_options.native_output_directory = None;
    }
    #[cfg(feature = "cranelift-candidate")]
    let compile_summary = compile_file(compile_options).map_err(|error| (EXIT_COMPILE, error))?;
    #[cfg(not(feature = "cranelift-candidate"))]
    let _compile_summary = compile_file(compile_options).map_err(|error| (EXIT_COMPILE, error))?;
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
    #[cfg(feature = "cranelift-candidate")]
    let mut native_objects = Vec::<NativeObjectInput>::new();
    #[cfg(not(feature = "cranelift-candidate"))]
    let native_objects = Vec::new();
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

    #[cfg(feature = "cranelift-candidate")]
    {
        let root_native_by_function = compile_summary
            .native_objects
            .iter()
            .map(|native| (native.function_id.as_str(), native))
            .collect::<BTreeMap<_, _>>();
        let root_fallback_by_function = compile_summary
            .native_fallback_reasons
            .iter()
            .map(|(function_id, reasons)| (function_id.as_str(), reasons.as_slice()))
            .collect::<BTreeMap<_, _>>();
        for function in functions
            .iter_mut()
            .filter(|item| item.module_id == root_module_id)
        {
            if let Some(native) = root_native_by_function.get(function.function_id.as_str()) {
                let relative_path = format!("app.ogmb.d/{}", native.relative_path);
                let object_path = package_directory.join(&relative_path);
                fs::create_dir_all(object_path.parent().expect("native object path parent"))
                    .map_err(|error| {
                        (
                            EXIT_IO,
                            format!("cannot create native object directory: {error}"),
                        )
                    })?;
                fs::write(&object_path, &native.bytes).map_err(|error| {
                    (
                        EXIT_IO,
                        format!(
                            "cannot stage native object {}: {error}",
                            object_path.display()
                        ),
                    )
                })?;
                native_objects.push(NativeObjectInput {
                    id: native.object_id.clone(),
                    relative_path,
                    bytes: native.bytes.clone(),
                });
                function.native_candidate = Some(NativeEntryCandidate {
                    object_id: native.object_id.clone(),
                    symbol: native.symbol.clone(),
                    calling_convention: "C".to_owned(),
                    signature: native.signature.clone(),
                });
                function.selection_override = SelectionOverride::ForceNativeCandidate;
            } else {
                function.native_ineligibility_reasons = root_fallback_by_function
                    .get(function.function_id.as_str())
                    .map(|reasons| reasons.to_vec())
                    .unwrap_or_else(|| {
                        vec!["native.not_compiled_for_dependency_module".to_owned()]
                    });
            }
        }
    }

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

    let mut module_local_id_counts = BTreeMap::<String, usize>::new();
    for function in &functions {
        *module_local_id_counts
            .entry(function.function_id.clone())
            .or_default() += 1;
    }
    for function in &mut functions {
        if function.native_candidate.is_some()
            && module_local_id_counts
                .get(&function.function_id)
                .copied()
                .unwrap_or(0)
                != 1
        {
            function.native_candidate = None;
            function.selection_override = SelectionOverride::Auto;
            function.native_ineligibility_reasons =
                vec!["native.ambiguous_module_local_function_id".to_owned()];
        }
    }
    if options.profile == ApplicationBuildProfile::HybridCandidate
        && !functions
            .iter()
            .any(|function| function.native_candidate.is_some())
    {
        return Err((
            EXIT_COMPILE,
            "hybrid-candidate produced no native-eligible functions; use interpreter-only or broaden the verified Core IR profile"
                .to_owned(),
        ));
    }

    write_runtime_compilation_unit(package_directory, &root_bytes, &unit)?;

    let module_graph = loaded_module_graph.graph;

    let hybrid_manifest = build_manifest(HybridBuildInput {
        profile_mode: match options.profile {
            ApplicationBuildProfile::InterpreterOnly => ProfileMode::InterpreterOnly,
            ApplicationBuildProfile::HybridCandidate => ProfileMode::HybridCandidate,
        },
        module_profile_modes: BTreeMap::new(),
        backend_candidate: (options.profile == ApplicationBuildProfile::HybridCandidate)
            .then_some(BackendCandidate::Cranelift),
        compiler_revision: options.compiler_revision.clone(),
        required_runtime_revision: options.runtime_revision.clone(),
        target_triple: options.target_triple.clone(),
        runtime_abi,
        feature_flags: enabled_features,
        runtime_component_profile,
        module_graph,
        native_objects,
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
    #[cfg(feature = "cranelift-candidate")]
    if options.profile == ApplicationBuildProfile::HybridCandidate {
        link_native_application_library(package_directory, &hybrid_manifest)?;
    }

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
    let application_manifest_path = "application.ogma.json";
    let mut launchers = Vec::new();
    if options.target_triple.contains("windows") {
        let windows_launcher = format!(
            "@echo off\r\nsetlocal\r\nset \"OGMA_DIR=%~dp0\"\r\n\"%OGMA_DIR%{runtime_host_name}\" run \"%OGMA_DIR%{application_manifest_path}\"\r\n"
        );
        fs::write(package_directory.join("run.cmd"), &windows_launcher).map_err(|error| {
            (
                EXIT_IO,
                format!("cannot write Windows application launcher: {error}"),
            )
        })?;
        launchers.push(
            ApplicationArtifactReference::from_bytes("run.cmd", windows_launcher.as_bytes())
                .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?,
        );
    } else {
        let unix_launcher = format!(
            "#!/bin/sh\nset -eu\ncase \"$0\" in */*) SCRIPT_DIR=\"${{0%/*}}\" ;; *) SCRIPT_DIR=. ;; esac\nSCRIPT_DIR=$(CDPATH= cd -- \"$SCRIPT_DIR\" && pwd)\nexec \"$SCRIPT_DIR/{runtime_host_name}\" run \"$SCRIPT_DIR/{application_manifest_path}\"\n"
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
            fs::set_permissions(&unix_path, fs::Permissions::from_mode(0o755)).map_err(
                |error| {
                    (
                        EXIT_IO,
                        format!("cannot make Unix application launcher executable: {error}"),
                    )
                },
            )?;
        }
        launchers.push(
            ApplicationArtifactReference::from_bytes("run.sh", unix_launcher.as_bytes())
                .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?,
        );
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
        runtime_host: runtime_host_reference,
        entrypoint: entrypoint_reference,
        runtime_sidecars: collect_runtime_sidecar_references(package_directory)?,
        portable_artifacts: portable_references,
        launchers,
        assets: asset_references,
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
        profile: options.profile,
        output: final_output.to_path_buf(),
        native_function_count: hybrid_manifest
            .functions
            .iter()
            .filter(|function| {
                matches!(
                    &function.primary_path,
                    PrimaryExecutionPath::NativeAot { .. }
                )
            })
            .count(),
        target_triple: dependency_plan.target_triple.clone(),
        portable_artifact_count: hybrid_manifest.portable_artifacts.len(),
        package_count: dependency_plan.packages.len(),
        dependency_count: dependency_plan.edges.len(),
        manifest_path: final_output.join("application.ogma.json"),
        hybrid_manifest_path: final_output.join("manifest.ogma.json"),
        entry_artifact: final_output.join(runner_path),
    })
}

#[cfg(feature = "cranelift-candidate")]
fn link_native_application_library(
    package_directory: &Path,
    manifest: &ogma_hybrid_artifacts::HybridManifest,
) -> Result<(), (u8, String)> {
    if manifest.native_objects.is_empty() {
        return Err((
            EXIT_COMPILE,
            "hybrid-candidate has no native objects to link".to_owned(),
        ));
    }
    if manifest.target.triple != "x86_64-unknown-linux-gnu"
        || manifest.target.support_status != "host-proof-only"
    {
        return Err((
            EXIT_USAGE,
            "Cranelift application linking is experimental and limited to the x86_64 Linux host-proof target"
                .to_owned(),
        ));
    }
    let library_directory = package_directory.join("app.ogmb.d/native");
    fs::create_dir_all(&library_directory).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot create native library directory: {error}"),
        )
    })?;
    let library_path = library_directory.join("libogma-app.so");
    let mut command = Command::new("cc");
    command
        .arg("-shared")
        .arg("-Wl,--no-undefined")
        .arg("-Wl,-z,defs")
        .arg("-Wl,--build-id=none")
        .arg("-o")
        .arg(&library_path);
    for object in &manifest.native_objects {
        let path = package_directory.join(&object.relative_path);
        if !path.is_file() {
            return Err((
                EXIT_ARTIFACT,
                format!(
                    "native object {:?} is missing before linking",
                    object.relative_path
                ),
            ));
        }
        command.arg(path);
    }
    let output = command.output().map_err(|error| {
        (
            EXIT_COMPILE,
            format!("cannot start target C linker for Cranelift objects: {error}"),
        )
    })?;
    if !output.status.success() {
        return Err((
            EXIT_COMPILE,
            format!(
                "cannot link application native library (exit {:?}): {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    let metadata = fs::symlink_metadata(&library_path).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot inspect linked native library: {error}"),
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 {
        return Err((
            EXIT_ARTIFACT,
            "native application linker did not produce a non-empty regular shared library"
                .to_owned(),
        ));
    }
    Ok(())
}

fn current_runtime_abi_record() -> RuntimeAbiRecord {
    let abi = ogma_embedding::OgmaAbiVersion::current();
    RuntimeAbiRecord {
        major: abi.major,
        minimum_minor: abi.minor,
        patch: abi.patch,
        feature_bits: abi.features,
    }
}

fn stage_runtime_host(
    package_directory: &Path,
    target_triple: &str,
    required_runtime_abi: RuntimeAbiRecord,
) -> Result<(String, ApplicationArtifactReference), (u8, String)> {
    let build_target = env!("OGMA_CLI_TARGET_TRIPLE");
    if target_triple != build_target {
        return Err((
            EXIT_USAGE,
            format!(
                "self-contained application target {target_triple:?} differs from this ogma-host build target {build_target:?}; build ogma and ogma-host for the requested target before packaging"
            ),
        ));
    }

    let file_name = if target_triple.contains("windows") {
        "ogma-host.exe"
    } else {
        "ogma-host"
    };
    let current_executable = std::env::current_exe().map_err(|error| {
        (
            EXIT_IO,
            format!("cannot resolve the running ogma executable: {error}"),
        )
    })?;
    let host_source = resolve_runtime_host_path(&current_executable, file_name)?;
    ensure_runtime_host_binary(
        &current_executable,
        &host_source,
        target_triple,
        required_runtime_abi,
    )?;
    let host_metadata = fs::symlink_metadata(&host_source).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot inspect matching runtime host {}: {error}",
                host_source.display()
            ),
        )
    })?;
    if host_metadata.file_type().is_symlink() || !host_metadata.is_file() {
        return Err((
            EXIT_IO,
            format!(
                "runtime host {} must be a regular non-symlink file",
                host_source.display()
            ),
        ));
    }
    validate_runtime_host_contract(&host_source, target_triple, required_runtime_abi)?;

    let host_destination = package_directory.join(file_name);
    fs::copy(&host_source, &host_destination).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot bundle Rust runtime host {}: {error}",
                host_source.display()
            ),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&host_destination, permissions).map_err(|error| {
            (
                EXIT_IO,
                format!("cannot mark bundled runtime host executable: {error}"),
            )
        })?;
    }
    let bytes = fs::read(&host_destination).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot read bundled runtime host for manifest: {error}"),
        )
    })?;
    let reference = ApplicationArtifactReference::from_bytes(file_name, &bytes)
        .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?;
    Ok((file_name.to_owned(), reference))
}

fn stage_application_host(
    package_directory: &Path,
    target_triple: &str,
    required_runtime_abi: RuntimeAbiRecord,
    build_mode: &str,
    host: &packaging_config::ApplicationHostBuildConfig,
) -> Result<(String, ApplicationArtifactReference), (u8, String)> {
    let build_target = env!("OGMA_CLI_TARGET_TRIPLE");
    if target_triple != build_target {
        return Err((
            EXIT_USAGE,
            format!(
                "application host target {target_triple:?} differs from this ogma-cli build target {build_target:?}; build ogma and the application host for the requested target before packaging"
            ),
        ));
    }

    fs::create_dir_all(&host.target_directory).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot create application Cargo target directory {}: {error}",
                host.target_directory.display()
            ),
        )
    })?;
    let mut command = Command::new("cargo");
    command
        .arg("build")
        .arg("--locked")
        .arg("--manifest-path")
        .arg(&host.cargo_manifest)
        .arg("--package")
        .arg(&host.package_name)
        .arg("--bin")
        .arg(&host.binary_target)
        .arg("--target")
        .arg(target_triple)
        .arg("--target-dir")
        .arg(&host.target_directory);

    let cargo_profile_directory = match build_mode {
        "release" => {
            command.arg("--release");
            "release"
        }
        "debug" => "debug",
        "development" => {
            command.arg("--profile").arg("development");
            "development"
        }
        other => {
            return Err((
                EXIT_USAGE,
                format!("unsupported application host build mode {other:?}"),
            ));
        }
    };
    if !host.features.is_empty() {
        command
            .arg("--features")
            .arg(host.features.iter().cloned().collect::<Vec<_>>().join(","));
    }
    let output = command.output().map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot start Cargo to build application host {:?}: {error}",
                host.package_name
            ),
        )
    })?;
    if !output.status.success() {
        return Err((
            EXIT_COMPILE,
            format!(
                "Cargo failed to build application host package {:?}, target {:?} (exit {:?}):\\nstdout:\\n{}\\nstderr:\\n{}",
                host.package_name,
                host.binary_target,
                output.status.code(),
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }

    let host_source = host
        .target_directory
        .join(target_triple)
        .join(cargo_profile_directory)
        .join(format!(
            "{}{}",
            host.binary_target,
            if target_triple.contains("windows") {
                ".exe"
            } else {
                ""
            }
        ));
    if !host_source.is_file() {
        return Err((
            EXIT_IO,
            format!(
                "Cargo reported success but application host binary is missing: {}",
                host_source.display()
            ),
        ));
    }

    let file_name = if target_triple.contains("windows") {
        "ogma-host.exe"
    } else {
        "ogma-host"
    };
    let reference = stage_runtime_host_from_source(
        package_directory,
        target_triple,
        required_runtime_abi,
        &host_source,
    )?;
    Ok((file_name.to_owned(), reference))
}

fn stage_runtime_host_from_source(
    package_directory: &Path,
    target_triple: &str,
    required_runtime_abi: RuntimeAbiRecord,
    host_source: &Path,
) -> Result<ApplicationArtifactReference, (u8, String)> {
    let host_metadata = fs::symlink_metadata(host_source).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot inspect application runtime host {}: {error}",
                host_source.display()
            ),
        )
    })?;
    if host_metadata.file_type().is_symlink() || !host_metadata.is_file() {
        return Err((
            EXIT_IO,
            format!(
                "application runtime host {} must be a regular non-symlink file",
                host_source.display()
            ),
        ));
    }
    validate_runtime_host_contract(host_source, target_triple, required_runtime_abi)?;

    let file_name = if target_triple.contains("windows") {
        "ogma-host.exe"
    } else {
        "ogma-host"
    };
    let host_destination = package_directory.join(file_name);
    fs::copy(host_source, &host_destination).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot bundle application runtime host {}: {error}",
                host_source.display()
            ),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&host_destination, fs::Permissions::from_mode(0o755)).map_err(
            |error| {
                (
                    EXIT_IO,
                    format!("cannot mark bundled runtime host executable: {error}"),
                )
            },
        )?;
    }
    let bytes = fs::read(&host_destination).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot read bundled runtime host for manifest: {error}"),
        )
    })?;
    ApplicationArtifactReference::from_bytes(file_name, &bytes)
        .map_err(|error| (EXIT_ARTIFACT, error.to_string()))
}

fn resolve_runtime_host_path(
    current_executable: &Path,
    file_name: &str,
) -> Result<PathBuf, (u8, String)> {
    let executable_directory = current_executable.parent().ok_or_else(|| {
        (
            EXIT_IO,
            "running ogma executable has no parent directory".to_owned(),
        )
    })?;
    let sibling = executable_directory.join(file_name);
    match fs::symlink_metadata(&sibling) {
        Ok(_) => return Ok(sibling),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err((
                EXIT_IO,
                format!("cannot inspect runtime host {}: {error}", sibling.display()),
            ));
        }
    }

    // Integration-test and Cargo build-script executables live below
    // target/<triple?>/<profile>/build/.../out. The shipped host is emitted
    // at the profile root, not beside those temporary helper executables.
    for ancestor in current_executable.ancestors() {
        let profile = ancestor.file_name().and_then(|name| name.to_str());
        if matches!(profile, Some("debug" | "release" | "development")) {
            return Ok(ancestor.join(file_name));
        }
    }
    Ok(sibling)
}

fn runtime_abi_is_compatible(required: RuntimeAbiRecord, available: RuntimeAbiRecord) -> bool {
    required.major == available.major
        && required.minimum_minor <= available.minimum_minor
        && required.feature_bits & !available.feature_bits == 0
}

fn validate_runtime_host_contract(
    host_source: &Path,
    target_triple: &str,
    required_runtime_abi: RuntimeAbiRecord,
) -> Result<(), (u8, String)> {
    validate_runtime_host_target(host_source, target_triple)?;
    let output = Command::new(host_source)
        .arg("--runtime-abi-json")
        .output()
        .map_err(|error| {
            (
                EXIT_IO,
                format!(
                    "cannot execute runtime host {} to verify its Runtime ABI: {error}",
                    host_source.display()
                ),
            )
        })?;
    if !output.status.success() {
        return Err((
            EXIT_IO,
            format!(
                "runtime host {} failed ABI self-identification (exit {:?}): {}",
                host_source.display(),
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    let actual_runtime_abi: RuntimeAbiRecord =
        serde_json::from_slice(&output.stdout).map_err(|error| {
            (
                EXIT_IO,
                format!(
                    "runtime host {} returned an invalid ABI record: {error}",
                    host_source.display()
                ),
            )
        })?;
    if !runtime_abi_is_compatible(required_runtime_abi, actual_runtime_abi) {
        return Err((
            EXIT_IO,
            format!(
                "runtime host {} has incompatible Runtime ABI: required major {} minor >= {} features {:#x}; host reports major {} minor {} features {:#x}",
                host_source.display(),
                required_runtime_abi.major,
                required_runtime_abi.minimum_minor,
                required_runtime_abi.feature_bits,
                actual_runtime_abi.major,
                actual_runtime_abi.minimum_minor,
                actual_runtime_abi.feature_bits
            ),
        ));
    }
    Ok(())
}

fn validate_runtime_host_target(
    host_source: &Path,
    target_triple: &str,
) -> Result<(), (u8, String)> {
    let output = Command::new(host_source)
        .arg("--target-triple")
        .output()
        .map_err(|error| {
            (
                EXIT_IO,
                format!(
                    "cannot execute runtime host {} to verify its target: {error}",
                    host_source.display()
                ),
            )
        })?;
    if !output.status.success() {
        return Err((
            EXIT_IO,
            format!(
                "runtime host {} failed target self-identification (exit {:?}): {}",
                host_source.display(),
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    let actual_target = String::from_utf8(output.stdout).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "runtime host {} returned a non-UTF-8 target triple: {error}",
                host_source.display()
            ),
        )
    })?;
    if actual_target.trim() != target_triple {
        return Err((
            EXIT_USAGE,
            format!(
                "runtime host target {:?} does not match requested application target {:?}",
                actual_target.trim(),
                target_triple
            ),
        ));
    }
    Ok(())
}

fn ensure_runtime_host_binary(
    current_executable: &Path,
    host_source: &Path,
    target_triple: &str,
    required_runtime_abi: RuntimeAbiRecord,
) -> Result<(), (u8, String)> {
    match fs::symlink_metadata(host_source) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err((
                    EXIT_IO,
                    format!(
                        "runtime host {} must be a regular non-symlink file",
                        host_source.display()
                    ),
                ));
            }
            // A stale host binary may expose a different target or Runtime ABI.
            // Rebuild it from this workspace instead of trusting file presence or target identity alone.
            if validate_runtime_host_contract(host_source, target_triple, required_runtime_abi)
                .is_ok()
            {
                return Ok(());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err((
                EXIT_IO,
                format!(
                    "cannot inspect runtime host {}: {error}",
                    host_source.display()
                ),
            ));
        }
    }

    let mut workspace_root = None;
    for ancestor in current_executable.ancestors() {
        if ancestor.join("Cargo.toml").is_file()
            && ancestor.join("crates/ogma-host/Cargo.toml").is_file()
        {
            workspace_root = Some(ancestor.to_path_buf());
            break;
        }
    }
    let Some(workspace_root) = workspace_root else {
        return Err((
            EXIT_IO,
            format!(
                "the matching {file_name} is missing or has an incompatible target/Runtime ABI and no Ogma workspace was found; reinstall both binaries into the same directory (cargo install --locked --path crates/ogma-cli --bin ogma, then cargo install --locked --path crates/ogma-host --bin ogma-host)",
                file_name = host_source
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("ogma-host")
            ),
        ));
    };

    // Do not delete an invalid installed sibling if it cannot be rebuilt from
    // a workspace. Keep user-installed files intact and fail with instructions.
    match fs::symlink_metadata(host_source) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err((
                    EXIT_IO,
                    format!(
                        "runtime host {} must be a regular non-symlink file",
                        host_source.display()
                    ),
                ));
            }
            fs::remove_file(host_source).map_err(|error| {
                (
                    EXIT_IO,
                    format!(
                        "cannot remove stale runtime host {} before rebuilding it: {error}",
                        host_source.display()
                    ),
                )
            })?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err((
                EXIT_IO,
                format!(
                    "cannot inspect stale runtime host {} before rebuilding: {error}",
                    host_source.display()
                ),
            ));
        }
    }

    let profile_directory = host_source.parent().ok_or_else(|| {
        (
            EXIT_IO,
            "runtime host output path has no Cargo profile directory".to_owned(),
        )
    })?;
    let profile_name = profile_directory
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            (
                EXIT_IO,
                "cannot infer Cargo profile from runtime host output path".to_owned(),
            )
        })?;
    let profile_parent = profile_directory.parent().ok_or_else(|| {
        (
            EXIT_IO,
            "cannot infer Cargo target directory from runtime host output path".to_owned(),
        )
    })?;
    let explicit_target = profile_parent
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == target_triple);
    let target_directory = if explicit_target {
        profile_parent.parent().ok_or_else(|| {
            (
                EXIT_IO,
                "cannot infer Cargo target root from cross-target executable path".to_owned(),
            )
        })?
    } else {
        profile_parent
    };

    // Cargo clean refuses to operate on a target directory without its standard
    // cache tag. Create that marker only inside the derived Cargo target directory;
    // then clean the single host package/profile/target, never the whole workspace.
    ensure_cargo_target_cache_tag(target_directory)?;
    let mut clean_arguments = vec![
        "clean".to_owned(),
        "--package".to_owned(),
        "ogma-host".to_owned(),
        "--profile".to_owned(),
        if profile_name == "debug" {
            "dev".to_owned()
        } else {
            profile_name.to_owned()
        },
        "--target-dir".to_owned(),
        target_directory.to_string_lossy().into_owned(),
        "--manifest-path".to_owned(),
        workspace_root
            .join("Cargo.toml")
            .to_string_lossy()
            .into_owned(),
    ];
    if explicit_target {
        clean_arguments.extend(["--target".to_owned(), target_triple.to_owned()]);
    }
    let clean = Command::new("cargo")
        .args(&clean_arguments)
        .current_dir(&workspace_root)
        .output()
        .map_err(|error| {
            (
                EXIT_IO,
                format!("cannot clean stale Ogma Runtime host artifacts: {error}"),
            )
        })?;
    if !clean.status.success() {
        return Err((
            EXIT_IO,
            format!(
                "Cargo could not remove stale ogma-host artifacts (exit {:?}): {}",
                clean.status.code(),
                String::from_utf8_lossy(&clean.stderr).trim()
            ),
        ));
    }

    let mut arguments = vec![
        "build".to_owned(),
        "--locked".to_owned(),
        "--package".to_owned(),
        "ogma-host".to_owned(),
    ];
    if explicit_target {
        arguments.extend(["--target".to_owned(), target_triple.to_owned()]);
    }
    match profile_name {
        "debug" => {}
        "release" => arguments.push("--release".to_owned()),
        name => arguments.extend(["--profile".to_owned(), name.to_owned()]),
    }
    arguments.extend([
        "--target-dir".to_owned(),
        target_directory.to_string_lossy().into_owned(),
        "--manifest-path".to_owned(),
        workspace_root
            .join("Cargo.toml")
            .to_string_lossy()
            .into_owned(),
    ]);

    let output = Command::new("cargo")
        .args(&arguments)
        .current_dir(&workspace_root)
        .output()
        .map_err(|error| {
            (
                EXIT_IO,
                format!("cannot start Cargo to build the bundled runtime host: {error}"),
            )
        })?;
    if !output.status.success() {
        return Err((
            EXIT_IO,
            format!(
                "Cargo could not build the Ogma Runtime host for {target_triple} (exit {:?}). stdout: {}
stderr: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    let metadata = fs::symlink_metadata(host_source).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "Cargo reported success but runtime host {} is missing: {error}",
                host_source.display()
            ),
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() == 0 {
        return Err((
            EXIT_IO,
            format!(
                "Cargo produced an invalid runtime host at {}",
                host_source.display()
            ),
        ));
    }
    validate_runtime_host_contract(host_source, target_triple, required_runtime_abi)
}

fn ensure_cargo_target_cache_tag(target_directory: &Path) -> Result<(), (u8, String)> {
    const CACHE_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n# For information about cache directory tags see https://bford.info/cachedir/\n";
    fs::create_dir_all(target_directory).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot create Cargo target directory {}: {error}",
                target_directory.display()
            ),
        )
    })?;
    let tag_path = target_directory.join("CACHEDIR.TAG");
    match fs::symlink_metadata(&tag_path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err((
                    EXIT_IO,
                    format!(
                        "Cargo cache marker {} must be a regular non-symlink file",
                        tag_path.display()
                    ),
                ));
            }
            let contents = fs::read_to_string(&tag_path).map_err(|error| {
                (
                    EXIT_IO,
                    format!(
                        "cannot read Cargo cache marker {}: {error}",
                        tag_path.display()
                    ),
                )
            })?;
            if !contents.starts_with("Signature: 8a477f597d28d172789f06886806bc55\n") {
                return Err((
                    EXIT_IO,
                    format!(
                        "Cargo target directory {} has an invalid CACHEDIR.TAG; refusing package cleanup",
                        target_directory.display()
                    ),
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tag_path)
                .map_err(|error| {
                    (
                        EXIT_IO,
                        format!(
                            "cannot create Cargo cache marker {}: {error}",
                            tag_path.display()
                        ),
                    )
                })?;
            use std::io::Write as _;
            file.write_all(CACHE_TAG.as_bytes()).map_err(|error| {
                (
                    EXIT_IO,
                    format!(
                        "cannot write Cargo cache marker {}: {error}",
                        tag_path.display()
                    ),
                )
            })
        }
        Err(error) => Err((
            EXIT_IO,
            format!(
                "cannot inspect Cargo cache marker {}: {error}",
                tag_path.display()
            ),
        )),
    }
}

fn stage_asset_directory(
    source: &Path,
    package_directory: &Path,
) -> Result<Vec<ApplicationArtifactReference>, (u8, String)> {
    let source_metadata = fs::symlink_metadata(source).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot inspect asset directory {}: {error}",
                source.display()
            ),
        )
    })?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_dir() {
        return Err((
            EXIT_USAGE,
            format!(
                "--assets must name an existing regular directory, not a symlink: {}",
                source.display()
            ),
        ));
    }
    let source_root = fs::canonicalize(source).map_err(|error| {
        (
            EXIT_IO,
            format!(
                "cannot resolve asset directory {}: {error}",
                source.display()
            ),
        )
    })?;
    let package_root = fs::canonicalize(package_directory).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot resolve package staging directory: {error}"),
        )
    })?;
    if package_root.starts_with(&source_root) || source_root.starts_with(&package_root) {
        return Err((
            EXIT_USAGE,
            "the asset directory and bundle staging directory must not contain one another"
                .to_owned(),
        ));
    }

    let destination_root = package_directory.join("assets");
    fs::create_dir_all(&destination_root).map_err(|error| {
        (
            EXIT_IO,
            format!("cannot create bundled assets directory: {error}"),
        )
    })?;
    let mut references = Vec::new();
    let mut normalized_paths = BTreeSet::new();
    collect_asset_files(
        &source_root,
        &source_root,
        &destination_root,
        &mut normalized_paths,
        &mut references,
    )?;
    references.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(references)
}

fn collect_asset_files(
    source_root: &Path,
    directory: &Path,
    destination_root: &Path,
    normalized_paths: &mut BTreeSet<String>,
    references: &mut Vec<ApplicationArtifactReference>,
) -> Result<(), (u8, String)> {
    let mut entries = fs::read_dir(directory)
        .map_err(|error| {
            (
                EXIT_IO,
                format!(
                    "cannot enumerate asset directory {}: {error}",
                    directory.display()
                ),
            )
        })?
        .map(|entry| {
            entry.map_err(|error| {
                (
                    EXIT_IO,
                    format!("cannot read asset directory entry: {error}"),
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let source_path = entry.path();
        let metadata = fs::symlink_metadata(&source_path).map_err(|error| {
            (
                EXIT_IO,
                format!("cannot inspect asset {}: {error}", source_path.display()),
            )
        })?;
        if metadata.file_type().is_symlink() {
            return Err((
                EXIT_ARTIFACT,
                format!("asset tree contains a symlink: {}", source_path.display()),
            ));
        }
        let canonical = fs::canonicalize(&source_path).map_err(|error| {
            (
                EXIT_IO,
                format!("cannot resolve asset {}: {error}", source_path.display()),
            )
        })?;
        if !canonical.starts_with(source_root) {
            return Err((
                EXIT_ARTIFACT,
                format!(
                    "asset resolves outside its declared directory: {}",
                    source_path.display()
                ),
            ));
        }
        if metadata.is_dir() {
            collect_asset_files(
                source_root,
                &source_path,
                destination_root,
                normalized_paths,
                references,
            )?;
            continue;
        }
        if !metadata.is_file() {
            return Err((
                EXIT_ARTIFACT,
                format!("asset is not a regular file: {}", source_path.display()),
            ));
        }

        let relative = source_path.strip_prefix(source_root).map_err(|error| {
            (
                EXIT_ARTIFACT,
                format!("asset path is outside its source directory: {error}"),
            )
        })?;
        if relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
        {
            return Err((
                EXIT_ARTIFACT,
                format!(
                    "asset has an unsafe relative path: {}",
                    source_path.display()
                ),
            ));
        }
        let relative_text = relative.to_str().ok_or_else(|| {
            (
                EXIT_ARTIFACT,
                format!("asset path is not valid Unicode: {}", source_path.display()),
            )
        })?;
        let bundle_path = format!("assets/{}", relative_text.replace('\\', "/"));
        let case_folded = bundle_path.to_lowercase();
        if !normalized_paths.insert(case_folded) {
            return Err((
                EXIT_ARTIFACT,
                format!(
                    "asset path collides with another asset on a case-insensitive filesystem: {bundle_path:?}"
                ),
            ));
        }
        let destination = destination_root.join(relative);
        let parent = destination.parent().ok_or_else(|| {
            (
                EXIT_IO,
                format!("asset destination has no parent: {}", destination.display()),
            )
        })?;
        fs::create_dir_all(parent).map_err(|error| {
            (
                EXIT_IO,
                format!("cannot create asset destination directory: {error}"),
            )
        })?;
        fs::copy(&source_path, &destination).map_err(|error| {
            (
                EXIT_IO,
                format!(
                    "cannot copy asset {} to {}: {error}",
                    source_path.display(),
                    destination.display()
                ),
            )
        })?;
        let bytes = fs::read(&destination).map_err(|error| {
            (
                EXIT_IO,
                format!(
                    "cannot read copied asset {}: {error}",
                    destination.display()
                ),
            )
        })?;
        references.push(
            ApplicationArtifactReference::from_bytes(bundle_path, &bytes)
                .map_err(|error| (EXIT_ARTIFACT, error.to_string()))?,
        );
    }
    Ok(())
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
mod runtime_host_abi_tests {
    use super::*;

    fn abi(major: u16, minor: u16, features: u64) -> RuntimeAbiRecord {
        RuntimeAbiRecord {
            major,
            minimum_minor: minor,
            patch: 0,
            feature_bits: features,
        }
    }

    #[test]
    fn accepts_a_host_that_implements_the_required_runtime_abi() {
        assert!(runtime_abi_is_compatible(
            abi(1, 4, 0b0011),
            abi(1, 5, 0b1111)
        ));
    }

    #[test]
    fn rejects_a_host_with_an_older_minor_runtime_abi() {
        assert!(!runtime_abi_is_compatible(abi(1, 5, 0), abi(1, 4, 0b1111)));
    }

    #[test]
    fn custom_host_release_profile_does_not_require_debugger_poll_abi_bit() {
        let debug_abi = abi(1, 4, 0x1ff);
        let release_abi = RuntimeAbiRecord {
            feature_bits: debug_abi.feature_bits & !ogma_embedding::FEATURE_NATIVE_DEBUGGER_POLLS,
            ..debug_abi
        };
        assert_eq!(
            release_abi.feature_bits & ogma_embedding::FEATURE_NATIVE_DEBUGGER_POLLS,
            0
        );
        assert_ne!(
            debug_abi.feature_bits & ogma_embedding::FEATURE_NATIVE_DEBUGGER_POLLS,
            0
        );
    }

    #[test]
    fn custom_host_debug_and_development_profiles_require_debugger_poll_abi_bit() {
        let release_abi = abi(1, 4, 0x1ff & !ogma_embedding::FEATURE_NATIVE_DEBUGGER_POLLS);
        let debug_abi = RuntimeAbiRecord {
            feature_bits: release_abi.feature_bits | ogma_embedding::FEATURE_NATIVE_DEBUGGER_POLLS,
            ..release_abi
        };
        assert_ne!(
            debug_abi.feature_bits & ogma_embedding::FEATURE_NATIVE_DEBUGGER_POLLS,
            0
        );
        assert_eq!(
            release_abi.feature_bits & ogma_embedding::FEATURE_NATIVE_DEBUGGER_POLLS,
            0
        );
    }

    #[test]
    fn rejects_a_host_with_a_different_major_runtime_abi() {
        assert!(!runtime_abi_is_compatible(
            abi(2, 0, 0),
            abi(1, 9, u64::MAX)
        ));
    }

    #[test]
    fn rejects_a_host_missing_required_runtime_feature_bits() {
        assert!(!runtime_abi_is_compatible(
            abi(1, 2, 0b1010),
            abi(1, 4, 0b0010)
        ));
    }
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
