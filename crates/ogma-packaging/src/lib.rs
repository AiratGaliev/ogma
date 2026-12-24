//! Build-time dependency ingestion and deterministic application dependency planning.
//!
//! pnpm remains the JavaScript package-manager authority. This crate reads its
//! pinned lockfile; it does not install packages, resolve registry versions,
//! inspect node_modules, execute lifecycle scripts, or replace Cargo/OGM-107.

use ogma_bytecode::sha256_hex;
use serde::de::DeserializeOwned;
#[cfg(feature = "pnpm-lockfile")]
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

const LOCKFILE_VERSION: &str = "9.0";
const PNPM_VERSION: &str = "12.18.0";
#[cfg(feature = "pnpm-lockfile")]
const MAX_LOCKFILE_BYTES: usize = 32 * 1024 * 1024;
const MAX_PACKAGES: usize = 100_000;
const MAX_EDGES: usize = 500_000;
#[cfg(feature = "pnpm-lockfile")]
const MAX_YAML_NESTING: usize = 64;

/// YAML value adapter that rejects duplicate mapping keys and excessive nesting.
///
/// pnpm lockfiles are build inputs, so accepting parser-dependent first/last-key-wins
/// semantics would make the dependency graph ambiguous. The lockfile contract uses
/// string mapping keys throughout; non-string keys are rejected at this boundary.
#[cfg(feature = "pnpm-lockfile")]
struct StrictYamlValueSeed {
    depth: usize,
}

#[cfg(feature = "pnpm-lockfile")]
impl<'de> DeserializeSeed<'de> for StrictYamlValueSeed {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if self.depth > MAX_YAML_NESTING {
            return Err(de::Error::custom(format!(
                "pnpm YAML nesting exceeds the maximum depth of {MAX_YAML_NESTING}"
            )));
        }
        deserializer.deserialize_any(StrictYamlVisitor { depth: self.depth })
    }
}

#[cfg(feature = "pnpm-lockfile")]
struct StrictYamlVisitor {
    depth: usize,
}

#[cfg(feature = "pnpm-lockfile")]
impl<'de> Visitor<'de> for StrictYamlVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a pnpm YAML scalar, sequence, or mapping with unique string keys")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite YAML numbers are not valid pnpm lockfile values"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(value) = sequence.next_element_seed(StrictYamlValueSeed {
            depth: self.depth + 1,
        })? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A>(self, mut mapping: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut values = Map::new();
        while let Some(key) = mapping.next_key::<String>()? {
            if values.contains_key(&key) {
                return Err(de::Error::custom(format!(
                    "duplicate YAML mapping key {key:?}"
                )));
            }
            let value = mapping.next_value_seed(StrictYamlValueSeed {
                depth: self.depth + 1,
            })?;
            values.insert(key, value);
        }
        Ok(Value::Object(values))
    }
}

/// Pinned pnpm executable version supported by the initial packaging contract.
pub const SUPPORTED_PNPM_VERSION: &str = PNPM_VERSION;

/// Stable parse/planning error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PackagingError {
    /// Stable machine-readable error code.
    pub code: &'static str,
    /// Actionable diagnostic.
    pub message: String,
}

impl PackagingError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for PackagingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PackagingError {}

/// npm package identity encoded by a pnpm package or snapshot key.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct PnpmPackageIdentity {
    /// Package name, including npm scope.
    pub name: String,
    /// Exact lockfile version token, including any peer-context suffix.
    pub version: String,
    /// Version without a pnpm peer-context suffix.
    pub base_version: String,
}

/// Dependency category preserved from the pnpm lockfile.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PnpmDependencyKind {
    /// Runtime dependency.
    Dependencies,
    /// Development-only dependency.
    DevDependencies,
    /// Optional dependency.
    OptionalDependencies,
}

/// Options for producing a target-specific dependency graph.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PnpmPlanOptions {
    /// pnpm importer path, such as . or apps/desktop.
    pub importer: String,
    /// Rust target triple used for pnpm OS/CPU/libc filtering.
    pub target_triple: String,
    /// Whether to include importer devDependencies.
    pub include_dev_dependencies: bool,
}

impl PnpmPlanOptions {
    /// Release-oriented options for the root importer.
    #[must_use]
    pub fn release(target_triple: impl Into<String>) -> Self {
        Self {
            importer: ".".to_owned(),
            target_triple: target_triple.into(),
            include_dev_dependencies: false,
        }
    }
}

/// Direct dependency declared by the selected importer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PnpmRootDependency {
    /// Importer dependency name.
    pub name: String,
    /// Dependency category.
    pub kind: PnpmDependencyKind,
    /// Manifest specifier recorded by pnpm.
    pub specifier: String,
    /// Exact resolution string recorded by pnpm.
    pub resolved_version: String,
    /// Exact target snapshot key.
    pub package_id: String,
}

/// Edge in the selected transitive dependency closure.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PnpmDependencyEdge {
    /// Source snapshot key, or None for importer dependencies.
    pub from_package_id: Option<String>,
    /// Source importer for a root dependency.
    pub from_importer: Option<String>,
    /// Dependency name as declared by its source.
    pub dependency_name: String,
    /// Dependency category.
    pub kind: PnpmDependencyKind,
    /// Importer specifier or snapshot resolution string.
    pub specifier: String,
    /// Exact pnpm-resolved version/reference.
    pub resolved_version: String,
    /// Exact target snapshot key.
    pub to_package_id: String,
}

/// Optional dependency omitted from this target's graph.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PnpmExcludedOptionalDependency {
    /// Source snapshot key, or None for importer dependencies.
    pub from_package_id: Option<String>,
    /// Source importer for a root dependency.
    pub from_importer: Option<String>,
    /// Dependency name.
    pub dependency_name: String,
    /// Resolved version, when present in the lockfile.
    pub resolved_version: Option<String>,
    /// Reason for exclusion.
    pub reason: String,
}

/// Package and snapshot provenance retained for a resolved package.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PnpmPackageNode {
    /// Exact pnpm snapshot key.
    pub id: String,
    /// npm package name.
    pub name: String,
    /// Base package version.
    pub version: String,
    /// Package subresource integrity, if present.
    pub integrity: Option<String>,
    /// Complete resolution metadata from the pnpm package record.
    pub resolution: Value,
    /// Complete package metadata, including platform/peer metadata.
    pub package_metadata: Value,
    /// Complete snapshot metadata, including dependency topology.
    pub snapshot_metadata: Value,
}

/// Build-time application package metadata pinned to a pnpm importer.
///
/// Lifecycle scripts are retained as provenance only. The packaging crate
/// never executes them.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PnpmApplicationManifest {
    /// Package identity name.
    pub name: String,
    /// Package identity version.
    pub version: String,
    /// Exact package manager pin.
    pub package_manager: String,
    /// Runtime module type selected by package.json.
    pub package_type: String,
    /// Legacy package entry field, if present.
    pub main: Option<String>,
    /// package.json exports value, preserved for the existing Node resolver.
    pub exports: Option<Value>,
    /// package.json imports value, preserved for the existing Node resolver.
    pub imports: Option<Value>,
    /// Declared dependencies (name -> manifest specifier).
    pub dependencies: BTreeMap<String, String>,
    /// Declared optional dependencies (name -> manifest specifier).
    pub optional_dependencies: BTreeMap<String, String>,
    /// Declared development dependencies (name -> manifest specifier).
    pub dev_dependencies: BTreeMap<String, String>,
    /// Build lifecycle scripts preserved for audit; none are executed.
    pub lifecycle_scripts: BTreeMap<String, String>,
}

/// Deterministic target-specific dependency plan for one importer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PnpmBuildPlan {
    /// Validated application package metadata.
    pub application: PnpmApplicationManifest,
    /// Stable build-plan format identifier.
    pub format: String,
    /// Build-plan schema version.
    pub version: String,
    /// Pinned pnpm version.
    pub pnpm_version: String,
    /// Digest of the optional pnpm boot document (package-manager/config graph).
    pub pnpm_boot_document_sha256: Option<String>,
    /// SHA-256 of exact source lockfile bytes, including all YAML documents.
    pub lockfile_sha256: String,
    /// Exact pnpm lockfile format version.
    pub lockfile_version: String,
    /// Selected importer path.
    pub importer: String,
    /// Target triple used for package platform selection.
    pub target_triple: String,
    /// Whether development dependencies were included.
    pub include_dev_dependencies: bool,
    /// Direct dependency roots in deterministic order.
    pub roots: Vec<PnpmRootDependency>,
    /// Reachable package nodes sorted by snapshot key.
    pub packages: Vec<PnpmPackageNode>,
    /// Complete dependency edges in deterministic order.
    pub edges: Vec<PnpmDependencyEdge>,
    /// Optional dependencies intentionally excluded for this target.
    pub excluded_optional_dependencies: Vec<PnpmExcludedOptionalDependency>,
}

/// Validated, immutable view of pnpm lockfile v9.
///
/// Package records, snapshots and their metadata are retained. Parsing/planning
/// is read-only and never invokes pnpm, contacts a package registry, or reads
/// the materialized node_modules tree.
#[derive(Clone, Debug)]
pub struct PnpmLockfile {
    lockfile_sha256: String,
    pnpm_boot_document_sha256: Option<String>,
    pnpm_version: String,
    importers: BTreeMap<String, ImporterRecord>,
    packages: BTreeMap<String, PackageRecord>,
    snapshots: BTreeMap<String, SnapshotRecord>,
}

#[derive(Clone, Debug)]
struct ImporterRecord {
    dependencies: BTreeMap<String, DependencySpec>,
    dev_dependencies: BTreeMap<String, DependencySpec>,
    optional_dependencies: BTreeMap<String, DependencySpec>,
    metadata: Value,
}

#[derive(Clone, Debug)]
struct DependencySpec {
    specifier: String,
    version: String,
}

#[derive(Clone, Debug)]
struct PackageRecord {
    identity: PnpmPackageIdentity,
    resolution: Value,
    metadata: Value,
    integrity: Option<String>,
    os: Vec<String>,
    cpu: Vec<String>,
    libc: Vec<String>,
}

#[derive(Clone, Debug)]
struct SnapshotRecord {
    dependencies: BTreeMap<String, String>,
    optional_dependencies: BTreeMap<String, String>,
    optional: bool,
    metadata: Value,
}

#[derive(Clone, Debug)]
struct TargetPlatform {
    os: String,
    cpu: String,
    libc: Option<String>,
}

