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
    /// Cargo package and binary target that statically registers this app's Host Modules/Providers.
    #[serde(default)]
    application_host: Option<ApplicationHostDocument>,
    #[serde(default)]
    native_provider: Option<NativeProviderResolutionDocument>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplicationHostDocument {
    /// Cargo workspace/package manifest passed to Cargo for metadata and build.
    cargo_manifest: PathBuf,
    /// Exact Cargo package manifest containing the application host binary.
    host_package_manifest: PathBuf,
    /// Exact binary target name to build and stage in place of generic ogma-host.
    binary_target: String,
    /// Explicit Cargo features enabled on the host package for static registrations.
    #[serde(default)]
    features: BTreeSet<String>,
}

/// Validated Cargo inputs required to build and stage an app-specific host executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApplicationHostBuildConfig {
    /// Canonical workspace or package Cargo manifest.
    pub cargo_manifest: PathBuf,
    /// Canonical manifest of the selected host package.
    pub package_manifest: PathBuf,
    /// Exact package name from Cargo metadata.
    pub package_name: String,
    /// Exact executable target name from Cargo metadata.
    pub binary_target: String,
    /// Authoritative Cargo workspace target directory from metadata.
    pub target_directory: PathBuf,
    /// Explicit features passed to Cargo when building the host binary.
    pub features: BTreeSet<String>,
}

