//! Strict, source-controlled configuration adapters for application Host Modules,
//! Runtime profiles and Cargo-validated Native Provider closures.

use ogma_hybrid_artifacts::{
    HostModuleDefinition, ModuleGraphInput, ModuleReference, RuntimeComponentProfileRecord,
    runtime_component_profile_from_report_json,
};
use ogma_packaging::resolve_native_provider_plan;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const MODULE_GRAPH_FORMAT: &str = "ogma.application-module-graph";
const MODULE_GRAPH_VERSION: u16 = 1;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplicationModuleGraphDocument {
    format: String,
    version: u16,
    #[serde(default)]
    modules: Vec<HostModuleDefinition>,
    #[serde(default)]
    roots: BTreeSet<String>,
    #[serde(default)]
    runtime_imports: Vec<ModuleReference>,
    #[serde(default)]
    native_module_references: Vec<ModuleReference>,
    #[serde(default)]
    granted_capabilities: BTreeSet<String>,
    #[serde(default)]
    enabled_native_requirements: BTreeSet<String>,
    #[serde(default)]
    native_provider: Option<NativeProviderResolutionDocument>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeProviderResolutionDocument {
    /// Cargo manifest for the Rust host application that owns provider dependencies.
    cargo_manifest: PathBuf,
    /// Package manifest inside that Cargo workspace. Defaults to cargo_manifest.
    host_package_manifest: Option<PathBuf>,
    /// Trusted OGM-107 provider descriptor JSON files.
    descriptors: Vec<PathBuf>,
    /// Must equal the logical Native requirements of the retained Host Module closure.
    root_requirements: BTreeSet<String>,
    /// Explicit requirement -> provider choices where more than one provider is available.
    #[serde(default)]
    explicit_selections: BTreeMap<String, String>,
}

pub(crate) fn load_runtime_profile(
    report_path: &Path,
    profile_id: &str,
    expected_execution_backend: &str,
) -> Result<RuntimeComponentProfileRecord, String> {
    let report = read_regular_file(report_path, "runtime profile report")?;
    let profile =
        runtime_component_profile_from_report_json(&report, profile_id).map_err(|error| {
            format!("cannot read validated OGM-28 profile {profile_id:?}: {error:#}")
        })?;
    if profile.execution_backend != expected_execution_backend {
        return Err(format!(
            "application build profile requires execution backend {expected_execution_backend:?}; runtime profile {profile_id:?} selects {:?}",
            profile.execution_backend
        ));
    }
    if profile.host_compatibility != "none" {
        return Err(format!(
            "the bundled application host does not yet provide {:?} host compatibility modules; select a profile with hostCompatibility=none",
            profile.host_compatibility
        ));
    }
    if !matches!(
        profile.build_mode.as_str(),
        "debug" | "development" | "release"
    ) {
        return Err(format!(
            "runtime profile {profile_id:?} has unsupported buildMode {:?}",
            profile.build_mode
        ));
    }
    Ok(profile)
}

pub(crate) fn load_module_graph(
    config_path: &Path,
    target_triple: &str,
    enabled_features: BTreeSet<String>,
) -> Result<ModuleGraphInput, String> {
    let config_bytes = read_regular_file(config_path, "application module graph")?;
    let config: ApplicationModuleGraphDocument = serde_json::from_str(&config_bytes)
        .map_err(|error| format!("application module graph is invalid JSON/schema: {error}"))?;
    if config.format != MODULE_GRAPH_FORMAT || config.version != MODULE_GRAPH_VERSION {
        return Err(format!(
            "unsupported application module graph format/version {:?}/{}; expected {MODULE_GRAPH_FORMAT}/{MODULE_GRAPH_VERSION}",
            config.format, config.version
        ));
    }

    let native_provider_plan = match config.native_provider {
        Some(provider_config) => {
            if provider_config.root_requirements.is_empty() {
                return Err(
                    "native_provider.root_requirements must be non-empty when Native Provider resolution is requested"
                        .to_owned(),
                );
            }
            let config_root = config_path.parent().unwrap_or(Path::new("."));
            let cargo_manifest = resolve_config_file(
                config_root,
                &provider_config.cargo_manifest,
                "Cargo manifest",
            )?;
            let host_manifest = resolve_config_file(
                config_root,
                provider_config
                    .host_package_manifest
                    .as_ref()
                    .unwrap_or(&provider_config.cargo_manifest),
                "host Cargo package manifest",
            )?;
            let metadata = run_cargo_metadata(&cargo_manifest, target_triple)?;
            let host_package_id = package_id_for_manifest(&metadata, &host_manifest)?;
            let descriptor_documents = provider_config
                .descriptors
                .iter()
                .map(|path| {
                    let path =
                        resolve_config_file(config_root, path, "Native Provider descriptor")?;
                    read_regular_file(&path, "Native Provider descriptor")
                })
                .collect::<Result<Vec<_>, _>>()?;
            if descriptor_documents.is_empty() {
                return Err(
                    "native_provider.descriptors must contain at least one OGM-107 descriptor"
                        .to_owned(),
                );
            }
            Some(
                resolve_native_provider_plan(
                    &metadata,
                    target_triple,
                    BTreeSet::from([host_package_id]),
                    &descriptor_documents,
                    provider_config.root_requirements,
                    provider_config.explicit_selections,
                )
                .map_err(|error| format!("Native Provider resolution failed: {error}"))?,
            )
        }
        None => None,
    };

    Ok(ModuleGraphInput {
        modules: config.modules,
        roots: config.roots,
        runtime_imports: config.runtime_imports,
        native_module_references: config.native_module_references,
        enabled_features,
        granted_capabilities: config.granted_capabilities,
        enabled_native_requirements: config.enabled_native_requirements,
        native_provider_plan,
    })
}

pub(crate) fn ensure_runtime_graph_is_linked(graph: &ModuleGraphInput) -> Result<(), String> {
    if !graph.roots.is_empty()
        || !graph.runtime_imports.is_empty()
        || !graph.native_module_references.is_empty()
        || graph.native_provider_plan.is_some()
    {
        return Err(
            "the bundled ogma-host currently has no statically registered Host Module table or linked Native Provider implementations; refusing to package a non-empty runtime host closure"
                .to_owned(),
        );
    }
    Ok(())
}

fn resolve_config_file(root: &Path, path: &Path, label: &str) -> Result<PathBuf, String> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let metadata = fs::symlink_metadata(&joined)
        .map_err(|error| format!("cannot inspect {label} {}: {error}", joined.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!(
            "{label} {} must be a regular non-symlink file",
            joined.display()
        ));
    }
    fs::canonicalize(&joined)
        .map_err(|error| format!("cannot resolve {label} {}: {error}", joined.display()))
}