impl PnpmLockfile {
    /// Parses pnpm lockfile v9 and validates package/snapshot record structure.
    #[cfg(feature = "pnpm-lockfile")]
    pub fn parse(source: &str) -> Result<Self, PackagingError> {
        if source.len() > MAX_LOCKFILE_BYTES {
            return Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_TOO_LARGE",
                format!("pnpm lockfile exceeds {MAX_LOCKFILE_BYTES} bytes"),
            ));
        }

        let documents = yaml_serde::Deserializer::from_str(source)
            .map(|document| StrictYamlValueSeed { depth: 0 }.deserialize(document))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                PackagingError::new(
                    "ERR_OGMA_LOCKFILE_YAML",
                    format!("cannot parse pnpm lockfile YAML stream: {error}"),
                )
            })?;
        if documents.is_empty() || documents.len() > 2 {
            return Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_DOCUMENTS",
                format!(
                    "pnpm v12 lockfile must contain one project document and at most one boot document; found {}",
                    documents.len()
                ),
            ));
        }

        // pnpm 12 optionally writes a boot document first. It pins pnpm itself
        // and config dependencies; the final document is always the app graph.
        let (boot_document, project_document) = if documents.len() == 2 {
            (Some(&documents[0]), &documents[1])
        } else {
            (None, &documents[0])
        };
        let root = as_object(project_document, "project lockfile document")?;
        let version = validate_document_version(root, "project lockfile document")?;
        if let Some(boot) = boot_document {
            let boot_root = as_object(boot, "pnpm boot document")?;
            let boot_version = validate_document_version(boot_root, "pnpm boot document")?;
            if boot_version != version {
                return Err(PackagingError::new(
                    "ERR_OGMA_LOCKFILE_VERSION",
                    format!(
                        "boot document uses {boot_version:?}, project document uses {version:?}"
                    ),
                ));
            }
            let boot_importers = as_object(
                required(boot_root, "importers", "pnpm boot document")?,
                "boot importers",
            )?;
            if boot_importers.len() != 1 || !boot_importers.contains_key(".") {
                return Err(PackagingError::new(
                    "ERR_OGMA_LOCKFILE_BOOT_DOCUMENT",
                    "pnpm boot document must contain only the root importer '.'",
                ));
            }
            as_object(
                required(boot_root, "packages", "pnpm boot document")?,
                "boot packages",
            )?;
            as_object(
                required(boot_root, "snapshots", "pnpm boot document")?,
                "boot snapshots",
            )?;
        }
        let pnpm_boot_document_sha256 = boot_document
            .map(|boot| {
                serde_json::to_vec(boot)
                    .map(|bytes| sha256_hex(&bytes))
                    .map_err(|error| {
                        PackagingError::new(
                            "ERR_OGMA_LOCKFILE_YAML",
                            format!("cannot normalize pnpm boot document: {error}"),
                        )
                    })
            })
            .transpose()?;

        let importer_values = as_object(
            required(root, "importers", "project lockfile document")?,
            "importers",
        )?;
        let package_values = as_object(required(root, "packages", "lockfile root")?, "packages")?;
        let snapshot_values =
            as_object(required(root, "snapshots", "lockfile root")?, "snapshots")?;
        if package_values.len() > MAX_PACKAGES || snapshot_values.len() > MAX_PACKAGES {
            return Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_GRAPH_TOO_LARGE",
                format!("lockfile exceeds {MAX_PACKAGES} package/snapshot records"),
            ));
        }

        let mut importers = BTreeMap::new();
        for (path, value) in importer_values {
            validate_importer_path(path)?;
            let object = as_object(value, &format!("importer {path:?}"))?;
            importers.insert(
                path.clone(),
                ImporterRecord {
                    dependencies: parse_dependency_table(
                        object.get("dependencies"),
                        &format!("importer {path:?}.dependencies"),
                    )?,
                    dev_dependencies: parse_dependency_table(
                        object.get("devDependencies"),
                        &format!("importer {path:?}.devDependencies"),
                    )?,
                    optional_dependencies: parse_dependency_table(
                        object.get("optionalDependencies"),
                        &format!("importer {path:?}.optionalDependencies"),
                    )?,
                    metadata: value.clone(),
                },
            );
        }
        let root_importer = importers.get(".").ok_or_else(|| {
            PackagingError::new(
                "ERR_OGMA_LOCKFILE_IMPORTER",
                "pnpm lockfile is missing root importer '.'",
            )
        })?;

        let mut packages = BTreeMap::new();
        for (id, value) in package_values {
            let identity = parse_package_identity(id)?;
            let object = as_object(value, &format!("package {id:?}"))?;
            let resolution = required(object, "resolution", &format!("package {id:?}"))?;
            let resolution_object = as_object(resolution, &format!("package {id:?}.resolution"))?;
            packages.insert(
                id.clone(),
                PackageRecord {
                    identity,
                    resolution: resolution.clone(),
                    metadata: value.clone(),
                    integrity: optional_string(
                        resolution_object.get("integrity"),
                        "resolution.integrity",
                    )?,
                    os: string_array(object.get("os"), &format!("package {id:?}.os"))?,
                    cpu: string_array(object.get("cpu"), &format!("package {id:?}.cpu"))?,
                    libc: string_array(object.get("libc"), &format!("package {id:?}.libc"))?,
                },
            );
        }

        let mut snapshots = BTreeMap::new();
        for (id, value) in snapshot_values {
            let identity = parse_package_identity(id)?;
            let object = as_object(value, &format!("snapshot {id:?}"))?;
            let has_package = packages.values().any(|package| {
                package.identity.name == identity.name
                    && package.identity.base_version == identity.base_version
            });
            if !has_package {
                return Err(PackagingError::new(
                    "ERR_OGMA_LOCKFILE_SNAPSHOT",
                    format!("snapshot {id:?} has no package resolution record"),
                ));
            }
            snapshots.insert(
                id.clone(),
                SnapshotRecord {
                    dependencies: parse_version_table(
                        object.get("dependencies"),
                        &format!("snapshot {id:?}.dependencies"),
                    )?,
                    optional_dependencies: parse_version_table(
                        object.get("optionalDependencies"),
                        &format!("snapshot {id:?}.optionalDependencies"),
                    )?,
                    optional: match object.get("optional") {
                        None => false,
                        Some(Value::Bool(optional)) => *optional,
                        Some(_) => {
                            return Err(PackagingError::new(
                                "ERR_OGMA_LOCKFILE_SNAPSHOT",
                                format!("snapshot {id:?}.optional must be a boolean"),
                            ));
                        }
                    },
                    metadata: value.clone(),
                },
            );
        }

        let pnpm_version = if let Some(boot) = boot_document {
            let boot_root = as_object(boot, "pnpm boot document")?;
            let boot_importers = as_object(
                required(boot_root, "importers", "pnpm boot document")?,
                "boot importers",
            )?;
            let boot_root_importer = as_object(
                required(boot_importers, ".", "boot importers")?,
                "boot root importer",
            )?;
            lockfile_pnpm_version(&ImporterRecord {
                dependencies: BTreeMap::new(),
                dev_dependencies: BTreeMap::new(),
                optional_dependencies: BTreeMap::new(),
                metadata: Value::Object(boot_root_importer.clone()),
            })?
        } else {
            lockfile_pnpm_version(root_importer)?
        };
        Ok(Self {
            lockfile_sha256: sha256_hex(source.as_bytes()),
            pnpm_boot_document_sha256,
            pnpm_version,
            importers,
            packages,
            snapshots,
        })
    }

    /// Returns SHA-256 over the exact lockfile bytes supplied to parse.
    #[must_use]
    pub fn lockfile_sha256(&self) -> &str {
        &self.lockfile_sha256
    }

    /// Returns the pnpm version embedded in the root importer, if present.
    #[must_use]
    pub fn pnpm_version(&self) -> &str {
        &self.pnpm_version
    }

    /// Produces a deterministic target-specific graph from the selected importer.
    ///
    /// package.json must pin pnpm 12.18.0. Workspace/link/file/git/URL/npm-alias
    /// protocols and ambiguous peer-context matches fail closed rather than
    /// being guessed. devDependencies are opt-in.
    pub fn build_plan(
        &self,
        package_json: &str,
        options: &PnpmPlanOptions,
    ) -> Result<PnpmBuildPlan, PackagingError> {
        let application = parse_application_manifest(package_json)?;
        let pnpm_version = application
            .package_manager
            .strip_prefix("pnpm@")
            .expect("application package manager was validated")
            .split_once('+')
            .map_or_else(
                || {
                    application
                        .package_manager
                        .strip_prefix("pnpm@")
                        .expect("validated prefix")
                },
                |(version, _)| version,
            )
            .to_owned();
        if !self.pnpm_version.is_empty() && self.pnpm_version != pnpm_version {
            return Err(PackagingError::new(
                "ERR_OGMA_PACKAGE_MANAGER_DRIFT",
                format!(
                    "package.json pins pnpm {pnpm_version}, lockfile records {}",
                    self.pnpm_version
                ),
            ));
        }
        let importer_path = normalize_importer_path(&options.importer)?;
        let importer = self.importers.get(&importer_path).ok_or_else(|| {
            PackagingError::new(
                "ERR_OGMA_LOCKFILE_IMPORTER",
                format!("importer {importer_path:?} is absent from lockfile"),
            )
        })?;
        validate_importer_pnpm_version(importer, &pnpm_version)?;
        validate_importer_dependencies(importer, &application)?;
        let target = TargetPlatform::parse(&options.target_triple)?;

        let mut roots = Vec::new();
        let mut edges = Vec::new();
        let mut excluded = Vec::new();
        let mut queue = VecDeque::new();
        let mut categories = vec![
            (PnpmDependencyKind::Dependencies, &importer.dependencies),
            (
                PnpmDependencyKind::OptionalDependencies,
                &importer.optional_dependencies,
            ),
        ];
        if options.include_dev_dependencies {
            categories.push((
                PnpmDependencyKind::DevDependencies,
                &importer.dev_dependencies,
            ));
        }

        for (kind, dependencies) in categories {
            for (name, dependency) in dependencies {
                let package_id = match self.resolve_snapshot(name, &dependency.version) {
                    Ok(id) => id,
                    Err(error) if kind == PnpmDependencyKind::OptionalDependencies => {
                        excluded.push(excluded_optional(
                            None,
                            Some(&importer_path),
                            name,
                            Some(&dependency.version),
                            error.to_string(),
                        ));
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if !package_matches_target(self.package_record_for_snapshot(&package_id)?, &target)?
                {
                    if kind == PnpmDependencyKind::OptionalDependencies {
                        excluded.push(excluded_optional(
                            None,
                            Some(&importer_path),
                            name,
                            Some(&dependency.version),
                            format!(
                                "package is incompatible with target {}",
                                options.target_triple
                            ),
                        ));
                        continue;
                    }
                    return Err(platform_error(&package_id, &options.target_triple));
                }

                roots.push(PnpmRootDependency {
                    name: name.clone(),
                    kind,
                    specifier: dependency.specifier.clone(),
                    resolved_version: dependency.version.clone(),
                    package_id: package_id.clone(),
                });
                edges.push(PnpmDependencyEdge {
                    from_package_id: None,
                    from_importer: Some(importer_path.clone()),
                    dependency_name: name.clone(),
                    kind,
                    specifier: dependency.specifier.clone(),
                    resolved_version: dependency.version.clone(),
                    to_package_id: package_id.clone(),
                });
                queue.push_back(package_id);
            }
        }

        let mut visited = BTreeSet::new();
        while let Some(package_id) = queue.pop_front() {
            if !visited.insert(package_id.clone()) {
                continue;
            }
            if visited.len() > MAX_PACKAGES {
                return Err(PackagingError::new(
                    "ERR_OGMA_LOCKFILE_GRAPH_TOO_LARGE",
                    "resolved graph exceeds package limit",
                ));
            }
            let snapshot = self.snapshots.get(&package_id).ok_or_else(|| {
                PackagingError::new(
                    "ERR_OGMA_LOCKFILE_SNAPSHOT",
                    format!("resolved package {package_id:?} has no snapshot"),
                )
            })?;
            let mut dependencies = snapshot
                .dependencies
                .iter()
                .map(|(name, version)| (name, version, PnpmDependencyKind::Dependencies))
                .chain(
                    snapshot
                        .optional_dependencies
                        .iter()
                        .map(|(name, version)| {
                            (name, version, PnpmDependencyKind::OptionalDependencies)
                        }),
                )
                .collect::<Vec<_>>();
            dependencies.sort_by(|a, b| {
                a.0.cmp(b.0)
                    .then_with(|| a.2.cmp(&b.2))
                    .then_with(|| a.1.cmp(b.1))
            });

            for (name, version, kind) in dependencies {
                let dependency_id = match self.resolve_snapshot(name, version) {
                    Ok(id) => id,
                    Err(error) if kind == PnpmDependencyKind::OptionalDependencies => {
                        excluded.push(excluded_optional(
                            Some(&package_id),
                            None,
                            name,
                            Some(version),
                            error.to_string(),
                        ));
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let dependency_snapshot = self.snapshots.get(&dependency_id).ok_or_else(|| {
                    PackagingError::new(
                        "ERR_OGMA_LOCKFILE_SNAPSHOT",
                        format!("resolved dependency {dependency_id:?} has no snapshot"),
                    )
                })?;
                let dependency_is_optional = kind == PnpmDependencyKind::OptionalDependencies
                    || dependency_snapshot.optional;
                if !package_matches_target(
                    self.package_record_for_snapshot(&dependency_id)?,
                    &target,
                )? {
                    if dependency_is_optional {
                        excluded.push(excluded_optional(
                            Some(&package_id),
                            None,
                            name,
                            Some(version),
                            format!(
                                "package is incompatible with target {}",
                                options.target_triple
                            ),
                        ));
                        continue;
                    }
                    return Err(platform_error(&dependency_id, &options.target_triple));
                }
                edges.push(PnpmDependencyEdge {
                    from_package_id: Some(package_id.clone()),
                    from_importer: None,
                    dependency_name: name.clone(),
                    kind: if dependency_is_optional {
                        PnpmDependencyKind::OptionalDependencies
                    } else {
                        kind
                    },
                    specifier: version.clone(),
                    resolved_version: version.clone(),
                    to_package_id: dependency_id.clone(),
                });
                queue.push_back(dependency_id);
                if edges.len() > MAX_EDGES {
                    return Err(PackagingError::new(
                        "ERR_OGMA_LOCKFILE_GRAPH_TOO_LARGE",
                        "resolved graph exceeds edge limit",
                    ));
                }
            }
        }

        let packages = visited
            .iter()
            .map(|id| self.package_node(id))
            .collect::<Result<Vec<_>, _>>()?;
        roots.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.package_id.cmp(&b.package_id))
        });
        edges.sort_by(|a, b| {
            a.from_package_id
                .cmp(&b.from_package_id)
                .then_with(|| a.from_importer.cmp(&b.from_importer))
                .then_with(|| a.dependency_name.cmp(&b.dependency_name))
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.to_package_id.cmp(&b.to_package_id))
        });
        excluded.sort_by(|a, b| {
            a.from_package_id
                .cmp(&b.from_package_id)
                .then_with(|| a.from_importer.cmp(&b.from_importer))
                .then_with(|| a.dependency_name.cmp(&b.dependency_name))
                .then_with(|| a.reason.cmp(&b.reason))
        });

        Ok(PnpmBuildPlan {
            application,
            format: "ogma.pnpm-build-plan".to_owned(),
            version: "1.0.0".to_owned(),
            pnpm_version: pnpm_version.clone(),
            pnpm_boot_document_sha256: self.pnpm_boot_document_sha256.clone(),
            lockfile_sha256: self.lockfile_sha256.clone(),
            lockfile_version: LOCKFILE_VERSION.to_owned(),
            importer: importer_path,
            target_triple: options.target_triple.clone(),
            include_dev_dependencies: options.include_dev_dependencies,
            roots,
            packages,
            edges,
            excluded_optional_dependencies: excluded,
        })
    }

    fn resolve_snapshot(&self, name: &str, version: &str) -> Result<String, PackagingError> {
        for protocol in [
            "link:",
            "workspace:",
            "file:",
            "portal:",
            "git+",
            "https:",
            "http:",
            "npm:",
        ] {
            if version.starts_with(protocol) {
                return Err(PackagingError::new(
                    "ERR_OGMA_LOCKFILE_PROTOCOL",
                    format!("dependency {name:?} uses unsupported pnpm protocol {version:?}"),
                ));
            }
        }
        if version.is_empty() || version.contains('\\') || version.chars().any(char::is_whitespace)
        {
            return Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_DEPENDENCY",
                format!("invalid resolved version {version:?} for dependency {name:?}"),
            ));
        }
        // pnpm writes npm aliases as the resolved package identity rather
        // than as an "npm:" protocol. Preserve the importer edge name while
        // resolving the snapshot using the actual package identity.
        let peer_context_start = version.find('(').unwrap_or(version.len());
        let identity_prefix = &version[..peer_context_start];
        let exact = if identity_prefix.contains('@') {
            version.to_owned()
        } else {
            format!("{name}@{version}")
        };
        if self.snapshots.contains_key(&exact) {
            return Ok(exact);
        }
        let requested = parse_package_identity(&exact)?;
        let candidates = self
            .snapshots
            .keys()
            .filter_map(|candidate| {
                let identity = parse_package_identity(candidate).ok()?;
                (identity.name == requested.name
                    && (identity.version == requested.version
                        || identity.base_version == requested.base_version))
                    .then_some(candidate.clone())
            })
            .collect::<Vec<_>>();
        match candidates.as_slice() {
            [candidate] => Ok(candidate.clone()),
            [] => Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_DEPENDENCY_MISSING",
                format!("dependency {name}@{version} has no pnpm snapshot"),
            )),
            _ => Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_PEER_CONTEXT_AMBIGUOUS",
                format!(
                    "dependency {name}@{version} matches multiple peer contexts: {}",
                    candidates.join(", ")
                ),
            )),
        }
    }

    fn package_record_for_snapshot(
        &self,
        snapshot_id: &str,
    ) -> Result<&PackageRecord, PackagingError> {
        if let Some(package) = self.packages.get(snapshot_id) {
            return Ok(package);
        }
        let identity = parse_package_identity(snapshot_id)?;
        let candidates = self
            .packages
            .values()
            .filter(|package| {
                package.identity.name == identity.name
                    && package.identity.base_version == identity.base_version
            })
            .collect::<Vec<_>>();
        match candidates.as_slice() {
            [package] => Ok(*package),
            [] => Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_PACKAGE_MISSING",
                format!("snapshot {snapshot_id:?} has no package metadata"),
            )),
            _ => Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_PEER_CONTEXT_AMBIGUOUS",
                format!("snapshot {snapshot_id:?} matches multiple package metadata records"),
            )),
        }
    }

    fn package_node(&self, id: &str) -> Result<PnpmPackageNode, PackagingError> {
        let package = self.package_record_for_snapshot(id)?;
        let snapshot = self.snapshots.get(id).ok_or_else(|| {
            PackagingError::new(
                "ERR_OGMA_LOCKFILE_SNAPSHOT",
                format!("package {id:?} has no snapshot"),
            )
        })?;
        Ok(PnpmPackageNode {
            id: id.to_owned(),
            name: package.identity.name.clone(),
            version: package.identity.base_version.clone(),
            integrity: package.integrity.clone(),
            resolution: package.resolution.clone(),
            package_metadata: package.metadata.clone(),
            snapshot_metadata: snapshot.metadata.clone(),
        })
    }
}