/// Resolved runtime graph plus an optional statically linked application host.
#[derive(Clone, Debug)]
pub(crate) struct LoadedModuleGraph {
    /// OGM-68 module graph input.
    pub graph: ModuleGraphInput,
    /// Application-specific Cargo host target, when configured.
    pub application_host: Option<ApplicationHostBuildConfig>,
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
) -> Result<LoadedModuleGraph, String> {
    let config_bytes = read_regular_file(config_path, "application module graph")?;
    let config_value = ogma_bytecode::parse_json_strict(config_bytes.as_bytes())
        .map_err(|error| format!("application module graph is invalid JSON: {error}"))?;
    reject_duplicate_string_sets(&config_value, "root")?;
    let config: ApplicationModuleGraphDocument = serde_json::from_value(config_value)
        .map_err(|error| format!("application module graph is invalid schema: {error}"))?;
    if config.format != MODULE_GRAPH_FORMAT || config.version != MODULE_GRAPH_VERSION {
        return Err(format!(
            "unsupported application module graph format/version {:?}/{}; expected {MODULE_GRAPH_FORMAT}/{MODULE_GRAPH_VERSION}",
            config.format, config.version
        ));
    }

    let config_root = config_path.parent().unwrap_or(Path::new("."));
    let mut application_host_metadata: Option<(PathBuf, PathBuf, String, PathBuf)> = None;
    let application_host = match config.application_host {
        Some(host_config) => {
            if host_config.binary_target.trim().is_empty() {
                return Err(
                    "application_host.binary_target must be a non-empty Cargo bin target name"
                        .to_owned(),
                );
            }
            let cargo_manifest = resolve_config_file(
                config_root,
                &host_config.cargo_manifest,
                "application host workspace Cargo manifest",
            )?;
            let package_manifest = resolve_config_file(
                config_root,
                &host_config.host_package_manifest,
                "application host package Cargo manifest",
            )?;
            let metadata =
                run_cargo_metadata(&cargo_manifest, target_triple, &host_config.features)?;
            let (package_id, package_name) = application_host_package(
                &metadata,
                &package_manifest,
                &host_config.binary_target,
                &host_config.features,
            )?;
            let target_directory = cargo_target_directory(&metadata)?;
            application_host_metadata = Some((
                cargo_manifest.clone(),
                package_manifest.clone(),
                metadata,
                target_directory.clone(),
            ));
            let _ = package_id;
            Some(ApplicationHostBuildConfig {
                cargo_manifest,
                package_manifest,
                package_name,
                binary_target: host_config.binary_target,
                target_directory,
                features: host_config.features,
            })
        }
        None => None,
    };

    let native_provider_plan = match config.native_provider {
        Some(provider_config) => {
            if provider_config.root_requirements.is_empty() {
                return Err(
                    "native_provider.root_requirements must be non-empty when Native Provider resolution is requested"
                        .to_owned(),
                );
            }
            let cargo_manifest = resolve_config_file(
                config_root,
                &provider_config.cargo_manifest,
                "Cargo manifest",
            )?;
            let default_host_manifest = application_host
                .as_ref()
                .map(|host| host.package_manifest.as_path())
                .unwrap_or(&provider_config.cargo_manifest);
            let host_manifest = resolve_config_file(
                config_root,
                provider_config
                    .host_package_manifest
                    .as_deref()
                    .unwrap_or(default_host_manifest),
                "host Cargo package manifest",
            )?;
            let metadata = if let Some((app_cargo, app_host, metadata, _target_directory)) =
                application_host_metadata.as_ref()
            {
                if &cargo_manifest != app_cargo || &host_manifest != app_host {
                    return Err(
                        "native_provider Cargo workspace/package manifests must match application_host; provider packages must be linked into the selected application host binary"
                            .to_owned(),
                    );
                }
                metadata.clone()
            } else {
                run_cargo_metadata(&cargo_manifest, target_triple, &BTreeSet::new())?
            };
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

    Ok(LoadedModuleGraph {
        graph: ModuleGraphInput {
            modules: config.modules,
            roots: config.roots,
            runtime_imports: config.runtime_imports,
            native_module_references: config.native_module_references,
            enabled_features,
            granted_capabilities: config.granted_capabilities,
            enabled_native_requirements: config.enabled_native_requirements,
            native_provider_plan,
        },
        application_host,
    })
}

/// Rejects duplicate values in every JSON array that represents a set.
///
/// The versioned module-graph schema uses uniqueItems for all arrays of
/// primitive strings. Serde BTreeSet deserialization would otherwise silently
/// collapse duplicates before semantic validation can observe them.
fn reject_duplicate_string_sets(value: &Value, location: &str) -> Result<(), String> {
    match value {
        Value::Array(items) => {
            if items.iter().all(Value::is_string) {
                let mut seen = BTreeSet::new();
                for (index, item) in items.iter().enumerate() {
                    let member = item.as_str().expect("all items were checked as strings");
                    if !seen.insert(member) {
                        return Err(format!(
                            "application module graph contains duplicate string-set item {member:?} at {location}[{index}]"
                        ));
                    }
                }
            }
            for (index, item) in items.iter().enumerate() {
                reject_duplicate_string_sets(item, &format!("{location}[{index}]"))?;
            }
        }
        Value::Object(fields) => {
            for (name, item) in fields {
                reject_duplicate_string_sets(item, &format!("{location}.{name}"))?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
    Ok(())
}

pub(crate) fn ensure_runtime_graph_is_linked(
    graph: &ModuleGraphInput,
    application_host_present: bool,
) -> Result<(), String> {
    let has_runtime_host_closure = !graph.roots.is_empty()
        || !graph.runtime_imports.is_empty()
        || !graph.native_module_references.is_empty()
        || graph.native_provider_plan.is_some();
    if has_runtime_host_closure && !application_host_present {
        return Err(
            "a non-empty Host Module/Native Provider closure requires application_host with a statically linked Cargo bin target; the generic ogma-host has no app-specific registration table"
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

fn cargo_target_directory(metadata_json: &str) -> Result<PathBuf, String> {
    let metadata: Value = serde_json::from_str(metadata_json)
        .map_err(|error| format!("cargo metadata is invalid JSON: {error}"))?;
    let target_directory = metadata
        .get("target_directory")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| "cargo metadata has no target_directory".to_owned())?;
    if !target_directory.is_absolute() {
        return Err(format!(
            "cargo metadata target_directory must be absolute: {}",
            target_directory.display()
        ));
    }
    Ok(target_directory)
}

fn run_cargo_metadata(
    manifest: &Path,
    target_triple: &str,
    features: &BTreeSet<String>,
) -> Result<String, String> {
    let mut command = Command::new("cargo");
    command
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--filter-platform",
            target_triple,
            "--manifest-path",
        ])
        .arg(manifest);
    if !features.is_empty() {
        command
            .arg("--features")
            .arg(features.iter().cloned().collect::<Vec<_>>().join(","));
    }
    let output = command.output().map_err(|error| {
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

fn application_host_package(
    metadata_json: &str,
    manifest_path: &Path,
    binary_target: &str,
    enabled_features: &BTreeSet<String>,
) -> Result<(String, String), String> {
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
            "cargo metadata must contain exactly one application host package for {}; found {}",
            manifest_path.display(),
            matches.len()
        ));
    }
    let package = matches[0];
    let package_id = package
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "application host package has no Cargo package ID".to_owned())?
        .to_owned();
    let package_name = package
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "application host package has no Cargo package name".to_owned())?
        .to_owned();

    let targets = package
        .get("targets")
        .and_then(Value::as_array)
        .ok_or_else(|| "application host package has no Cargo targets array".to_owned())?;
    let binary_matches = targets
        .iter()
        .filter(|target| {
            target.get("name").and_then(Value::as_str) == Some(binary_target)
                && target
                    .get("kind")
                    .and_then(Value::as_array)
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_str() == Some("bin")))
        })
        .collect::<Vec<_>>();
    if binary_matches.len() != 1 {
        return Err(format!(
            "application_host.binary_target {binary_target:?} must identify exactly one bin target in Cargo package {package_name:?}; found {}",
            binary_matches.len()
        ));
    }
    let required_features = binary_matches[0]
        .get("required-features")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<BTreeSet<_>>();
    let missing_features = required_features
        .difference(&enabled_features.iter().map(String::as_str).collect())
        .copied()
        .collect::<Vec<_>>();
    if !missing_features.is_empty() {
        return Err(format!(
            "application host binary target {binary_target:?} requires Cargo features {:?}; add them to application_host.features",
            missing_features
        ));
    }

    let dependencies = package
        .get("dependencies")
        .and_then(Value::as_array)
        .ok_or_else(|| "application host package has no Cargo dependencies array".to_owned())?;
    let has_ogma_host = dependencies.iter().any(|dependency| {
        dependency.get("name").and_then(Value::as_str) == Some("ogma-host")
            && dependency.get("optional").and_then(Value::as_bool) != Some(true)
            && dependency.get("kind").and_then(Value::as_str) != Some("dev")
    });
    if !has_ogma_host {
        return Err(format!(
            "application host package {package_name:?} must directly depend on the ogma-host library and call ogma_host::run_with_initializer"
        ));
    }
    Ok((package_id, package_name))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn application_module_graph_rejects_duplicate_string_set_members_before_deserialization() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ogma-application-module-graph-sets-{}-{nonce}.json",
            std::process::id()
        ));
        fs::write(
            &path,
            br#"{
                "format":"ogma.application-module-graph",
                "version":1,
                "modules":[{
                    "specifier":"ogma:test-host",
                    "version":"1.0.0",
                    "kind":"host",
                    "dependencies":[],
                    "exports":["add","add"],
                    "required_features":[],
                    "required_capabilities":[],
                    "native_requirements":[]
                }],
                "roots":["ogma:test-host"]
            }"#,
        )
        .expect("write application module graph with duplicate export");
        let error = load_module_graph(&path, "x86_64-unknown-linux-gnu", BTreeSet::new())
            .expect_err("duplicate set members must fail closed");
        let _ = fs::remove_file(&path);
        assert!(
            error.contains("duplicate string-set item") && error.contains("modules[0].exports"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn application_module_graph_rejects_duplicate_json_keys() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ogma-application-module-graph-{}-{nonce}.json",
            std::process::id()
        ));
        fs::write(
            &path,
            br#"{"format":"ogma.application-module-graph","format":"other","version":1}"#,
        )
        .expect("write malformed application module graph");
        let error = load_module_graph(&path, "x86_64-unknown-linux-gnu", BTreeSet::new())
            .expect_err("duplicate JSON keys must fail closed");
        let _ = fs::remove_file(&path);
        assert!(
            error.contains("duplicate JSON object key"),
            "unexpected error: {error}"
        );
    }
}