fn read_regular_file(path: &Path, label: &str) -> Result<String, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect {label} {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!(
            "{label} {} must be a regular non-symlink file",
            path.display()
        ));
    }
    if metadata.len() > 16 * 1024 * 1024 {
        return Err(format!(
            "{label} {} exceeds the 16 MiB input limit",
            path.display()
        ));
    }
    fs::read_to_string(path)
        .map_err(|error| format!("cannot read {label} {}: {error}", path.display()))
}

fn run_cargo_metadata(manifest: &Path, target_triple: &str) -> Result<String, String> {
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--filter-platform",
            target_triple,
            "--manifest-path",
        ])
        .arg(manifest)
        .output()
        .map_err(|error| {
            format!(
                "cannot start cargo metadata for {}: {error}",
                manifest.display()
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed for target {target_triple} and manifest {} (exit {:?}): {}",
            manifest.display(),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| format!("cargo metadata output is not UTF-8: {error}"))
}

fn package_id_for_manifest(metadata_json: &str, manifest_path: &Path) -> Result<String, String> {
    let metadata: Value = serde_json::from_str(metadata_json)
        .map_err(|error| format!("cargo metadata is invalid JSON: {error}"))?;
    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "cargo metadata has no packages array".to_owned())?;
    let expected_path = manifest_path.to_string_lossy();
    let matches = packages
        .iter()
        .filter(|package| {
            package
                .get("manifest_path")
                .and_then(Value::as_str)
                .is_some_and(|path| path == expected_path)
        })
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(format!(
            "cargo metadata must contain exactly one package for host manifest {}; found {}",
            manifest_path.display(),
            matches.len()
        ));
    }
    matches[0]
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "host Cargo package has no exact Cargo package ID".to_owned())
}