fn excluded_optional(
    from_package: Option<&str>,
    from_importer: Option<&str>,
    name: &str,
    version: Option<&str>,
    reason: String,
) -> PnpmExcludedOptionalDependency {
    PnpmExcludedOptionalDependency {
        from_package_id: from_package.map(str::to_owned),
        from_importer: from_importer.map(str::to_owned),
        dependency_name: name.to_owned(),
        resolved_version: version.map(str::to_owned),
        reason,
    }
}

#[cfg(feature = "pnpm-lockfile")]
fn validate_document_version(
    document: &Map<String, Value>,
    name: &str,
) -> Result<String, PackagingError> {
    let version = scalar_string(
        required(document, "lockfileVersion", name)?,
        &format!("{name}.lockfileVersion"),
    )?;
    if version != LOCKFILE_VERSION {
        return Err(PackagingError::new(
            "ERR_OGMA_LOCKFILE_VERSION",
            format!(
                "{name} uses unsupported lockfileVersion {version:?}; expected {LOCKFILE_VERSION:?}"
            ),
        ));
    }
    Ok(version)
}

fn parse_application_manifest(source: &str) -> Result<PnpmApplicationManifest, PackagingError> {
    let manifest = ogma_bytecode::parse_json_strict(source.as_bytes()).map_err(|error| {
        PackagingError::new(
            "ERR_OGMA_PACKAGE_JSON",
            format!("cannot parse strict package.json: {error}"),
        )
    })?;
    let object = as_object(&manifest, "package.json")?;

    let name = scalar_string(
        required(object, "name", "package.json")?,
        "package.json.name",
    )?;
    validate_package_name(&name)?;
    let version = scalar_string(
        required(object, "version", "package.json")?,
        "package.json.version",
    )?;
    if version.is_empty()
        || version.contains('/')
        || version.contains('\\')
        || version.chars().any(char::is_whitespace)
    {
        return Err(PackagingError::new(
            "ERR_OGMA_PACKAGE_JSON",
            "package.json.version must be a non-empty version token",
        ));
    }

    let manager = scalar_string(
        required(object, "packageManager", "package.json")?,
        "package.json.packageManager",
    )?;
    let Some(pinned_version) = manager.strip_prefix("pnpm@") else {
        return Err(PackagingError::new(
            "ERR_OGMA_PACKAGE_MANAGER",
            format!("packageManager must pin pnpm@{PNPM_VERSION}; found {manager:?}"),
        ));
    };
    let pinned_version = pinned_version
        .split_once('+')
        .map_or(pinned_version, |(version, _)| version);
    if pinned_version != PNPM_VERSION {
        return Err(PackagingError::new(
            "ERR_OGMA_PACKAGE_MANAGER_VERSION",
            format!("unsupported pnpm version {pinned_version:?}; expected {PNPM_VERSION}"),
        ));
    }

    let package_type = optional_string(object.get("type"), "package.json.type")?
        .unwrap_or_else(|| "commonjs".to_owned());
    if !matches!(package_type.as_str(), "commonjs" | "module") {
        return Err(PackagingError::new(
            "ERR_OGMA_PACKAGE_JSON",
            format!("package.json.type must be commonjs or module; found {package_type:?}"),
        ));
    }
    let main = optional_string(object.get("main"), "package.json.main")?;
    let exports = object.get("exports").cloned();
    if let Some(exports) = &exports
        && !matches!(exports, Value::String(_) | Value::Object(_) | Value::Null)
    {
        return Err(PackagingError::new(
            "ERR_OGMA_PACKAGE_EXPORTS",
            "package.json.exports must be a string, object or null",
        ));
    }
    let imports = object.get("imports").cloned();
    if let Some(imports) = &imports
        && !imports.is_object()
    {
        return Err(PackagingError::new(
            "ERR_OGMA_PACKAGE_IMPORTS",
            "package.json.imports must be an object",
        ));
    }

    let dependencies = parse_manifest_dependency_table(object.get("dependencies"), "dependencies")?;
    let optional_dependencies = parse_manifest_dependency_table(
        object.get("optionalDependencies"),
        "optionalDependencies",
    )?;
    let dev_dependencies =
        parse_manifest_dependency_table(object.get("devDependencies"), "devDependencies")?;
    let lifecycle_scripts = parse_manifest_dependency_table(object.get("scripts"), "scripts")?;

    Ok(PnpmApplicationManifest {
        name,
        version,
        package_manager: manager,
        package_type,
        main,
        exports,
        imports,
        dependencies,
        optional_dependencies,
        dev_dependencies,
        lifecycle_scripts,
    })
}

fn parse_manifest_dependency_table(
    value: Option<&Value>,
    field: &str,
) -> Result<BTreeMap<String, String>, PackagingError> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let object = as_object(value, &format!("package.json.{field}"))?;
    let mut result = BTreeMap::new();
    for (name, value) in object {
        if field != "scripts" {
            validate_package_name(name)?;
        }
        let specifier = scalar_string(value, &format!("package.json.{field}.{name}"))?;
        if specifier.is_empty() {
            return Err(PackagingError::new(
                "ERR_OGMA_PACKAGE_JSON",
                format!("package.json.{field}.{name} cannot be empty"),
            ));
        }
        result.insert(name.clone(), specifier);
    }
    Ok(result)
}

fn validate_importer_dependencies(
    importer: &ImporterRecord,
    manifest: &PnpmApplicationManifest,
) -> Result<(), PackagingError> {
    for (field, expected, recorded) in [
        (
            "dependencies",
            &manifest.dependencies,
            &importer.dependencies,
        ),
        (
            "optionalDependencies",
            &manifest.optional_dependencies,
            &importer.optional_dependencies,
        ),
        (
            "devDependencies",
            &manifest.dev_dependencies,
            &importer.dev_dependencies,
        ),
    ] {
        let actual = recorded
            .iter()
            .map(|(name, dependency)| (name.clone(), dependency.specifier.clone()))
            .collect::<BTreeMap<_, _>>();
        if expected != &actual {
            let missing_or_changed = expected
                .iter()
                .filter(|(name, specifier)| actual.get(*name) != Some(*specifier))
                .map(|(name, specifier)| format!("{name}@{specifier}"))
                .collect::<Vec<_>>();
            let extra = actual
                .iter()
                .filter(|(name, specifier)| expected.get(*name) != Some(*specifier))
                .map(|(name, specifier)| format!("{name}@{specifier}"))
                .collect::<Vec<_>>();
            return Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_IMPORTER_DRIFT",
                format!(
                    "package.json {field} differs from pnpm importer: missing/changed [{}], unexpected [{}]",
                    missing_or_changed.join(", "),
                    extra.join(", "),
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "pnpm-lockfile")]
fn lockfile_pnpm_version(root: &ImporterRecord) -> Result<String, PackagingError> {
    let Some(value) = root.metadata.get("packageManagerDependencies") else {
        return Ok(String::new());
    };
    let object = as_object(value, "importers['.'].packageManagerDependencies")?;
    let Some(pnpm) = object.get("pnpm") else {
        return Ok(String::new());
    };
    let pnpm = as_object(pnpm, "importers['.'].packageManagerDependencies.pnpm")?;
    optional_scalar_string(pnpm.get("version"), "pnpm package manager version")?.ok_or_else(|| {
        PackagingError::new(
            "ERR_OGMA_PACKAGE_MANAGER_DRIFT",
            "lockfile pnpm entry has no resolved version",
        )
    })
}

fn validate_importer_pnpm_version(
    importer: &ImporterRecord,
    expected: &str,
) -> Result<(), PackagingError> {
    let Some(value) = importer.metadata.get("packageManagerDependencies") else {
        return Ok(());
    };
    let object = as_object(value, "importer.packageManagerDependencies")?;
    if let Some(pnpm) = object.get("pnpm") {
        let pnpm = as_object(pnpm, "importer.packageManagerDependencies.pnpm")?;
        let version =
            optional_scalar_string(pnpm.get("version"), "pnpm version")?.ok_or_else(|| {
                PackagingError::new(
                    "ERR_OGMA_PACKAGE_MANAGER_DRIFT",
                    "lockfile pnpm entry has no version",
                )
            })?;
        if version != expected {
            return Err(PackagingError::new(
                "ERR_OGMA_PACKAGE_MANAGER_DRIFT",
                format!("lockfile records pnpm {version}, package.json pins {expected}"),
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "pnpm-lockfile")]
fn parse_dependency_table(
    value: Option<&Value>,
    field: &str,
) -> Result<BTreeMap<String, DependencySpec>, PackagingError> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let object = as_object(value, field)?;
    let mut result = BTreeMap::new();
    for (name, value) in object {
        validate_package_name(name)?;
        let entry = as_object(value, &format!("{field}.{name}"))?;
        let specifier = scalar_string(required(entry, "specifier", field)?, field)?;
        let version = scalar_string(required(entry, "version", field)?, field)?;
        if specifier.is_empty() || version.is_empty() {
            return Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_DEPENDENCY",
                format!("{field}.{name} has an empty specifier or resolution"),
            ));
        }
        result.insert(name.clone(), DependencySpec { specifier, version });
    }
    Ok(result)
}

#[cfg(feature = "pnpm-lockfile")]
fn parse_version_table(
    value: Option<&Value>,
    field: &str,
) -> Result<BTreeMap<String, String>, PackagingError> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let object = as_object(value, field)?;
    let mut result = BTreeMap::new();
    for (name, value) in object {
        validate_package_name(name)?;
        let version = scalar_string(value, &format!("{field}.{name}"))?;
        if version.is_empty() {
            return Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_DEPENDENCY",
                format!("{field}.{name} has an empty resolution"),
            ));
        }
        result.insert(name.clone(), version);
    }
    Ok(result)
}

fn parse_package_identity(id: &str) -> Result<PnpmPackageIdentity, PackagingError> {
    let start = if id.starts_with('@') {
        id.find('/').map_or(usize::MAX, |slash| slash + 1)
    } else {
        0
    };
    if start == usize::MAX {
        return Err(invalid_package_key(id));
    }
    let Some(relative_at) = id[start..].find('@') else {
        return Err(invalid_package_key(id));
    };
    let delimiter = start + relative_at;
    let name = &id[..delimiter];
    let version = &id[delimiter + 1..];
    let base_version = version.split_once('(').map_or(version, |(base, _)| base);
    validate_package_name(name)?;
    if version.is_empty()
        || base_version.is_empty()
        || version.contains('/')
        || version.contains('\\')
        || version.chars().any(char::is_whitespace)
    {
        return Err(invalid_package_key(id));
    }
    Ok(PnpmPackageIdentity {
        name: name.to_owned(),
        version: version.to_owned(),
        base_version: base_version.to_owned(),
    })
}

fn invalid_package_key(id: &str) -> PackagingError {
    PackagingError::new(
        "ERR_OGMA_LOCKFILE_PACKAGE_KEY",
        format!("invalid pnpm package/snapshot key {id:?}"),
    )
}

fn package_matches_target(
    package: &PackageRecord,
    target: &TargetPlatform,
) -> Result<bool, PackagingError> {
    if !axis_matches(&package.os, &target.os, "os")?
        || !axis_matches(&package.cpu, &target.cpu, "cpu")?
    {
        return Ok(false);
    }
    if package.libc.is_empty() {
        return Ok(true);
    }
    let Some(libc) = target.libc.as_deref() else {
        return Err(PackagingError::new(
            "ERR_OGMA_TARGET_LIBC_UNKNOWN",
            format!(
                "package {} declares libc constraints but the target libc is unknown",
                package.identity.name
            ),
        ));
    };
    axis_matches(&package.libc, libc, "libc")
}

fn axis_matches(constraints: &[String], actual: &str, axis: &str) -> Result<bool, PackagingError> {
    if constraints.is_empty() {
        return Ok(true);
    }
    let mut has_allowlist = false;
    let mut allowed = false;
    for constraint in constraints {
        let (negated, value) = constraint
            .strip_prefix('!')
            .map_or((false, constraint.as_str()), |v| (true, v));
        if value.is_empty() {
            return Err(PackagingError::new(
                "ERR_OGMA_LOCKFILE_PLATFORM",
                format!("empty {axis} platform constraint"),
            ));
        }
        if negated && value == actual {
            return Ok(false);
        }
        if !negated {
            has_allowlist = true;
            allowed |= value == actual;
        }
    }
    Ok(!has_allowlist || allowed)
}

fn platform_error(package: &str, target: &str) -> PackagingError {
    PackagingError::new(
        "ERR_OGMA_PACKAGE_PLATFORM",
        format!("required package {package:?} is incompatible with target {target:?}"),
    )
}

impl TargetPlatform {
    fn parse(triple: &str) -> Result<Self, PackagingError> {
        if triple.is_empty() || triple.chars().any(char::is_whitespace) {
            return Err(PackagingError::new(
                "ERR_OGMA_TARGET",
                "target triple must be a non-empty token",
            ));
        }
        let parts = triple.split('-').collect::<Vec<_>>();
        if parts.len() < 3 {
            return Err(PackagingError::new(
                "ERR_OGMA_TARGET",
                format!("unrecognized target triple {triple:?}"),
            ));
        }
        let cpu = match parts[0] {
            "x86_64" => "x64",
            "i686" | "i586" | "i386" => "ia32",
            "aarch64" | "arm64" => "arm64",
            "arm" | "armv7" | "armv7l" => "arm",
            "powerpc64" | "powerpc64le" => "ppc64",
            "s390x" => "s390x",
            "riscv64" => "riscv64",
            other => {
                return Err(PackagingError::new(
                    "ERR_OGMA_TARGET",
                    format!("target CPU {other:?} has no pnpm mapping"),
                ));
            }
        };
        let os = if triple.contains("windows") {
            "win32"
        } else if triple.contains("darwin") || triple.contains("apple") {
            "darwin"
        } else if triple.contains("android") {
            "android"
        } else if triple.contains("linux") {
            "linux"
        } else if triple.contains("freebsd") {
            "freebsd"
        } else if triple.contains("openbsd") {
            "openbsd"
        } else if triple.contains("netbsd") {
            "netbsd"
        } else if triple.contains("illumos") {
            "illumos"
        } else {
            return Err(PackagingError::new(
                "ERR_OGMA_TARGET",
                format!("target OS in {triple:?} has no pnpm mapping"),
            ));
        };
        let libc = if os == "linux" {
            if triple.contains("musl") {
                Some("musl".to_owned())
            } else if triple.contains("gnu") {
                Some("glibc".to_owned())
            } else {
                None
            }
        } else {
            None
        };
        Ok(Self {
            os: os.to_owned(),
            cpu: cpu.to_owned(),
            libc,
        })
    }
}

fn validate_importer_path(path: &str) -> Result<(), PackagingError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\\')
        || (path != "." && path.split('/').any(|part| part == "." || part == ".."))
        || path.chars().any(char::is_control)
    {
        return Err(PackagingError::new(
            "ERR_OGMA_LOCKFILE_IMPORTER",
            format!("invalid importer path {path:?}"),
        ));
    }
    Ok(())
}

fn normalize_importer_path(path: &str) -> Result<String, PackagingError> {
    if path == "." {
        return Ok(".".to_owned());
    }
    let path = path.trim_matches('/');
    validate_importer_path(path)?;
    Ok(path.to_owned())
}

fn validate_package_name(name: &str) -> Result<(), PackagingError> {
    let (scope, package) = if let Some(scoped) = name.strip_prefix('@') {
        let Some((scope, package)) = scoped.split_once('/') else {
            return Err(PackagingError::new(
                "ERR_OGMA_PACKAGE_NAME",
                format!("invalid scoped npm package name {name:?}"),
            ));
        };
        if scope.is_empty() {
            return Err(PackagingError::new(
                "ERR_OGMA_PACKAGE_NAME",
                format!("invalid scoped npm package name {name:?}"),
            ));
        }
        (Some(scope), package)
    } else {
        (None, name)
    };
    let valid = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._~-".contains(&byte)
            })
    };
    if !valid(package) || scope.is_some_and(|scope| !valid(scope)) {
        return Err(PackagingError::new(
            "ERR_OGMA_PACKAGE_NAME",
            format!("invalid npm package name {name:?}"),
        ));
    }
    Ok(())
}

fn as_object<'a>(value: &'a Value, field: &str) -> Result<&'a Map<String, Value>, PackagingError> {
    value.as_object().ok_or_else(|| {
        PackagingError::new(
            "ERR_OGMA_LOCKFILE_SHAPE",
            format!("{field} must be a YAML mapping"),
        )
    })
}

fn required<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    field: &str,
) -> Result<&'a Value, PackagingError> {
    object.get(key).ok_or_else(|| {
        PackagingError::new(
            "ERR_OGMA_LOCKFILE_FIELD",
            format!("{field} is missing required field {key:?}"),
        )
    })
}

fn scalar_string(value: &Value, field: &str) -> Result<String, PackagingError> {
    match value {
        Value::String(value) => Ok(value.clone()),
        Value::Number(value) => Ok(value.to_string()),
        _ => Err(PackagingError::new(
            "ERR_OGMA_LOCKFILE_FIELD",
            format!("{field} must be a string/scalar value"),
        )),
    }
}

fn optional_scalar_string(
    value: Option<&Value>,
    field: &str,
) -> Result<Option<String>, PackagingError> {
    value.map(|value| scalar_string(value, field)).transpose()
}

fn optional_string(value: Option<&Value>, field: &str) -> Result<Option<String>, PackagingError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(PackagingError::new(
            "ERR_OGMA_LOCKFILE_FIELD",
            format!("{field} must be a string"),
        )),
    }
}

#[cfg(feature = "pnpm-lockfile")]
fn string_array(value: Option<&Value>, field: &str) -> Result<Vec<String>, PackagingError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let array = value.as_array().ok_or_else(|| {
        PackagingError::new(
            "ERR_OGMA_LOCKFILE_FIELD",
            format!("{field} must be an array of strings"),
        )
    })?;
    let mut values = array
        .iter()
        .map(|value| scalar_string(value, field))
        .collect::<Result<Vec<_>, _>>()?;
    values.sort();
    values.dedup();
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCKFILE: &str = r#"
lockfileVersion: '9.0'
settings:
  autoInstallPeers: true
importers:
  .:
    dependencies:
      debug:
        specifier: 4.4.3
        version: 4.4.3
      strip-ansi:
        specifier: ^7.1.0
        version: 7.1.0
    devDependencies:
      build-helper:
        specifier: 2.0.0
        version: 2.0.0
    optionalDependencies:
      native-addon:
        specifier: 1.0.0
        version: 1.0.0
packages:
  debug@4.4.3:
    resolution:
      integrity: sha512-debug
    engines:
      node: '>=6'
  strip-ansi@7.1.0:
    resolution:
      integrity: sha512-strip
  ansi-regex@6.2.2:
    resolution:
      integrity: sha512-ansi
  ms@2.1.3:
    resolution:
      integrity: sha512-ms
  build-helper@2.0.0:
    resolution:
      integrity: sha512-build
  native-addon@1.0.0:
    resolution:
      integrity: sha512-native
    os: [darwin]
    cpu: [arm64]
snapshots:
  debug@4.4.3:
    dependencies:
      ms: 2.1.3
  strip-ansi@7.1.0:
    dependencies:
      ansi-regex: 6.2.2
  ansi-regex@6.2.2: {}
  ms@2.1.3: {}
  build-helper@2.0.0: {}
  native-addon@1.0.0: {}
"#;

    const PACKAGE_JSON: &str = r##"{
  "name": "ogma-packaging-fixture",
  "version": "1.0.0",
  "private": true,
  "packageManager": "pnpm@12.18.0",
  "type": "module",
  "exports": {
    ".": {
      "import": "./index.mjs",
      "require": "./index.cjs"
    }
  },
  "imports": {
    "#internal": "./src/internal.js"
  },
  "dependencies": {
    "debug": "4.4.3",
    "strip-ansi": "^7.1.0"
  },
  "devDependencies": {
    "build-helper": "2.0.0"
  },
  "optionalDependencies": {
    "native-addon": "1.0.0"
  },
  "scripts": {
    "postinstall": "node scripts/postinstall.js"
  }
}"##;

    #[test]
    fn creates_deterministic_transitive_plan_and_preserves_integrity() {
        let lock = PnpmLockfile::parse(LOCKFILE).expect("parse lockfile");
        let options = PnpmPlanOptions::release("x86_64-unknown-linux-gnu");
        let plan = lock.build_plan(PACKAGE_JSON, &options).expect("build plan");
        assert_eq!(plan.lockfile_version, LOCKFILE_VERSION);
        assert_eq!(plan.pnpm_version, SUPPORTED_PNPM_VERSION);
        assert_eq!(plan.application.package_type, "module");
        assert_eq!(
            plan.application
                .exports
                .as_ref()
                .and_then(|value| value.get("."))
                .and_then(|value| value.get("import"))
                .and_then(Value::as_str),
            Some("./index.mjs")
        );
        assert_eq!(
            plan.application
                .lifecycle_scripts
                .get("postinstall")
                .map(String::as_str),
            Some("node scripts/postinstall.js")
        );
        assert_eq!(plan.roots.len(), 2);
        assert_eq!(plan.packages.len(), 4);
        assert_eq!(plan.edges.len(), 4);
        assert!(
            plan.packages
                .iter()
                .any(|node| node.integrity.as_deref() == Some("sha512-debug"))
        );
        assert!(plan.edges.iter().any(|edge| edge.dependency_name == "ms"
            && edge.from_package_id.as_deref() == Some("debug@4.4.3")));
        assert_eq!(plan.excluded_optional_dependencies.len(), 1);

        let repeated = PnpmLockfile::parse(LOCKFILE)
            .expect("parse again")
            .build_plan(PACKAGE_JSON, &options)
            .expect("build again");
        assert_eq!(plan, repeated);
        assert_eq!(
            serde_json::to_vec(&plan).expect("serialize"),
            serde_json::to_vec(&repeated).expect("serialize")
        );
    }

    #[test]
    fn rejects_duplicate_yaml_mapping_keys_in_pnpm_lockfiles() {
        let duplicate = LOCKFILE.replace(
            "lockfileVersion: '9.0'",
            "lockfileVersion: '9.0'\nlockfileVersion: '9.0'",
        );
        let error =
            PnpmLockfile::parse(&duplicate).expect_err("duplicate YAML keys must fail closed");
        assert_eq!(error.code, "ERR_OGMA_LOCKFILE_YAML");
        assert!(error.message.contains("duplicate YAML mapping key"));
    }

    #[test]
    fn rejects_duplicate_nested_yaml_mapping_keys_in_pnpm_lockfiles() {
        let duplicate = LOCKFILE.replace(
            "      debug:\n        specifier: 4.4.3\n        version: 4.4.3",
            "      debug:\n        specifier: 4.4.3\n        version: 4.4.3\n      debug:\n        specifier: 4.4.3\n        version: 4.4.3",
        );
        let error = PnpmLockfile::parse(&duplicate)
            .expect_err("nested duplicate YAML keys must fail closed");
        assert_eq!(error.code, "ERR_OGMA_LOCKFILE_YAML");
        assert!(error.message.contains("duplicate YAML mapping key"));
    }

    #[test]
    fn rejects_excessively_nested_pnpm_yaml() {
        let mut nested = String::from("lockfileVersion: '9.0'\n");
        for depth in 0..=MAX_YAML_NESTING {
            nested.push_str(&format!("{}level-{depth}:\n", " ".repeat(depth * 2)));
        }
        nested.push_str(&format!(
            "{}value: leaf\n",
            " ".repeat((MAX_YAML_NESTING + 1) * 2)
        ));
        let error =
            PnpmLockfile::parse(&nested).expect_err("excessive YAML nesting must fail closed");
        assert_eq!(error.code, "ERR_OGMA_LOCKFILE_YAML");
        assert!(error.message.contains("nesting exceeds"));
    }

    #[test]
    fn rejects_duplicate_package_json_keys_before_build_planning() {
        let duplicate = PACKAGE_JSON.replace(
            "\"type\": \"module\"",
            "\"type\": \"module\",\n  \"type\": \"commonjs\"",
        );
        let error = PnpmLockfile::parse(LOCKFILE)
            .expect("parse lockfile")
            .build_plan(
                &duplicate,
                &PnpmPlanOptions::release("x86_64-unknown-linux-gnu"),
            )
            .expect_err("duplicate package.json keys must fail closed");
        assert_eq!(error.code, "ERR_OGMA_PACKAGE_JSON");
        assert!(
            error.message.to_ascii_lowercase().contains("duplicate"),
            "unexpected diagnostic: {}",
            error.message
        );
    }

    #[test]
    fn development_dependencies_are_opt_in() {
        let lock = PnpmLockfile::parse(LOCKFILE).expect("parse lockfile");
        let mut options = PnpmPlanOptions::release("x86_64-unknown-linux-gnu");
        options.include_dev_dependencies = true;
        let plan = lock.build_plan(PACKAGE_JSON, &options).expect("plan");
        assert_eq!(plan.roots.len(), 3);
        assert!(plan.packages.iter().any(|node| node.name == "build-helper"));
    }

    #[test]
    fn rejects_manifest_lockfile_dependency_drift_and_invalid_resolution_metadata() {
        let lock = PnpmLockfile::parse(LOCKFILE).expect("parse lockfile");
        let drifted =
            PACKAGE_JSON.replace("\"strip-ansi\": \"^7.1.0\"", "\"strip-ansi\": \"^8.0.0\"");
        assert_eq!(
            lock.build_plan(
                &drifted,
                &PnpmPlanOptions::release("x86_64-unknown-linux-gnu"),
            )
            .expect_err("package manifest and lockfile specifiers differ")
            .code,
            "ERR_OGMA_LOCKFILE_IMPORTER_DRIFT"
        );

        let invalid_type = PACKAGE_JSON.replace("\"type\": \"module\"", "\"type\": \"universal\"");
        assert_eq!(
            lock.build_plan(
                &invalid_type,
                &PnpmPlanOptions::release("x86_64-unknown-linux-gnu"),
            )
            .expect_err("invalid package module type")
            .code,
            "ERR_OGMA_PACKAGE_JSON"
        );
    }

    #[test]
    fn rejects_unpinned_pnpm_and_unsupported_lockfile_versions() {
        let lock = PnpmLockfile::parse(LOCKFILE).expect("parse lockfile");
        let other = PACKAGE_JSON.replace("12.18.0", "12.19.0");
        assert_eq!(
            lock.build_plan(
                &other,
                &PnpmPlanOptions::release("x86_64-unknown-linux-gnu")
            )
            .expect_err("pnpm version")
            .code,
            "ERR_OGMA_PACKAGE_MANAGER_VERSION"
        );
        let old = LOCKFILE.replace("9.0", "8.0");
        assert_eq!(
            PnpmLockfile::parse(&old)
                .expect_err("lockfile version")
                .code,
            "ERR_OGMA_LOCKFILE_VERSION"
        );
    }

    #[test]
    fn rejects_missing_dependencies_and_unsupported_local_protocols() {
        let missing = LOCKFILE.replace("ms: 2.1.3", "ms: 2.9.9");
        assert_eq!(
            PnpmLockfile::parse(&missing)
                .expect("parse")
                .build_plan(
                    PACKAGE_JSON,
                    &PnpmPlanOptions::release("x86_64-unknown-linux-gnu")
                )
                .expect_err("missing snapshot")
                .code,
            "ERR_OGMA_LOCKFILE_DEPENDENCY_MISSING"
        );
        let local = LOCKFILE.replace("version: 4.4.3", "version: workspace:*");
        assert_eq!(
            PnpmLockfile::parse(&local)
                .expect("parse")
                .build_plan(
                    PACKAGE_JSON,
                    &PnpmPlanOptions::release("x86_64-unknown-linux-gnu")
                )
                .expect_err("local protocol")
                .code,
            "ERR_OGMA_LOCKFILE_PROTOCOL"
        );
    }

    #[test]
    fn excludes_target_incompatible_optional_dependencies_and_rejects_required_ones() {
        let required = LOCKFILE
            .replace(
                "      strip-ansi:\n        specifier: ^7.1.0\n        version: 7.1.0\n",
                "      strip-ansi:\n        specifier: ^7.1.0\n        version: 7.1.0\n      native-addon:\n        specifier: 1.0.0\n        version: 1.0.0\n",
            )
            .replace(
                "    optionalDependencies:\n      native-addon:\n        specifier: 1.0.0\n        version: 1.0.0\n",
                "",
            );
        let required_package_json = PACKAGE_JSON
            .replace(
                "\"strip-ansi\": \"^7.1.0\"",
                "\"strip-ansi\": \"^7.1.0\",\n    \"native-addon\": \"1.0.0\"",
            )
            .replace(
                "  \"optionalDependencies\": {\n    \"native-addon\": \"1.0.0\"\n  },\n",
                "",
            );
        assert_eq!(
            PnpmLockfile::parse(&required)
                .expect("parse")
                .build_plan(
                    &required_package_json,
                    &PnpmPlanOptions::release("x86_64-unknown-linux-gnu")
                )
                .expect_err("required package mismatch")
                .code,
            "ERR_OGMA_PACKAGE_PLATFORM"
        );
    }

    #[test]
    fn excludes_transitive_target_incompatible_snapshots_marked_optional() {
        let lockfile = LOCKFILE
            .replace(
                "  strip-ansi@7.1.0:\n    dependencies:\n      ansi-regex: 6.2.2",
                "  strip-ansi@7.1.0:\n    dependencies:\n      ansi-regex: 6.2.2\n      native-addon: 1.0.0",
            )
            .replace(
                "  native-addon@1.0.0: {}",
                "  native-addon@1.0.0:\n    optional: true",
            );
        let plan = PnpmLockfile::parse(&lockfile)
            .expect("optional snapshot lockfile")
            .build_plan(
                PACKAGE_JSON,
                &PnpmPlanOptions::release("x86_64-unknown-linux-gnu"),
            )
            .expect("optional incompatible transitive package is excluded");
        assert!(plan.excluded_optional_dependencies.iter().any(|item| {
            item.dependency_name == "native-addon"
                && item.from_package_id.as_deref() == Some("strip-ansi@7.1.0")
        }));
        assert!(!plan.packages.iter().any(|item| item.name == "native-addon"));
    }

    #[test]
    fn preserves_package_manager_integrity_suffix_without_changing_pinned_version() {
        let pinned = PACKAGE_JSON.replace("pnpm@12.18.0", "pnpm@12.18.0+sha512.ABC123");
        let plan = PnpmLockfile::parse(LOCKFILE)
            .expect("lockfile")
            .build_plan(
                &pinned,
                &PnpmPlanOptions::release("x86_64-unknown-linux-gnu"),
            )
            .expect("pinned package manager integrity suffix");
        assert_eq!(plan.pnpm_version, "12.18.0");
        assert_eq!(
            plan.application.package_manager,
            "pnpm@12.18.0+sha512.ABC123"
        );
    }

    #[test]
    fn resolves_scoped_npm_aliases_using_the_lockfile_package_identity() {
        let lockfile = LOCKFILE
            .replace(
                "        version: 4.4.3",
                "        version: '@scope/actual-debug@4.4.3'",
            )
            .replace("  debug@4.4.3:", "  '@scope/actual-debug@4.4.3':")
            .replace("  debug@4.4.3:", "  '@scope/actual-debug@4.4.3':");
        let lockfile = PnpmLockfile::parse(&lockfile).expect("aliased lockfile");
        let plan = lockfile
            .build_plan(
                PACKAGE_JSON,
                &PnpmPlanOptions::release("x86_64-unknown-linux-gnu"),
            )
            .expect("aliased dependency plan");
        let debug = plan
            .roots
            .iter()
            .find(|root| root.name == "debug")
            .expect("alias root");
        assert_eq!(debug.package_id, "@scope/actual-debug@4.4.3");
        assert!(
            plan.packages
                .iter()
                .any(|node| node.name == "@scope/actual-debug")
        );
    }

    #[test]
    fn parses_scoped_and_peer_context_qualified_identities() {
        let identity =
            parse_package_identity("@ogma/native-provider@2.1.0(peer@1.0.0)").expect("identity");
        assert_eq!(identity.name, "@ogma/native-provider");
        assert_eq!(identity.version, "2.1.0(peer@1.0.0)");
        assert_eq!(identity.base_version, "2.1.0");
    }

    #[test]
    fn applies_negative_platform_constraints() {
        let package = PackageRecord {
            identity: parse_package_identity("native-package@1.0.0").expect("identity"),
            resolution: serde_json::json!({"integrity":"sha512-fixture"}),
            metadata: Value::Null,
            integrity: None,
            os: vec!["!win32".to_owned()],
            cpu: vec!["x64".to_owned()],
            libc: Vec::new(),
        };
        assert!(
            package_matches_target(
                &package,
                &TargetPlatform::parse("x86_64-unknown-linux-gnu").expect("linux")
            )
            .expect("match")
        );
        assert!(
            !package_matches_target(
                &package,
                &TargetPlatform::parse("x86_64-pc-windows-msvc").expect("windows")
            )
            .expect("not match")
        );
    }
}

#[cfg(test)]
mod repository_fixture_tests {
    use super::*;

    const LOCKFILE: &str = include_str!("../../../tests/node-compat/pnpm-fixture/pnpm-lock.yaml");
    const PACKAGE_JSON: &str = include_str!("../../../tests/node-compat/pnpm-fixture/package.json");

    #[test]
    fn parses_the_repository_pinned_pnpm_12_18_lockfile() {
        let lockfile = PnpmLockfile::parse(LOCKFILE).expect("repository pnpm v9 lockfile");
        assert_eq!(lockfile.pnpm_version(), SUPPORTED_PNPM_VERSION);
        let plan = lockfile
            .build_plan(
                PACKAGE_JSON,
                &PnpmPlanOptions::release("x86_64-unknown-linux-gnu"),
            )
            .expect("pinned fixture plan");
        assert_eq!(plan.lockfile_version, "9.0");
        assert_eq!(plan.pnpm_version, SUPPORTED_PNPM_VERSION);
        assert!(plan.pnpm_boot_document_sha256.is_some());
        assert_eq!(plan.roots.len(), 3);
        assert_eq!(plan.packages.len(), 5);
        assert!(!plan.lockfile_sha256.is_empty());
    }
}

/// Resolves logical Native requirements using the existing Host Integration/Cargo graph.
///
/// Cargo metadata is authoritative for target package membership, normal dependency
/// reachability and feature unification. Provider descriptors are inputs to the
/// existing NativeProviderRegistry; this function deliberately does not create a
/// second provider registry or select a native code-generation backend.
///
/// The returned plan can be passed unchanged into HybridBuildInput.module_graph.
pub fn resolve_native_provider_plan(
    cargo_metadata_json: &str,
    target_triple: &str,
    host_root_package_ids: BTreeSet<String>,
    provider_descriptor_json: &[String],
    root_requirements: BTreeSet<String>,
    explicit_selections: BTreeMap<String, String>,
) -> Result<ogma_embedding::NativeProviderBuildPlan, PackagingError> {
    let cargo_graph = ogma_hybrid_artifacts::cargo_resolved_graph_from_metadata_json(
        cargo_metadata_json,
        target_triple,
        host_root_package_ids,
    )
    .map_err(|error| {
        PackagingError::new(
            "ERR_OGMA_NATIVE_CARGO_GRAPH",
            format!("cannot validate target-filtered Cargo metadata: {error:#}"),
        )
    })?;

    let mut registry = ogma_embedding::NativeProviderRegistry::default();
    for (index, descriptor_json) in provider_descriptor_json.iter().enumerate() {
        let descriptor = ogma_hybrid_artifacts::native_provider_descriptor_from_json(
            descriptor_json,
        )
        .map_err(|error| {
            PackagingError::new(
                "ERR_OGMA_NATIVE_PROVIDER_DESCRIPTOR",
                format!("provider descriptor {index} is invalid: {error:#}"),
            )
        })?;
        registry.register(descriptor).map_err(|error| {
            PackagingError::new(
                "ERR_OGMA_NATIVE_PROVIDER_REGISTRATION",
                format!("provider descriptor {index} cannot be registered: {error}"),
            )
        })?;
    }

    registry
        .resolve(
            &root_requirements,
            &explicit_selections,
            ogma_embedding::OgmaAbiVersion::current(),
            &cargo_graph,
        )
        .map_err(|error| {
            PackagingError::new(
                "ERR_OGMA_NATIVE_PROVIDER_RESOLUTION",
                format!("cannot resolve requested Native Provider closure: {error}"),
            )
        })
}

#[cfg(test)]
mod native_provider_plan_tests {
    use super::*;

    const HOST_ID: &str = "path+file:///workspace#host-app@1.0.0";
    const PROVIDER_ID: &str = "path+file:///workspace#crypto-provider@1.0.0";
    const TARGET: &str = "x86_64-unknown-linux-gnu";

    fn cargo_metadata(include_provider_edge: bool) -> String {
        let dependencies = if include_provider_edge {
            format!(r#"[{{"pkg":"{PROVIDER_ID}","dep_kinds":[{{"kind":null,"target":null}}]}}]"#)
        } else {
            "[]".to_owned()
        };
        format!(
            r#"{{
                "packages": [
                    {{
                        "id": "{HOST_ID}",
                        "name": "host-app",
                        "version": "1.0.0",
                        "source": null,
                        "targets": [{{"name":"host_app","crate_types":["lib"]}}]
                    }},
                    {{
                        "id": "{PROVIDER_ID}",
                        "name": "crypto-provider",
                        "version": "1.0.0",
                        "source": null,
                        "targets": [{{"name":"crypto_provider","crate_types":["lib"]}}]
                    }}
                ],
                "resolve": {{
                    "nodes": [
                        {{"id":"{HOST_ID}","features":[],"deps":{dependencies}}},
                        {{"id":"{PROVIDER_ID}","features":["digest"],"deps":[]}}
                    ]
                }}
            }}"#
        )
    }

    fn descriptor() -> String {
        format!(
            r#"{{
                "descriptorVersion": 1,
                "providerId": "ogma.crypto.rust",
                "version": "1.0.0",
                "abiMajor": 1,
                "minimumAbiMinor": 3,
                "maximumAbiMinor": 6,
                "supportedTargets": ["{TARGET}"],
                "provides": ["native.crypto.digest"],
                "requires": [],
                "cargoPackageId": "{PROVIDER_ID}",
                "cargoTargetName": "crypto_provider",
                "requiredCargoFeatures": ["digest"]
            }}"#
        )
    }

    #[test]
    fn resolves_native_requirements_against_the_authoritative_target_cargo_graph() {
        let plan = resolve_native_provider_plan(
            &cargo_metadata(true),
            TARGET,
            BTreeSet::from([HOST_ID.to_owned()]),
            &[descriptor()],
            BTreeSet::from(["native.crypto.digest".to_owned()]),
            BTreeMap::new(),
        )
        .expect("provider closure");
        assert_eq!(plan.target_triple(), TARGET);
        assert_eq!(plan.runtime_abi_major(), ogma_embedding::ABI_VERSION);
        assert_eq!(plan.runtime_abi_minor(), ogma_embedding::ABI_MINOR);
        assert_eq!(plan.root_requirements(), ["native.crypto.digest"]);
        assert_eq!(plan.mappings().len(), 1);
        assert_eq!(plan.mappings()[0].provider_id, "ogma.crypto.rust");
        assert_eq!(plan.providers().len(), 1);
        assert!(
            plan.providers()[0]
                .required_cargo_features
                .contains("digest")
        );
    }

    #[test]
    fn rejects_provider_missing_from_normal_target_graph() {
        let error = resolve_native_provider_plan(
            &cargo_metadata(false),
            TARGET,
            BTreeSet::from([HOST_ID.to_owned()]),
            &[descriptor()],
            BTreeSet::from(["native.crypto.digest".to_owned()]),
            BTreeMap::new(),
        )
        .expect_err("provider not in Cargo runtime graph");
        assert_eq!(error.code, "ERR_OGMA_NATIVE_PROVIDER_RESOLUTION");
        assert!(
            error
                .message
                .contains("not reachable from the selected host dependency roots")
        );
    }

    #[test]
    fn rejects_provider_target_mismatch_and_invalid_descriptors() {
        let wrong_target = descriptor().replace(TARGET, "aarch64-unknown-linux-gnu");
        let error = resolve_native_provider_plan(
            &cargo_metadata(true),
            TARGET,
            BTreeSet::from([HOST_ID.to_owned()]),
            &[wrong_target],
            BTreeSet::from(["native.crypto.digest".to_owned()]),
            BTreeMap::new(),
        )
        .expect_err("target mismatch");
        assert_eq!(error.code, "ERR_OGMA_NATIVE_PROVIDER_RESOLUTION");

        let invalid = r#"{"descriptorVersion":1,"unknown":true}"#.to_owned();
        let error = resolve_native_provider_plan(
            &cargo_metadata(true),
            TARGET,
            BTreeSet::from([HOST_ID.to_owned()]),
            &[invalid],
            BTreeSet::from(["native.crypto.digest".to_owned()]),
            BTreeMap::new(),
        )
        .expect_err("unknown descriptor fields");
        assert_eq!(error.code, "ERR_OGMA_NATIVE_PROVIDER_DESCRIPTOR");
    }
}

/// One application-bundle file bound by relative path, byte size and SHA-256.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ApplicationArtifactReference {
    /// Safe path relative to the application bundle root.
    pub path: String,
    /// Exact file byte length.
    pub size_bytes: u64,
    /// SHA-256 of the exact file bytes.
    pub sha256: String,
}

impl ApplicationArtifactReference {
    /// Creates a bundle reference from the exact bytes written at the relative path.
    pub fn from_bytes(path: impl Into<String>, bytes: &[u8]) -> Result<Self, PackagingError> {
        let path = path.into();
        validate_bundle_relative_path(&path)?;
        // Empty regular files are valid assets. The application manifest rejects
        // empty executable/manifest/OGMB references while allowing an empty asset.
        Ok(Self {
            path,
            size_bytes: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        })
    }
}

/// Source lockfile/importer provenance bound by the application manifest.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ApplicationPackageGraphRecord {
    /// Package manager baseline.
    pub pnpm_version: String,
    /// Lockfile format version.
    pub lockfile_version: String,
    /// Digest of the exact source lockfile stream.
    pub lockfile_sha256: String,
    /// Optional digest of the pnpm 12 boot document.
    pub pnpm_boot_document_sha256: Option<String>,
    /// Importer selected for this application.
    pub importer: String,
    /// Digest and path of the normalized build-plan JSON.
    pub build_plan: ApplicationArtifactReference,
    /// Digest and path of the original package.json copied into the bundle.
    pub package_manifest: ApplicationArtifactReference,
    /// Number of packages in the target-specific transitive closure.
    pub package_count: usize,
    /// Number of dependency edges in the target-specific closure.
    pub dependency_count: usize,
    /// Number of optional dependencies excluded for the selected target.
    pub excluded_optional_dependency_count: usize,
}

/// Lifecycle script policy attached to the application bundle.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ApplicationLifecyclePolicy {
    /// Policy identifier; currently lifecycle scripts are never run by Ogma build/startup.
    pub execution: String,
    /// Package scripts preserved from package.json for audit.
    pub declared_scripts: BTreeMap<String, String>,
}

/// Deterministic top-level manifest binding the application package graph and hybrid artifacts.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ApplicationManifest {
    /// Stable application manifest format.
    pub format: String,
    /// Schema version.
    pub version: String,
    /// Application identity and package metadata.
    pub application: PnpmApplicationManifest,
    /// Target triple for this bundle.
    pub target_triple: String,
    /// Selected execution profile.
    pub execution_profile: String,
    /// Compiler source revision.
    pub compiler_revision: String,
    /// Required Runtime source revision.
    pub required_runtime_revision: String,
    /// Runtime ABI record copied from the canonical hybrid manifest.
    pub runtime_abi: Value,
    /// Package graph provenance and digest.
    pub package_graph: ApplicationPackageGraphRecord,
    /// Canonical OGM-68 hybrid manifest reference.
    pub hybrid_manifest: ApplicationArtifactReference,
    /// Original package.json copied into the bundle.
    pub package_manifest: ApplicationArtifactReference,
    /// Runtime executable bundled with the application; launchers never resolve `ogma` from PATH.
    pub runtime_host: ApplicationArtifactReference,
    /// Runtime compilation-unit entry artifact.
    pub entrypoint: ApplicationArtifactReference,
    /// Exact runtime-loaded compilation-unit sidecar files, including unit.json and helper OGMBs.
    pub runtime_sidecars: Vec<ApplicationArtifactReference>,
    /// Verified portable OGMB references described by the hybrid manifest.
    pub portable_artifacts: Vec<ApplicationArtifactReference>,
    /// Application launch scripts.
    pub launchers: Vec<ApplicationArtifactReference>,
    /// User-supplied application assets copied under `assets/` and bound by digest.
    pub assets: Vec<ApplicationArtifactReference>,
    /// Build/startup lifecycle execution policy.
    pub lifecycle: ApplicationLifecyclePolicy,
}

/// Inputs to the deterministic application manifest producer.
pub struct ApplicationManifestInput<'a> {
    /// Validated target-specific pnpm dependency plan.
    pub plan: &'a PnpmBuildPlan,
    /// Exact compiler source revision.
    pub compiler_revision: &'a str,
    /// Exact required Runtime source revision.
    pub required_runtime_revision: &'a str,
    /// Canonical OGM-68 hybrid manifest bytes.
    pub hybrid_manifest_bytes: &'a [u8],
    /// Serialized target-specific pnpm dependency plan.
    pub dependency_plan_bytes: &'a [u8],
    /// Original application package.json bytes.
    pub package_manifest_bytes: &'a [u8],
    /// Bundled Rust-host executable.
    pub runtime_host: ApplicationArtifactReference,
    /// Verified compilation-unit entry artifact.
    pub entrypoint: ApplicationArtifactReference,
    /// Runtime-loaded compilation-unit sidecar files.
    pub runtime_sidecars: Vec<ApplicationArtifactReference>,
    /// Portable function artifacts referenced by OGM-68.
    pub portable_artifacts: Vec<ApplicationArtifactReference>,
    /// Launch scripts.
    pub launchers: Vec<ApplicationArtifactReference>,
    /// Copied application assets.
    pub assets: Vec<ApplicationArtifactReference>,
}

fn parse_application_contract_json<T>(
    bytes: &[u8],
    code: &'static str,
    label: &str,
) -> Result<T, PackagingError>
where
    T: DeserializeOwned,
{
    let value = ogma_bytecode::parse_json_strict(bytes).map_err(|error| {
        PackagingError::new(code, format!("{label} is not strict JSON: {error}"))
    })?;
    serde_json::from_value(value).map_err(|error| {
        PackagingError::new(code, format!("{label} does not match its schema: {error}"))
    })
}

impl ApplicationManifest {
    /// Parses an application bundle manifest, rejecting duplicate JSON object keys and excessive nesting.
    pub fn from_json_strict(source: &[u8]) -> Result<Self, PackagingError> {
        parse_application_contract_json(
            source,
            "ERR_OGMA_APPLICATION_MANIFEST",
            "application manifest",
        )
    }

    /// Creates a top-level deterministic manifest from already validated plan and artifact bytes.
    pub fn create(input: ApplicationManifestInput<'_>) -> Result<Self, PackagingError> {
        let ApplicationManifestInput {
            plan,
            compiler_revision,
            required_runtime_revision,
            hybrid_manifest_bytes,
            dependency_plan_bytes,
            package_manifest_bytes,
            runtime_host,
            entrypoint,
            runtime_sidecars,
            portable_artifacts,
            launchers,
            assets,
        } = input;
        let dependency_plan: PnpmBuildPlan = parse_application_contract_json(
            dependency_plan_bytes,
            "ERR_OGMA_APPLICATION_MANIFEST",
            "dependency plan",
        )?;
        if &dependency_plan != plan {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_MANIFEST",
                "serialized dependency plan differs from the validated in-memory plan",
            ));
        }
        let package_manifest_text =
            std::str::from_utf8(package_manifest_bytes).map_err(|error| {
                PackagingError::new(
                    "ERR_OGMA_APPLICATION_MANIFEST",
                    format!("package.json is not UTF-8: {error}"),
                )
            })?;
        let bundled_package_manifest = parse_application_manifest(package_manifest_text)?;
        if bundled_package_manifest != plan.application {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_MANIFEST",
                "bundled package.json differs from the manifest used to produce the dependency plan",
            ));
        }

        let hybrid: Value = parse_application_contract_json(
            hybrid_manifest_bytes,
            "ERR_OGMA_APPLICATION_MANIFEST",
            "hybrid manifest",
        )?;
        let execution_profile = hybrid
            .get("profile_mode")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                PackagingError::new(
                    "ERR_OGMA_APPLICATION_PROFILE",
                    "hybrid manifest is missing its profile mode",
                )
            })?;
        let has_native_objects = hybrid
            .get("native_objects")
            .and_then(Value::as_array)
            .is_some_and(|objects| !objects.is_empty());
        let backend = hybrid
            .pointer("/build/backend_candidate")
            .and_then(Value::as_str);
        let production_backend_selected = hybrid
            .pointer("/build/production_backend_selected")
            .and_then(Value::as_bool);
        match execution_profile {
            "interpreter_only" => {
                if has_native_objects
                    || hybrid.pointer("/target/triple").and_then(Value::as_str) != Some("portable")
                    || hybrid
                        .pointer("/target/support_status")
                        .and_then(Value::as_str)
                        != Some("portable")
                    || backend.is_some()
                    || production_backend_selected != Some(false)
                {
                    return Err(PackagingError::new(
                        "ERR_OGMA_APPLICATION_TARGET",
                        "interpreter-only application requires a portable target and no native backend/objects",
                    ));
                }
            }
            "hybrid_candidate" => {
                if !has_native_objects
                    || plan.target_triple != "x86_64-unknown-linux-gnu"
                    || hybrid.pointer("/target/triple").and_then(Value::as_str)
                        != Some("x86_64-unknown-linux-gnu")
                    || hybrid
                        .pointer("/target/support_status")
                        .and_then(Value::as_str)
                        != Some("host-proof-only")
                    || backend != Some("cranelift")
                    || production_backend_selected != Some(false)
                    || !runtime_sidecars
                        .iter()
                        .any(|item| item.path == "app.ogmb.d/native/libogma-app.so")
                {
                    return Err(PackagingError::new(
                        "ERR_OGMA_APPLICATION_TARGET",
                        "hybrid-candidate requires Cranelift objects and a linked host-proof-only x86_64 Linux library; it is not a production target",
                    ));
                }
            }
            other => {
                return Err(PackagingError::new(
                    "ERR_OGMA_APPLICATION_PROFILE",
                    format!("unsupported application profile {other:?}"),
                ));
            }
        }
        let hybrid_compiler_revision = hybrid
            .pointer("/build/compiler_revision")
            .and_then(Value::as_str);
        let hybrid_runtime_revision = hybrid
            .pointer("/build/required_runtime_revision")
            .and_then(Value::as_str);
        if hybrid_compiler_revision != Some(compiler_revision)
            || hybrid_runtime_revision != Some(required_runtime_revision)
        {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_MANIFEST",
                "hybrid manifest compiler/Runtime revisions differ from application build inputs",
            ));
        }
        let runtime_abi = hybrid.get("runtime_abi").cloned().ok_or_else(|| {
            PackagingError::new(
                "ERR_OGMA_APPLICATION_MANIFEST",
                "hybrid manifest is missing its Runtime ABI record",
            )
        })?;
        let hybrid_portable = hybrid
            .get("portable_artifacts")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                PackagingError::new(
                    "ERR_OGMA_APPLICATION_MANIFEST",
                    "hybrid manifest is missing its portable artifact inventory",
                )
            })?;
        if hybrid_portable.len() != portable_artifacts.len() {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_MANIFEST",
                "portable artifact references do not match the hybrid manifest inventory",
            ));
        }
        for (record, artifact) in hybrid_portable.iter().zip(&portable_artifacts) {
            if record.get("relative_path").and_then(Value::as_str) != Some(artifact.path.as_str())
                || record.get("sha256").and_then(Value::as_str) != Some(artifact.sha256.as_str())
                || record.get("size_bytes").and_then(Value::as_u64) != Some(artifact.size_bytes)
            {
                return Err(PackagingError::new(
                    "ERR_OGMA_APPLICATION_MANIFEST",
                    format!(
                        "portable artifact {:?} differs from the hybrid manifest",
                        artifact.path
                    ),
                ));
            }
        }

        let hybrid_manifest =
            ApplicationArtifactReference::from_bytes("manifest.ogma.json", hybrid_manifest_bytes)?;
        let build_plan_reference = ApplicationArtifactReference::from_bytes(
            "pnpm-build-plan.json",
            dependency_plan_bytes,
        )?;
        let package_manifest =
            ApplicationArtifactReference::from_bytes("package.json", package_manifest_bytes)?;
        let mut all_references = vec![
            hybrid_manifest.clone(),
            build_plan_reference.clone(),
            package_manifest.clone(),
            runtime_host.clone(),
            entrypoint.clone(),
        ];
        all_references.extend(runtime_sidecars.iter().cloned());
        all_references.extend(portable_artifacts.iter().cloned());
        all_references.extend(launchers.iter().cloned());
        all_references.extend(assets.iter().cloned());
        let mut seen = BTreeSet::new();
        for reference in &all_references {
            validate_bundle_relative_path(&reference.path)?;
            if !seen.insert(reference.path.clone()) {
                return Err(PackagingError::new(
                    "ERR_OGMA_APPLICATION_MANIFEST",
                    format!("duplicate application artifact path {:?}", reference.path),
                ));
            }
        }

        Ok(Self {
            format: "ogma.application-bundle".to_owned(),
            version: "1.1.0".to_owned(),
            application: plan.application.clone(),
            target_triple: plan.target_triple.clone(),
            execution_profile: execution_profile.to_owned(),
            compiler_revision: compiler_revision.to_owned(),
            required_runtime_revision: required_runtime_revision.to_owned(),
            runtime_abi,
            package_graph: ApplicationPackageGraphRecord {
                pnpm_version: plan.pnpm_version.clone(),
                lockfile_version: plan.lockfile_version.clone(),
                lockfile_sha256: plan.lockfile_sha256.clone(),
                pnpm_boot_document_sha256: plan.pnpm_boot_document_sha256.clone(),
                importer: plan.importer.clone(),
                build_plan: build_plan_reference,
                package_manifest: package_manifest.clone(),
                package_count: plan.packages.len(),
                dependency_count: plan.edges.len(),
                excluded_optional_dependency_count: plan.excluded_optional_dependencies.len(),
            },
            hybrid_manifest,
            package_manifest,
            runtime_host,
            entrypoint,
            runtime_sidecars,
            portable_artifacts,
            launchers,
            assets,
            lifecycle: ApplicationLifecyclePolicy {
                execution: "never".to_owned(),
                declared_scripts: plan.application.lifecycle_scripts.clone(),
            },
        })
    }

    /// Serializes this validated application manifest using deterministic field/vector order.
    pub fn to_deterministic_json(&self) -> Result<Vec<u8>, PackagingError> {
        self.validate_contract()?;
        serde_json::to_vec(self).map_err(|error| {
            PackagingError::new(
                "ERR_OGMA_APPLICATION_MANIFEST",
                format!("cannot serialize application manifest: {error}"),
            )
        })
    }

    /// Validates referenced files, digests and consistency with the canonical hybrid manifest/plan.
    pub fn validate_bundle(&self, bundle_root: &std::path::Path) -> Result<(), PackagingError> {
        self.validate_contract()?;
        let root = std::fs::canonicalize(bundle_root).map_err(|error| {
            PackagingError::new(
                "ERR_OGMA_APPLICATION_BUNDLE",
                format!(
                    "cannot resolve bundle root {}: {error}",
                    bundle_root.display()
                ),
            )
        })?;
        let hybrid_bytes = verify_application_reference(&root, &self.hybrid_manifest)?;
        let plan_bytes = verify_application_reference(&root, &self.package_graph.build_plan)?;
        let package_manifest_bytes = verify_application_reference(&root, &self.package_manifest)?;
        verify_application_reference(&root, &self.runtime_host)?;
        verify_application_reference(&root, &self.entrypoint)?;
        for reference in &self.runtime_sidecars {
            verify_application_reference(&root, reference)?;
        }
        for reference in self
            .portable_artifacts
            .iter()
            .chain(&self.launchers)
            .chain(&self.assets)
        {
            verify_application_reference(&root, reference)?;
        }

        let hybrid: ogma_hybrid_artifacts::HybridManifest = parse_application_contract_json(
            &hybrid_bytes,
            "ERR_OGMA_APPLICATION_BUNDLE",
            "referenced hybrid manifest",
        )?;
        hybrid.validate_contract().map_err(|error| {
            PackagingError::new(
                "ERR_OGMA_APPLICATION_BUNDLE",
                format!("referenced OGM-68 hybrid manifest violates its contract: {error:#}"),
            )
        })?;
        hybrid.validate_artifacts(&root).map_err(|error| {
            PackagingError::new(
                "ERR_OGMA_APPLICATION_INTEGRITY",
                format!("referenced OGM-68 artifacts failed verification: {error:#}"),
            )
        })?;
        let runtime_abi = serde_json::to_value(hybrid.runtime_abi).map_err(|error| {
            PackagingError::new(
                "ERR_OGMA_APPLICATION_BUNDLE",
                format!("cannot normalize referenced Runtime ABI record: {error}"),
            )
        })?;
        let profile_matches = match self.execution_profile.as_str() {
            "interpreter_only" => {
                hybrid.profile_mode == ogma_hybrid_artifacts::ProfileMode::InterpreterOnly
                    && hybrid.native_objects.is_empty()
                    && hybrid.native_module_entries.is_empty()
                    && hybrid.target.triple == "portable"
                    && hybrid.target.support_status == "portable"
                    && hybrid.backend_candidate.is_none()
            }
            "hybrid_candidate" => {
                hybrid.profile_mode == ogma_hybrid_artifacts::ProfileMode::HybridCandidate
                    && !hybrid.native_objects.is_empty()
                    && hybrid.native_module_entries.is_empty()
                    && hybrid.target.triple == "x86_64-unknown-linux-gnu"
                    && hybrid.target.support_status == "host-proof-only"
                    && hybrid.backend_candidate
                        == Some(ogma_hybrid_artifacts::BackendCandidate::Cranelift)
                    && !hybrid.build.production_backend_selected
                    && self.target_triple == "x86_64-unknown-linux-gnu"
                    && self
                        .runtime_sidecars
                        .iter()
                        .any(|item| item.path == "app.ogmb.d/native/libogma-app.so")
            }
            _ => false,
        };
        if !profile_matches
            || hybrid.build.compiler_revision != self.compiler_revision
            || hybrid.build.required_runtime_revision != self.required_runtime_revision
            || runtime_abi != self.runtime_abi
        {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_BUNDLE",
                "application target/profile/revisions/ABI do not match the canonical OGM-68 manifest",
            ));
        }
        if hybrid.portable_artifacts.len() != self.portable_artifacts.len()
            || hybrid
                .portable_artifacts
                .iter()
                .zip(&self.portable_artifacts)
                .any(|(record, artifact)| {
                    record.relative_path != artifact.path
                        || record.sha256 != artifact.sha256
                        || record.size_bytes != artifact.size_bytes
                })
        {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_BUNDLE",
                "application portable artifact inventory differs from the canonical OGM-68 manifest",
            ));
        }
        let package_manifest_text =
            std::str::from_utf8(&package_manifest_bytes).map_err(|error| {
                PackagingError::new(
                    "ERR_OGMA_APPLICATION_BUNDLE",
                    format!("bundled package.json is not UTF-8: {error}"),
                )
            })?;
        let parsed_package_manifest = parse_application_manifest(package_manifest_text)?;
        if parsed_package_manifest != self.application {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_BUNDLE",
                "bundled package.json differs from the application manifest metadata",
            ));
        }
        let plan: PnpmBuildPlan = parse_application_contract_json(
            &plan_bytes,
            "ERR_OGMA_APPLICATION_BUNDLE",
            "referenced pnpm dependency plan",
        )?;
        if plan.application != self.application
            || plan.target_triple != self.target_triple
            || plan.pnpm_version != self.package_graph.pnpm_version
            || plan.lockfile_version != self.package_graph.lockfile_version
            || plan.lockfile_sha256 != self.package_graph.lockfile_sha256
            || plan.pnpm_boot_document_sha256 != self.package_graph.pnpm_boot_document_sha256
            || plan.importer != self.package_graph.importer
            || plan.packages.len() != self.package_graph.package_count
            || plan.edges.len() != self.package_graph.dependency_count
            || plan.excluded_optional_dependencies.len()
                != self.package_graph.excluded_optional_dependency_count
        {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_BUNDLE",
                "application package graph provenance differs from the referenced build plan",
            ));
        }
        Ok(())
    }

    /// Validates schema identifiers, required metadata, safe paths and unique artifact references.
    pub fn validate_contract(&self) -> Result<(), PackagingError> {
        if self.format != "ogma.application-bundle" || self.version != "1.1.0" {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_MANIFEST",
                "unsupported application manifest format/version",
            ));
        }
        if !matches!(
            self.execution_profile.as_str(),
            "interpreter_only" | "hybrid_candidate"
        ) || self.lifecycle.execution != "never"
            || self.lifecycle.declared_scripts != self.application.lifecycle_scripts
        {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_PROFILE",
                "application profile or lifecycle policy/declared scripts are inconsistent",
            ));
        }
        if self.target_triple.is_empty()
            || !is_full_git_revision(&self.compiler_revision)
            || !is_full_git_revision(&self.required_runtime_revision)
        {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_MANIFEST",
                "application target and full compiler/Runtime revisions are required",
            ));
        }
        let mut seen = BTreeSet::new();
        for reference in std::iter::once(&self.hybrid_manifest)
            .chain(std::iter::once(&self.package_graph.build_plan))
            .chain(std::iter::once(&self.package_manifest))
            .chain(std::iter::once(&self.runtime_host))
            .chain(std::iter::once(&self.entrypoint))
            .chain(&self.runtime_sidecars)
            .chain(&self.portable_artifacts)
            .chain(&self.launchers)
            .chain(&self.assets)
        {
            validate_bundle_relative_path(&reference.path)?;
            let is_asset = self.assets.iter().any(|asset| asset.path == reference.path);
            if reference.sha256.len() != 64
                || !reference
                    .sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
                || (reference.size_bytes == 0 && !is_asset)
            {
                return Err(PackagingError::new(
                    "ERR_OGMA_APPLICATION_MANIFEST",
                    format!("invalid size or SHA-256 for artifact {:?}", reference.path),
                ));
            }
            if !seen.insert(reference.path.as_str()) {
                return Err(PackagingError::new(
                    "ERR_OGMA_APPLICATION_MANIFEST",
                    format!("duplicate artifact reference {:?}", reference.path),
                ));
            }
        }
        let expected_host = if self.target_triple.contains("windows") {
            "ogma-host.exe"
        } else {
            "ogma-host"
        };
        let expected_launcher = if self.target_triple.contains("windows") {
            "run.cmd"
        } else {
            "run.sh"
        };
        if self.hybrid_manifest.path != "manifest.ogma.json"
            || self.package_graph.build_plan.path != "pnpm-build-plan.json"
            || self.package_manifest.path != "package.json"
            || self.package_graph.package_manifest != self.package_manifest
            || self.runtime_host.path != expected_host
            || self.launchers.len() != 1
            || self.launchers[0].path != expected_launcher
            || self
                .assets
                .iter()
                .any(|asset| !asset.path.starts_with("assets/"))
            || !self
                .runtime_sidecars
                .iter()
                .any(|item| item.path == "app.ogmb.d/unit.json")
            || (self.execution_profile == "hybrid_candidate"
                && !self
                    .runtime_sidecars
                    .iter()
                    .any(|item| item.path == "app.ogmb.d/native/libogma-app.so"))
            || self
                .runtime_sidecars
                .iter()
                .any(|item| !item.path.starts_with("app.ogmb.d/"))
        {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_MANIFEST",
                "canonical hybrid manifest and dependency plan paths cannot be overridden",
            ));
        }
        let application_pnpm_version =
            self.application
                .package_manager
                .strip_prefix("pnpm@")
                .map(|version| {
                    version
                        .split_once('+')
                        .map_or(version, |(version, _)| version)
                });
        if application_pnpm_version != Some(self.package_graph.pnpm_version.as_str())
            || self.package_graph.lockfile_sha256.len() != 64
            || !self
                .package_graph
                .lockfile_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_MANIFEST",
                "package manager or source lockfile provenance is invalid",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod application_manifest_json_tests {
    use super::*;

    #[test]
    fn rejects_duplicate_nested_keys_in_application_bundle_manifest() {
        let duplicate = br#"{"runtime_abi":{"major":1,"major":2}}"#;
        let error = ApplicationManifest::from_json_strict(duplicate)
            .expect_err("duplicate nested keys must be rejected before schema parsing");
        assert_eq!(error.code, "ERR_OGMA_APPLICATION_MANIFEST");
        assert!(error.message.contains("duplicate JSON object key"));
    }

    #[test]
    fn rejects_excessively_nested_application_bundle_manifest() {
        let nested = format!(r#"{{"runtime_abi":{}}}"#, "[".repeat(40) + &"]".repeat(40));
        let error = ApplicationManifest::from_json_strict(nested.as_bytes())
            .expect_err("excessive JSON nesting must fail closed");
        assert_eq!(error.code, "ERR_OGMA_APPLICATION_MANIFEST");
        assert!(error.message.contains("nesting"));
    }
}

fn validate_bundle_relative_path(path: &str) -> Result<(), PackagingError> {
    let relative = std::path::Path::new(path);
    if path.is_empty()
        || path.contains('\\')
        || relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(PackagingError::new(
            "ERR_OGMA_APPLICATION_ARTIFACT",
            format!("unsafe application artifact path {path:?}"),
        ));
    }
    Ok(())
}

fn verify_application_reference(
    root: &std::path::Path,
    reference: &ApplicationArtifactReference,
) -> Result<Vec<u8>, PackagingError> {
    validate_bundle_relative_path(&reference.path)?;
    let candidate = root.join(&reference.path);
    let mut current = root.to_path_buf();
    let components = std::path::Path::new(&reference.path)
        .components()
        .collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
        current.push(component);
        let component_metadata = std::fs::symlink_metadata(&current).map_err(|error| {
            PackagingError::new(
                "ERR_OGMA_APPLICATION_BUNDLE",
                format!(
                    "cannot inspect bundle path component {:?}: {error}",
                    current.strip_prefix(root).unwrap_or(&current),
                ),
            )
        })?;
        if component_metadata.file_type().is_symlink()
            || (index + 1 < components.len() && !component_metadata.is_dir())
        {
            return Err(PackagingError::new(
                "ERR_OGMA_APPLICATION_BUNDLE",
                format!(
                    "bundle artifact {:?} contains a symlink or non-directory parent",
                    reference.path
                ),
            ));
        }
    }
    let metadata = std::fs::symlink_metadata(&candidate).map_err(|error| {
        PackagingError::new(
            "ERR_OGMA_APPLICATION_BUNDLE",
            format!(
                "cannot inspect bundle artifact {:?}: {error}",
                reference.path
            ),
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(PackagingError::new(
            "ERR_OGMA_APPLICATION_BUNDLE",
            format!(
                "bundle artifact {:?} must be a regular non-symlink file",
                reference.path
            ),
        ));
    }
    let canonical = std::fs::canonicalize(&candidate).map_err(|error| {
        PackagingError::new(
            "ERR_OGMA_APPLICATION_BUNDLE",
            format!(
                "cannot canonicalize bundle artifact {:?}: {error}",
                reference.path
            ),
        )
    })?;
    if !canonical.starts_with(root) {
        return Err(PackagingError::new(
            "ERR_OGMA_APPLICATION_BUNDLE",
            format!(
                "bundle artifact {:?} resolves outside the bundle root",
                reference.path
            ),
        ));
    }
    let bytes = std::fs::read(&canonical).map_err(|error| {
        PackagingError::new(
            "ERR_OGMA_APPLICATION_BUNDLE",
            format!("cannot read bundle artifact {:?}: {error}", reference.path),
        )
    })?;
    if bytes.len() as u64 != reference.size_bytes || sha256_hex(&bytes) != reference.sha256 {
        return Err(PackagingError::new(
            "ERR_OGMA_APPLICATION_INTEGRITY",
            format!(
                "size or SHA-256 mismatch for bundle artifact {:?}",
                reference.path
            ),
        ));
    }
    Ok(bytes)
}

fn is_full_git_revision(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
